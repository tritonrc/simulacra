//! AnthropicProvider implementation.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use opentelemetry::KeyValue;
use opentelemetry::metrics::Histogram;
use simulacra_types::{
    Message, Provider, ProviderContentBlock, ProviderError, ProviderResponse, ProviderStreamEvent,
    ProviderStreamSink, ResourceBudget, Role, StreamingProvider, TokenUsage, ToolDefinition,
};
use tracing::Instrument;

use super::cache_breakpoints;
use super::edited_history;
use super::endpoint;
use super::mid_system;
use super::output_cap;
use super::stream_error::{self, read_error};
use super::stream_integrity::StreamIntegrity;
use crate::transport::{TransportStage, transport_error};

// ── OTel meters ──────────────────────────────────────────────────

/// Lazily-initialized OTel meter instruments for the provider.
/// Created on first use so they pick up the global MeterProvider
/// (which may not be set at construction time).
struct ProviderMeters {
    duration_histogram: Histogram<f64>,
    token_usage_histogram: Histogram<u64>,
    cache_read_histogram: Histogram<u64>,
    cache_write_histogram: Histogram<u64>,
    cache_hit_ratio_histogram: Histogram<f64>,
}

impl ProviderMeters {
    fn get() -> &'static Self {
        use std::sync::OnceLock;
        static METERS: OnceLock<ProviderMeters> = OnceLock::new();
        METERS.get_or_init(|| {
            let meter = opentelemetry::global::meter("simulacra-provider");
            ProviderMeters {
                duration_histogram: meter
                    .f64_histogram("gen_ai.client.operation.duration")
                    .with_unit("ms")
                    .with_description("LLM provider call duration")
                    .build(),
                token_usage_histogram: meter
                    .u64_histogram("gen_ai.client.token.usage")
                    .with_unit("{token}")
                    .with_description("Token usage per LLM call")
                    .build(),
                cache_read_histogram: meter
                    .u64_histogram("simulacra.context.cache.read_tokens")
                    .with_unit("{token}")
                    .with_description("Input tokens served from the provider cache")
                    .build(),
                cache_write_histogram: meter
                    .u64_histogram("simulacra.context.cache.write_tokens")
                    .with_unit("{token}")
                    .with_description("Input tokens written to the provider cache")
                    .build(),
                cache_hit_ratio_histogram: meter
                    .f64_histogram("simulacra.context.cache.hit_ratio")
                    .with_unit("1")
                    .with_description("Provider cache-read tokens divided by logical input tokens")
                    .build(),
            }
        })
    }

    fn record_stream_duration(&self, started: std::time::Instant, model: &str) {
        let seconds = started.elapsed().as_secs_f64();
        tracing::info!(
            gen_ai.client.operation.duration = seconds,
            gen_ai.operation.name = "chat",
            gen_ai.request.model = model,
            operation = "chat",
            model,
            "operation duration"
        );
        self.duration_histogram.record(
            seconds * 1000.0,
            &[
                KeyValue::new("gen_ai.operation.name", "chat"),
                KeyValue::new("gen_ai.request.model", model.to_owned()),
                KeyValue::new("gen_ai.provider.name", "anthropic"),
            ],
        );
    }

    fn record_cache_usage(&self, usage: &TokenUsage, model: &str) {
        let attrs = &[
            KeyValue::new("gen_ai.provider.name", "anthropic"),
            KeyValue::new("gen_ai.request.model", model.to_owned()),
        ];
        self.cache_read_histogram
            .record(usage.cache_read_input_tokens, attrs);
        self.cache_write_histogram
            .record(usage.cache_write_input_tokens, attrs);
        let hit_ratio = if usage.input_tokens == 0 {
            0.0
        } else {
            usage.cache_read_input_tokens as f64 / usage.input_tokens as f64
        };
        self.cache_hit_ratio_histogram.record(hit_ratio, attrs);
    }
}

use crate::anthropic::api_types;

// ── HTTP abstraction ───────────────────────────────────────────────

/// Minimal HTTP client trait so tests can substitute a fake.
pub(crate) trait HttpClient: Send + Sync {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>>;

    fn post_stream<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
        body: &'a [u8],
        sink: &'a mut dyn HttpStreamSink,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let response = self.post(url, headers, body).await?;
            sink.begin(response.status, &response.headers)?;
            sink.chunk(&response.body)?;
            Ok(response)
        })
    }
}

pub(crate) trait HttpStreamSink: Send {
    fn begin(
        &mut self,
        _status: u16,
        _headers: &HashMap<String, String>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    fn chunk(&mut self, _chunk: &[u8]) -> Result<(), ProviderError> {
        Ok(())
    }

    /// A terminal event can complete a response before the HTTP body closes.
    fn is_complete(&self) -> bool {
        false
    }
}

/// Raw HTTP response.
pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

// ── Reqwest-backed client ──────────────────────────────────────────

pub(super) struct ReqwestClient {
    client: reqwest::Client,
}

impl ReqwestClient {
    fn new() -> Self {
        Self::with_read_timeout(stream_error::READ_IDLE_TIMEOUT)
    }

    pub(super) fn with_read_timeout(read_timeout: std::time::Duration) -> Self {
        let client = stream_error::idle_timeout_client(read_timeout);
        Self { client }
    }
}

impl HttpClient for ReqwestClient {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>> {
        let url = url.to_owned();
        let headers = headers.to_vec();
        let body = body.to_vec();
        Box::pin(async move {
            let mut builder = self.client.post(&url);
            for (key, value) in &headers {
                builder = builder.header(key.as_str(), value.as_str());
            }
            let resp = builder
                .body(body)
                .send()
                .await
                .map_err(|e| transport_error(TransportStage::SendRequest, &e))?;

            let status = resp.status().as_u16();
            let resp_headers: HashMap<String, String> = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_lowercase(), val.to_owned()))
                })
                .collect();
            let resp_body = resp.bytes().await.map_err(read_error("response body"))?;

            Ok(HttpResponse {
                status,
                headers: resp_headers,
                body: resp_body.to_vec(),
            })
        })
    }

    fn post_stream<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
        body: &'a [u8],
        sink: &'a mut dyn HttpStreamSink,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + 'a>> {
        let url = url.to_owned();
        let headers = headers.to_vec();
        let body = body.to_vec();
        Box::pin(async move {
            let mut builder = self.client.post(&url);
            for (key, value) in &headers {
                builder = builder.header(key.as_str(), value.as_str());
            }
            let mut resp = builder
                .body(body)
                .send()
                .await
                .map_err(|e| transport_error(TransportStage::SendRequest, &e))?;

            let status = resp.status().as_u16();
            let resp_headers: HashMap<String, String> = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_lowercase(), val.to_owned()))
                })
                .collect();
            sink.begin(status, &resp_headers)?;

            let mut resp_body = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(read_error("response chunk"))? {
                resp_body.extend_from_slice(&chunk);
                sink.chunk(&chunk)?;
                if sink.is_complete() {
                    break;
                }
            }

            Ok(HttpResponse {
                status,
                headers: resp_headers,
                body: resp_body,
            })
        })
    }
}

// ── AnthropicProvider ──────────────────────────────────────────────

/// Anthropic API provider.
pub struct AnthropicProvider {
    api_key: String,
    model: String,
    http: Box<dyn HttpClient>,
    max_output_tokens: u32,
    legacy_context: bool,
    prompt_caching: bool,
    history_edits: bool,
    base_url: Option<String>,
}

impl AnthropicProvider {
    /// Create a new Anthropic provider with the given API key and model.
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into().trim().to_owned(),
            model: model.into(),
            http: Box::new(ReqwestClient::new()),
            max_output_tokens: output_cap::DEFAULT_MAX_OUTPUT_TOKENS,
            legacy_context: false,
            prompt_caching: false,
            history_edits: false,
            base_url: None,
        }
    }

    pub(crate) fn with_legacy_context(mut self) -> Self {
        self.legacy_context = true;
        self
    }

    /// Per-request output token cap (`max_tokens` on the wire).
    pub fn with_max_output_tokens(mut self, max_output_tokens: u32) -> Self {
        self.max_output_tokens = max_output_tokens.max(1);
        self
    }

    /// Ask Anthropic to cache the request prefix. An agent loop resends its
    /// whole history every call, so a later call can read that prefix at the
    /// model's cache-read rate instead of the input rate. S065 lists when a
    /// read happens and what a miss costs.
    pub fn with_prompt_caching(mut self) -> Self {
        self.prompt_caching = true;
        self
    }

    /// Whether requests ask for prompt caching.
    pub fn prompt_caching(&self) -> bool {
        self.prompt_caching
    }

    /// Declare that the host edits earlier messages between calls, as a
    /// context strategy that masks old tool results does. Such an edit
    /// invalidates the thinking blocks after it, and a model that enforces
    /// this rejects the request; with this on, Anthropic drops those blocks
    /// and answers (S069).
    pub fn with_history_edits(mut self) -> Self {
        self.history_edits = true;
        self
    }

    /// Whether the host declared that it edits earlier messages.
    pub fn history_edits(&self) -> bool {
        self.history_edits
    }

    fn request<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        max_tokens: u32,
    ) -> api_types::ApiRequest<'a> {
        let mut request = api_types::build_request_parts(messages, tools, &self.model, max_tokens);
        if self.prompt_caching && request.ends_with_hint_text {
            // Automatic caching would end the cached prefix at the hint.
            if let Some(before_hint) = request.messages.len().checked_sub(2) {
                request.cache_breakpoints.push(before_hint);
                request.cache_breakpoints.dedup();
            }
        } else if self.prompt_caching {
            request.cache_control = Some(api_types::CacheControl::EPHEMERAL);
        } else {
            request.cache_breakpoints.clear();
        }
        // Tools lead the request, so agents that share them but not their
        // system prompt can still read them from the cache.
        if self.prompt_caching
            && cache_breakpoints::has_room(
                request.cache_breakpoints.len(),
                request.cache_control.is_some(),
            )
            && let Some(tool) = request.tools.last_mut()
        {
            tool.cache_control = Some(api_types::CacheControl::EPHEMERAL);
        }
        if self.history_edits {
            request.thinking = Some(edited_history::DROP_INVALIDATED_THINKING);
        }
        request
    }

    fn headers(&self, request: &api_types::ApiRequest<'_>) -> Vec<(String, String)> {
        let mut headers = vec![
            ("x-api-key".to_owned(), self.api_key.clone()),
            (
                "anthropic-version".to_owned(),
                super::ANTHROPIC_VERSION.to_owned(),
            ),
            ("content-type".to_owned(), "application/json".to_owned()),
        ];
        let mut betas = Vec::new();
        if self.history_edits {
            betas.push(edited_history::BETA);
        }
        if request.messages.iter().any(|m| m.clear_at.is_some()) {
            betas.push(mid_system::BETA);
        }
        if !betas.is_empty() {
            headers.push(("anthropic-beta".to_owned(), betas.join(",")));
        }
        headers
    }

    /// Create a provider with a custom HTTP client (for testing).
    #[cfg(test)]
    pub(crate) fn with_http_client(
        api_key: impl Into<String>,
        model: impl Into<String>,
        http: Box<dyn HttpClient>,
    ) -> Self {
        // Every test provider records into the one process-wide test recorder,
        // whichever test module reaches the meters first.
        let _ = tests::test_meter_provider();
        Self {
            api_key: api_key.into(),
            model: model.into(),
            http,
            max_output_tokens: output_cap::DEFAULT_MAX_OUTPUT_TOKENS,
            legacy_context: false,
            prompt_caching: false,
            history_edits: false,
            base_url: None,
        }
    }

    /// Send requests to `<base_url>/v1/messages` instead of Anthropic's API (S007).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// `chat`, with the request naming one tool the model must call (S007).
    pub fn chat_forcing_tool<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        tool_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        self.chat_with_tool_choice(messages, tools, budget, Some(tool_name))
    }

    /// Returns the configured model name.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The per-request output token cap this provider sends.
    pub fn max_output_tokens(&self) -> u32 {
        self.max_output_tokens
    }
}

/// Parse a streaming SSE response body into a single `ProviderResponse`.
///
/// Anthropic SSE events follow this pattern:
/// - `message_start`: contains the message ID and initial usage (input_tokens)
/// - `content_block_start`: signals a new content block — for `tool_use` blocks,
///   this carries the block's `id` and `name`
/// - `content_block_delta`: incremental updates — `text_delta` for text blocks,
///   `input_json_delta` (with `partial_json`) for tool_use blocks
/// - `content_block_stop`: finalizes a block. For tool_use blocks we parse the
///   accumulated partial_json into a `ToolCallMessage`.
/// - `message_delta`: contains stop_reason and final usage (output_tokens)
/// - `message_stop`: signals the end of the stream
fn parse_sse_to_provider_response(
    body: &[u8],
    model: &str,
    api_key: &str,
) -> Result<ProviderResponse, ProviderError> {
    let text = std::str::from_utf8(body)
        .map_err(|e| ProviderError::Other(format!("SSE body is not valid UTF-8: {e}")))?;

    let mut accumulator = AnthropicSseAccumulator::new(model, api_key, None);
    for line in text.lines() {
        if let Some(event) = sse_event(line.trim())? {
            accumulator.process_event(event)?;
        }
    }
    Ok(accumulator.finish())
}

fn sse_event(line: &str) -> Result<Option<serde_json::Value>, ProviderError> {
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(None);
    };
    if data.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(data)
        .map(Some)
        .map_err(|_| ProviderError::Other("invalid Anthropic SSE event JSON".into()))
}

struct AnthropicSseAccumulator<'a> {
    model: String,
    provider_sink: Option<&'a dyn ProviderStreamSink>,
    response_id: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_write_input_tokens: u64,
    content: String,
    stop_reason: Option<String>,
    pending_tool_blocks: std::collections::BTreeMap<u64, (String, String, String)>,
    pending_thinking_blocks: std::collections::BTreeMap<u64, (String, Option<String>)>,
    completed_provider_blocks: std::collections::BTreeMap<u64, ProviderContentBlock>,
    tool_block_indices: std::collections::BTreeSet<u64>,
    thinking_indices: std::collections::BTreeSet<u64>,
    tool_calls: Vec<simulacra_types::ToolCallMessage>,
    api_key: String,
}

impl<'a> AnthropicSseAccumulator<'a> {
    fn new(model: &str, api_key: &str, provider_sink: Option<&'a dyn ProviderStreamSink>) -> Self {
        Self {
            api_key: api_key.to_owned(),
            model: model.to_owned(),
            provider_sink,
            response_id: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            content: String::new(),
            stop_reason: None,
            pending_tool_blocks: std::collections::BTreeMap::new(),
            pending_thinking_blocks: std::collections::BTreeMap::new(),
            completed_provider_blocks: std::collections::BTreeMap::new(),
            tool_block_indices: std::collections::BTreeSet::new(),
            thinking_indices: std::collections::BTreeSet::new(),
            tool_calls: Vec::new(),
        }
    }

    fn process_event(&mut self, event: serde_json::Value) -> Result<(), ProviderError> {
        match event.get("type").and_then(|t| t.as_str()) {
            Some("message_start") => self.process_message_start(&event),
            Some("content_block_start") => self.process_content_block_start(&event),
            Some("content_block_delta") => self.process_content_block_delta(&event),
            Some("content_block_stop") => self.process_content_block_stop(&event)?,
            Some("message_delta") => self.process_message_delta(&event),
            Some("message_stop") => {}
            Some("error") => {
                return Err(stream_error::from_event_masking(&event, &self.api_key));
            }
            _ => {}
        }
        Ok(())
    }

    fn process_message_start(&mut self, event: &serde_json::Value) {
        if let Some(msg) = event.get("message") {
            self.response_id = msg.get("id").and_then(|v| v.as_str()).map(String::from);
            edited_history::record_dropped_thinking(msg.get("input_transformations"), &self.model);
            self.update_usage(&msg["usage"]);
        }
    }

    // Usage snapshots are cumulative. Later updates can omit unchanged counters.
    fn update_usage(&mut self, usage: &serde_json::Value) {
        for (field, count) in [
            ("input_tokens", &mut self.input_tokens),
            ("output_tokens", &mut self.output_tokens),
            ("cache_read_input_tokens", &mut self.cache_read_input_tokens),
            (
                "cache_creation_input_tokens",
                &mut self.cache_write_input_tokens,
            ),
        ] {
            if let Some(value) = usage[field].as_u64() {
                *count = value;
            }
        }
    }

    fn process_content_block_start(&mut self, event: &serde_json::Value) {
        let index = event.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
        let Some(block) = event.get("content_block") else {
            return;
        };
        match block.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.pending_tool_blocks
                    .insert(index, (id, name, String::new()));
                self.tool_block_indices.insert(index);
                if let Some((id, name, _)) = self.pending_tool_blocks.get(&index)
                    && let Some(provider_sink) = self.provider_sink
                {
                    provider_sink.emit(ProviderStreamEvent::ToolCallDelta {
                        index,
                        tool_call_id: (!id.is_empty()).then(|| id.clone()),
                        name: (!name.is_empty()).then(|| name.clone()),
                        arguments_delta: String::new(),
                    });
                }
            }
            "thinking" => {
                let thinking = block
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let signature = block
                    .get("signature")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                self.pending_thinking_blocks
                    .insert(index, (thinking, signature));
                self.thinking_indices.insert(index);
                if let Some(provider_sink) = self.provider_sink {
                    provider_sink.emit(ProviderStreamEvent::ThinkingStart);
                }
            }
            "redacted_thinking" => {
                self.completed_provider_blocks.insert(
                    index,
                    ProviderContentBlock {
                        provider: "anthropic".to_string(),
                        value: serde_json::json!({
                            "type": "redacted_thinking",
                            "data": block.get("data").and_then(|v| v.as_str()).unwrap_or(""),
                        }),
                    },
                );
            }
            _ => {}
        }
    }

    fn process_content_block_delta(&mut self, event: &serde_json::Value) {
        let index = event.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
        let Some(delta) = event.get("delta") else {
            return;
        };
        match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "text_delta" => {
                if let Some(text_delta) = delta.get("text").and_then(|v| v.as_str()) {
                    self.push_text_delta(text_delta);
                }
            }
            "input_json_delta" => {
                if let Some(partial) = delta.get("partial_json").and_then(|v| v.as_str())
                    && let Some(entry) = self.pending_tool_blocks.get_mut(&index)
                {
                    entry.2.push_str(partial);
                    if let Some(provider_sink) = self.provider_sink {
                        provider_sink.emit(ProviderStreamEvent::ToolCallDelta {
                            index,
                            tool_call_id: (!entry.0.is_empty()).then(|| entry.0.clone()),
                            name: (!entry.1.is_empty()).then(|| entry.1.clone()),
                            arguments_delta: partial.to_owned(),
                        });
                    }
                }
            }
            "thinking_delta" if self.thinking_indices.contains(&index) => {
                if let Some(text) = delta
                    .get("thinking")
                    .or_else(|| delta.get("text"))
                    .and_then(|v| v.as_str())
                {
                    if let Some((thinking, _)) = self.pending_thinking_blocks.get_mut(&index) {
                        thinking.push_str(text);
                    }
                    if !text.is_empty()
                        && let Some(provider_sink) = self.provider_sink
                    {
                        provider_sink.emit(ProviderStreamEvent::ThinkingDelta {
                            text: text.to_owned(),
                        });
                    }
                }
            }
            "signature_delta" if self.thinking_indices.contains(&index) => {
                if let Some(signature) = delta.get("signature").and_then(|v| v.as_str())
                    && let Some((_, pending_signature)) =
                        self.pending_thinking_blocks.get_mut(&index)
                {
                    *pending_signature = Some(signature.to_string());
                }
            }
            _ => {
                if let Some(text_delta) = delta.get("text").and_then(|v| v.as_str()) {
                    self.push_text_delta(text_delta);
                }
            }
        }
    }

    fn push_text_delta(&mut self, text_delta: &str) {
        self.content.push_str(text_delta);
        if let Some(provider_sink) = self.provider_sink
            && !text_delta.is_empty()
        {
            provider_sink.emit(ProviderStreamEvent::TextDelta {
                text: text_delta.to_owned(),
            });
        }
    }

    fn process_content_block_stop(
        &mut self,
        event: &serde_json::Value,
    ) -> Result<(), ProviderError> {
        let index = event.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
        if self.tool_block_indices.remove(&index)
            && let Some((id, name, args_str)) = self.pending_tool_blocks.remove(&index)
        {
            // Buffered SSE historically treats whitespace as no fragments.
            // In a requested stream, any bytes must form a JSON object.
            if args_str.is_empty() || (self.provider_sink.is_none() && args_str.trim().is_empty()) {
                self.tool_calls.push(simulacra_types::ToolCallMessage {
                    id,
                    name,
                    arguments: serde_json::Value::Object(serde_json::Map::new()),
                });
            } else {
                match serde_json::from_str::<serde_json::Value>(&args_str) {
                    Ok(arguments) if self.provider_sink.is_some() && !arguments.is_object() => {
                        return Err(ProviderError::Other(
                            "Anthropic stream tool arguments must be a JSON object".into(),
                        ));
                    }
                    Ok(arguments) => {
                        self.tool_calls.push(simulacra_types::ToolCallMessage {
                            id,
                            name,
                            arguments,
                        });
                    }
                    Err(e) => {
                        // Must not silently drop or execute with fabricated
                        // empty args: fail the whole turn visibly instead of
                        // completing as if this call never happened. Length
                        // only — never the raw (possibly sensitive) argument
                        // text.
                        let raw_len = args_str.len();
                        // The streaming path reports this failure at the request
                        // boundary with only the length and requested model.
                        let name = if self.provider_sink.is_some() {
                            crate::transport::scrub_upstream_text(&name, &[&self.api_key])
                        } else {
                            tracing::warn!(
                                tool_name = name.as_str(),
                                raw_args_len = raw_len,
                                error = %e,
                                "tool_use input_json failed to parse; failing the turn"
                            );
                            name
                        };
                        return Err(ProviderError::MalformedToolInput {
                            tool_name: name,
                            raw_len,
                        });
                    }
                }
            }
        }
        if self.thinking_indices.remove(&index)
            && let Some((thinking, signature)) = self.pending_thinking_blocks.remove(&index)
        {
            if signature.is_none() {
                tracing::warn!(
                    "Anthropic streaming thinking block ended without a signature_delta; continued requests may be rejected"
                );
            }
            self.completed_provider_blocks.insert(
                index,
                ProviderContentBlock {
                    provider: "anthropic".to_string(),
                    value: serde_json::json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": signature,
                    }),
                },
            );
            if let Some(provider_sink) = self.provider_sink {
                provider_sink.emit(ProviderStreamEvent::ThinkingEnd);
            }
        }
        Ok(())
    }

    fn process_message_delta(&mut self, event: &serde_json::Value) {
        if let Some(reason) = event["delta"]["stop_reason"].as_str() {
            self.stop_reason = Some(reason.to_owned());
        }
        self.update_usage(&event["usage"]);
    }

    fn finish(mut self) -> ProviderResponse {
        let finish_reason = api_types::map_stop_reason(self.stop_reason.as_deref());

        // A tool_use block with no content_block_stop (stream cut mid-call)
        // never became a ToolCallMessage; name it so the drop isn't silent.
        if !self.pending_tool_blocks.is_empty() {
            let tool_names: Vec<&str> = self
                .pending_tool_blocks
                .values()
                .map(|(_, name, _)| name.as_str())
                .collect();
            tracing::warn!(
                finish_reason = ?finish_reason,
                tool_names = ?tool_names,
                "tool_use block still open when the stream finished; dropping incomplete tool call(s)"
            );
        }
        api_types::drop_tool_calls_unless_tool_use(&finish_reason, &mut self.tool_calls);

        let provider_content = self.completed_provider_blocks.into_values().collect();

        ProviderResponse {
            message: Message {
                role: Role::Assistant,
                content: self.content,
                tool_calls: self.tool_calls,
                tool_call_id: None,
                provider_content,
            },
            token_usage: TokenUsage {
                input_tokens: self
                    .input_tokens
                    .saturating_add(self.cache_read_input_tokens)
                    .saturating_add(self.cache_write_input_tokens),
                output_tokens: self.output_tokens,
                cache_read_input_tokens: self.cache_read_input_tokens,
                cache_write_input_tokens: self.cache_write_input_tokens,
            },
            finish_reason,
            provider_response_id: self.response_id,
            model: self.model,
        }
    }
}

// Only an opted-in stream requires the Messages protocol's terminal event.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MessagePhase {
    AwaitingStart,
    Content,
    Finalizing,
    Stopped,
}

struct AnthropicStreamEmitter<'a> {
    accumulator: AnthropicSseAccumulator<'a>,
    integrity: StreamIntegrity,
    phase: MessagePhase,
    served_model: Option<String>,
    active: bool,
    pending: Vec<u8>,
}

impl<'a> AnthropicStreamEmitter<'a> {
    fn new(model: &str, api_key: &str, provider_sink: &'a dyn ProviderStreamSink) -> Self {
        Self {
            accumulator: AnthropicSseAccumulator::new(model, api_key, Some(provider_sink)),
            integrity: StreamIntegrity::default(),
            phase: MessagePhase::AwaitingStart,
            served_model: None,
            active: false,
            pending: Vec::new(),
        }
    }

    fn finish(mut self) -> Result<ProviderResponse, ProviderError> {
        if self.active && !self.is_complete() && !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.process_line_bytes(line)?;
        }
        if !self.is_complete() {
            return Err(ProviderError::Other(
                "Anthropic stream ended without message_stop".into(),
            ));
        }
        let mut reply = self.accumulator.finish();
        if let Some(model) = self.served_model {
            reply.model = model;
        }
        Ok(reply)
    }

    fn push_bytes(&mut self, chunk: &[u8]) -> Result<(), ProviderError> {
        if !self.active || self.is_complete() {
            return Ok(());
        }
        self.pending.extend_from_slice(chunk);
        while let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
            let line = self.pending.drain(..=pos).collect::<Vec<_>>();
            self.process_line_bytes(line)?;
            if self.is_complete() {
                break;
            }
        }
        Ok(())
    }

    fn process_line_bytes(&mut self, mut line: Vec<u8>) -> Result<(), ProviderError> {
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        let line = std::str::from_utf8(&line)
            .map_err(|e| ProviderError::Other(format!("SSE line is not valid UTF-8: {e}")))?;
        self.process_line(line.trim())
    }

    fn process_line(&mut self, line: &str) -> Result<(), ProviderError> {
        use MessagePhase::*;

        let Some(event) = sse_event(line)? else {
            return Ok(());
        };
        let invalid = || ProviderError::Other("invalid Anthropic stream message boundaries".into());
        match event["type"].as_str() {
            Some("message_start") => {
                let message = &event["message"];
                if self.phase != AwaitingStart
                    || message["id"].as_str().is_none_or(|id| id.trim().is_empty())
                    || message.get("type").is_some_and(|kind| kind != "message")
                    || message.get("role").is_some_and(|role| role != "assistant")
                {
                    return Err(invalid());
                }
                self.integrity.usage(message.get("usage"), true)?;
                self.served_model = message["model"]
                    .as_str()
                    .filter(|model| !model.trim().is_empty())
                    .map(String::from);
                self.phase = Content;
            }
            Some("content_block_start" | "content_block_delta" | "content_block_stop")
                if self.phase != Content =>
            {
                return Err(invalid());
            }
            Some("content_block_start") => self.integrity.start(&event)?,
            Some("content_block_delta") => self.integrity.delta(&event)?,
            Some("content_block_stop") => self.integrity.stop(&event)?,
            Some("message_delta") => {
                let reason = &event["delta"]["stop_reason"];
                if !matches!(self.phase, Content | Finalizing)
                    || !(reason.is_null() || reason.is_string())
                {
                    return Err(invalid());
                }
                self.integrity.usage(event.get("usage"), false)?;
                self.phase = Finalizing;
            }
            Some("message_stop") => {
                let reason = self.accumulator.stop_reason.as_deref().unwrap_or_default();
                if self.phase != Finalizing
                    || reason.trim().is_empty()
                    || (reason == "tool_use"
                        && (self.accumulator.tool_calls.is_empty()
                            || !self.accumulator.pending_tool_blocks.is_empty()))
                {
                    return Err(invalid());
                }
                self.integrity.require_usage()?;
                self.phase = Stopped;
            }
            // Errors, pings and extension events can arrive outside a message.
            _ => {}
        }
        self.accumulator.process_event(event)
    }
}

impl HttpStreamSink for AnthropicStreamEmitter<'_> {
    fn begin(
        &mut self,
        status: u16,
        headers: &HashMap<String, String>,
    ) -> Result<(), ProviderError> {
        self.active = status == 200
            && headers
                .get("content-type")
                .is_some_and(|ct| ct.contains("text/event-stream"));
        Ok(())
    }

    fn chunk(&mut self, chunk: &[u8]) -> Result<(), ProviderError> {
        self.push_bytes(chunk)
    }

    fn is_complete(&self) -> bool {
        self.phase == MessagePhase::Stopped
    }
}

fn check_http_status(response: &HttpResponse, api_key: &str) -> Result<(), ProviderError> {
    let status = response.status;
    if status == 200 {
        return Ok(());
    }

    if status == 429 {
        let retry_after_ms = response
            .headers
            .get("retry-after")
            .and_then(|v| v.parse::<u64>().ok())
            .map(|secs| secs.saturating_mul(1000));
        tracing::warn!(
            error_type = "rate_limit",
            status,
            "provider error: rate limited"
        );
        return Err(ProviderError::RateLimit { retry_after_ms });
    }

    // Upstream text can echo prompt data even after credential scrubbing.
    // Keep it in the returned diagnostic only.
    let message = serde_json::from_slice::<api_types::ApiErrorResponse>(&response.body)
        .map(|e| e.error.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(&response.body).into_owned());
    let message = crate::transport::scrub_upstream_text(&message, &[api_key]);
    let err = ProviderError::classify(status, message);
    if err.is_retryable() {
        tracing::warn!(
            error_type = "server_error",
            status,
            "provider error: retryable"
        );
    } else {
        tracing::error!(
            error_type = "client_error",
            status,
            "provider error: non-retryable"
        );
    }
    Err(err)
}

impl Provider for AnthropicProvider {
    fn profile(&self) -> Option<crate::ProviderProfile> {
        Some(super::policy::profile(
            &self.model,
            self.max_output_tokens,
            self.legacy_context,
        ))
    }

    fn chat_forcing_tool<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        tool_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        AnthropicProvider::chat_forcing_tool(self, messages, tools, budget, tool_name)
    }

    fn chat<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        self.chat_with_tool_choice(messages, tools, budget, None)
    }

    fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
        Some(self)
    }
}

impl AnthropicProvider {
    fn chat_with_tool_choice<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        forced_tool: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        // S007: Budget is checked BEFORE making the API call.
        // Do synchronous work (budget check, serialization) before entering async.
        let budget_check = budget.check_budget();
        if let Err(e) = budget_check {
            return Box::pin(async move { Err(ProviderError::BudgetExhausted(e)) });
        }

        // Build and serialize the request body synchronously.
        let endpoint = match endpoint::resolve(self.base_url.as_deref()) {
            Ok(e) => e,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let max_tokens = output_cap::request_max_tokens(budget, self.max_output_tokens);
        let mut api_req = self.request(messages, tools, max_tokens);
        api_req.tool_choice = forced_tool.map(|name| api_types::ToolChoice::Tool { name });
        let body = match api_req.body() {
            Ok(b) => b,
            Err(e) => {
                return Box::pin(async move {
                    Err(ProviderError::Other(format!(
                        "request serialization failed: {e}"
                    )))
                });
            }
        };

        let headers = self.headers(&api_req);

        let http = &*self.http;
        let model = self.model.clone();
        let api_key = self.api_key.clone();

        // S010: Create the OTel GenAI span with pre-call attributes.
        // Response attributes (token counts, response ID, finish reasons) are
        // recorded after the HTTP call completes.
        let otel_name = format!("chat {model}");
        let span = tracing::info_span!(
            "chat",
            "otel.name" = otel_name.as_str(),
            "gen_ai.operation.name" = "chat",
            "gen_ai.request.model" = model.as_str(),
            "gen_ai.provider.name" = "anthropic",
            "gen_ai.request.max_tokens" = max_tokens as u64,
            "server.address" = endpoint.host.as_str(),
            "server.port" = u64::from(endpoint.port),
            // Response attributes — recorded after the call
            "gen_ai.usage.input_tokens" = tracing::field::Empty,
            "gen_ai.usage.output_tokens" = tracing::field::Empty,
            "gen_ai.response.id" = tracing::field::Empty,
            "gen_ai.response.finish_reasons" = tracing::field::Empty,
        );

        let fut = async move {
            let call_start = std::time::Instant::now();

            let http_resp = http.post(&endpoint.url, &headers, &body).await?;

            check_http_status(&http_resp, &api_key)?;

            // Detect streaming (SSE) vs synchronous JSON response.
            let is_sse = http_resp
                .headers
                .get("content-type")
                .map(|ct| ct.contains("text/event-stream"))
                .unwrap_or(false);

            let provider_resp = if is_sse {
                parse_sse_to_provider_response(&http_resp.body, &model, &api_key)?
            } else {
                let api_resp: api_types::ApiResponse = serde_json::from_slice(&http_resp.body)
                    .map_err(|e| {
                        ProviderError::Other(crate::transport::scrub_upstream_text(
                            &format!("failed to parse Anthropic response: {e}"),
                            &[&api_key],
                        ))
                    })?;
                edited_history::record_dropped_thinking(
                    Some(&api_resp.input_transformations),
                    &model,
                );
                api_types::into_provider_response(api_resp)
            };

            // S010: Record response attributes on the span
            let current_span = tracing::Span::current();
            current_span.record(
                "gen_ai.usage.input_tokens",
                provider_resp.token_usage.input_tokens,
            );
            current_span.record(
                "gen_ai.usage.output_tokens",
                provider_resp.token_usage.output_tokens,
            );
            if let Some(ref id) = provider_resp.provider_response_id {
                current_span.record("gen_ai.response.id", id.as_str());
            }
            // Raw provider value, not the enum's Debug name, so an `Other`
            // reason surfaces its actual stop_reason (e.g. ["refusal"]).
            let finish_reason_str =
                serde_json::to_string(provider_resp.finish_reason.as_raw()).unwrap_or_default();
            let finish_reasons = format!("[{finish_reason_str}]");
            current_span.record("gen_ai.response.finish_reasons", finish_reasons.as_str());

            // S010: Emit token usage histogram event
            let total_tokens = provider_resp.token_usage.total();
            tracing::info!(
                gen_ai.client.token.usage = total_tokens,
                gen_ai.usage.input_tokens = provider_resp.token_usage.input_tokens,
                gen_ai.usage.output_tokens = provider_resp.token_usage.output_tokens,
                gen_ai.operation.name = "chat",
                gen_ai.request.model = model.as_str(),
                operation = "chat",
                model = model.as_str(),
                "token usage"
            );

            // S010: Emit operation duration histogram event
            let duration_secs = call_start.elapsed().as_secs_f64();
            tracing::info!(
                gen_ai.client.operation.duration = duration_secs,
                gen_ai.operation.name = "chat",
                gen_ai.request.model = model.as_str(),
                operation = "chat",
                model = model.as_str(),
                "operation duration"
            );

            // S010: Emit tool call counter events
            for tc in &provider_resp.message.tool_calls {
                tracing::info!(
                    simulacra.tool.calls = 1u64,
                    tool_name = tc.name.as_str(),
                    source = "builtin",
                    "tool call"
                );
            }

            // Budget accounting is the caller's responsibility (AgentLoop).
            // Provider returns token usage but does not mutate the budget.

            // S010: Record OTel meter observations
            let meters = ProviderMeters::get();
            let attrs = &[
                KeyValue::new("gen_ai.operation.name", "chat"),
                KeyValue::new("gen_ai.request.model", model.clone()),
                KeyValue::new("gen_ai.provider.name", "anthropic"),
            ];
            meters
                .duration_histogram
                .record(call_start.elapsed().as_secs_f64() * 1000.0, attrs);
            meters.token_usage_histogram.record(
                provider_resp.token_usage.input_tokens,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", model.clone()),
                    KeyValue::new("gen_ai.provider.name", "anthropic"),
                    KeyValue::new("gen_ai.token.type", "input"),
                ],
            );
            meters.token_usage_histogram.record(
                provider_resp.token_usage.output_tokens,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", model.clone()),
                    KeyValue::new("gen_ai.provider.name", "anthropic"),
                    KeyValue::new("gen_ai.token.type", "output"),
                ],
            );
            meters.record_cache_usage(&provider_resp.token_usage, &model);

            Ok(provider_resp)
        };
        Box::pin(fut.instrument(span))
    }
}

impl StreamingProvider for AnthropicProvider {
    fn chat_stream<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        stream_sink: &'a dyn ProviderStreamSink,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        let budget_check = budget.check_budget();
        if let Err(e) = budget_check {
            return Box::pin(async move { Err(ProviderError::BudgetExhausted(e)) });
        }

        let endpoint = match endpoint::resolve(self.base_url.as_deref()) {
            Ok(e) => e,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let max_tokens = output_cap::request_max_tokens(budget, self.max_output_tokens);
        let mut api_req = self.request(messages, tools, max_tokens);
        api_req.stream = true;
        let body = match api_req.body() {
            Ok(b) => b,
            Err(e) => {
                return Box::pin(async move {
                    Err(ProviderError::Other(format!(
                        "request serialization failed: {e}"
                    )))
                });
            }
        };

        let headers = self.headers(&api_req);

        let http = &*self.http;
        let model = self.model.clone();
        let api_key = self.api_key.clone();
        let otel_name = format!("chat {model}");
        let span = tracing::info_span!(
            "chat",
            "otel.name" = otel_name.as_str(),
            "gen_ai.operation.name" = "chat",
            "gen_ai.request.model" = model.as_str(),
            "gen_ai.provider.name" = "anthropic",
            "gen_ai.request.max_tokens" = max_tokens as u64,
            "server.address" = endpoint.host.as_str(),
            "server.port" = u64::from(endpoint.port),
            "gen_ai.usage.input_tokens" = tracing::field::Empty,
            "gen_ai.usage.output_tokens" = tracing::field::Empty,
            "gen_ai.response.id" = tracing::field::Empty,
            "gen_ai.response.finish_reasons" = tracing::field::Empty,
        );

        let fut = async move {
            let call_start = std::time::Instant::now();
            let mut emitter = AnthropicStreamEmitter::new(&model, &api_key, stream_sink);
            let received = http
                .post_stream(&endpoint.url, &headers, &body, &mut emitter)
                .await;

            // Only a 200 SSE response activates the emitter. Decoding can
            // fail either in a chunk or while finalizing its last line.
            let provider_resp = if emitter.active {
                received
                    .and_then(|_| emitter.finish())
                    .inspect_err(|error| {
                        stream_error::log_failure(error, &model);
                        ProviderMeters::get().record_stream_duration(call_start, &model);
                    })?
            } else {
                let http_resp = received?;
                check_http_status(&http_resp, &api_key)?;
                let api_resp: api_types::ApiResponse = serde_json::from_slice(&http_resp.body)
                    .map_err(|e| {
                        ProviderError::Other(crate::transport::scrub_upstream_text(
                            &format!("failed to parse Anthropic response: {e}"),
                            &[&api_key],
                        ))
                    })?;
                edited_history::record_dropped_thinking(
                    Some(&api_resp.input_transformations),
                    &model,
                );
                api_types::into_provider_response(api_resp)
            };

            let current_span = tracing::Span::current();
            current_span.record(
                "gen_ai.usage.input_tokens",
                provider_resp.token_usage.input_tokens,
            );
            current_span.record(
                "gen_ai.usage.output_tokens",
                provider_resp.token_usage.output_tokens,
            );
            if let Some(ref id) = provider_resp.provider_response_id {
                current_span.record("gen_ai.response.id", id.as_str());
            }
            // Raw provider value, not the enum's Debug name, so an `Other`
            // reason surfaces its actual stop_reason (e.g. ["refusal"]).
            let finish_reason_str =
                serde_json::to_string(provider_resp.finish_reason.as_raw()).unwrap_or_default();
            let finish_reasons = format!("[{finish_reason_str}]");
            current_span.record("gen_ai.response.finish_reasons", finish_reasons.as_str());

            let total_tokens = provider_resp.token_usage.total();
            tracing::info!(
                gen_ai.client.token.usage = total_tokens,
                gen_ai.usage.input_tokens = provider_resp.token_usage.input_tokens,
                gen_ai.usage.output_tokens = provider_resp.token_usage.output_tokens,
                gen_ai.operation.name = "chat",
                gen_ai.request.model = model.as_str(),
                operation = "chat",
                model = model.as_str(),
                "token usage"
            );
            let meters = ProviderMeters::get();
            meters.record_stream_duration(call_start, &model);
            for tc in &provider_resp.message.tool_calls {
                tracing::info!(
                    simulacra.tool.calls = 1u64,
                    tool_name = tc.name.as_str(),
                    source = "builtin",
                    "tool call"
                );
            }

            meters.token_usage_histogram.record(
                provider_resp.token_usage.input_tokens,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", model.clone()),
                    KeyValue::new("gen_ai.provider.name", "anthropic"),
                    KeyValue::new("gen_ai.token.type", "input"),
                ],
            );
            meters.token_usage_histogram.record(
                provider_resp.token_usage.output_tokens,
                &[
                    KeyValue::new("gen_ai.operation.name", "chat"),
                    KeyValue::new("gen_ai.request.model", model.clone()),
                    KeyValue::new("gen_ai.provider.name", "anthropic"),
                    KeyValue::new("gen_ai.token.type", "output"),
                ],
            );
            meters.record_cache_usage(&provider_resp.token_usage, &model);

            Ok(provider_resp)
        };
        Box::pin(fut.instrument(span))
    }
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use simulacra_types::{FinishReason, ToolDefinition};
    use std::io::Read;
    use std::net::{Shutdown, SocketAddr, TcpListener};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    #[derive(Clone, Debug)]
    enum RecordedMetricValue {
        U64(u64),
        F64(f64),
    }

    #[derive(Clone, Debug)]
    struct RecordedMetric {
        name: String,
        value: RecordedMetricValue,
        attributes: Vec<KeyValue>,
    }

    #[derive(Clone, Default)]
    pub(super) struct TestMeterProvider {
        observations: Arc<Mutex<Vec<RecordedMetric>>>,
    }

    struct TestU64Histogram {
        name: String,
        observations: Arc<Mutex<Vec<RecordedMetric>>>,
    }

    impl opentelemetry::metrics::SyncInstrument<u64> for TestU64Histogram {
        fn measure(&self, value: u64, attributes: &[KeyValue]) {
            self.observations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(RecordedMetric {
                    name: self.name.clone(),
                    value: RecordedMetricValue::U64(value),
                    attributes: attributes.to_vec(),
                });
        }
    }

    struct TestF64Histogram {
        name: String,
        observations: Arc<Mutex<Vec<RecordedMetric>>>,
    }

    impl opentelemetry::metrics::SyncInstrument<f64> for TestF64Histogram {
        fn measure(&self, value: f64, attributes: &[KeyValue]) {
            self.observations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(RecordedMetric {
                    name: self.name.clone(),
                    value: RecordedMetricValue::F64(value),
                    attributes: attributes.to_vec(),
                });
        }
    }

    impl opentelemetry::metrics::InstrumentProvider for TestMeterProvider {
        fn u64_histogram(
            &self,
            builder: opentelemetry::metrics::HistogramBuilder<
                '_,
                opentelemetry::metrics::Histogram<u64>,
            >,
        ) -> opentelemetry::metrics::Histogram<u64> {
            opentelemetry::metrics::Histogram::new(Arc::new(TestU64Histogram {
                name: builder.name.into_owned(),
                observations: Arc::clone(&self.observations),
            }))
        }

        fn f64_histogram(
            &self,
            builder: opentelemetry::metrics::HistogramBuilder<
                '_,
                opentelemetry::metrics::Histogram<f64>,
            >,
        ) -> opentelemetry::metrics::Histogram<f64> {
            opentelemetry::metrics::Histogram::new(Arc::new(TestF64Histogram {
                name: builder.name.into_owned(),
                observations: Arc::clone(&self.observations),
            }))
        }
    }

    impl opentelemetry::metrics::MeterProvider for TestMeterProvider {
        fn meter_with_scope(
            &self,
            _scope: opentelemetry::InstrumentationScope,
        ) -> opentelemetry::metrics::Meter {
            opentelemetry::metrics::Meter::new(Arc::new(self.clone()))
        }
    }

    pub(super) fn test_meter_provider() -> &'static TestMeterProvider {
        static PROVIDER: OnceLock<TestMeterProvider> = OnceLock::new();
        PROVIDER.get_or_init(|| {
            let provider = TestMeterProvider::default();
            opentelemetry::global::set_meter_provider(provider.clone());
            provider
        })
    }

    fn has_attribute(metric: &RecordedMetric, key: &str, value: &str) -> bool {
        metric
            .attributes
            .iter()
            .any(|attribute| attribute.key.as_str() == key && attribute.value.to_string() == value)
    }

    fn has_u64_metric(
        observations: &[RecordedMetric],
        name: &str,
        value: u64,
        provider: &str,
        model: &str,
    ) -> bool {
        observations.iter().any(|metric| {
            metric.name == name
                && matches!(metric.value, RecordedMetricValue::U64(actual) if actual == value)
                && has_attribute(metric, "gen_ai.provider.name", provider)
                && has_attribute(metric, "gen_ai.request.model", model)
        })
    }

    fn has_f64_metric(
        observations: &[RecordedMetric],
        name: &str,
        value: f64,
        provider: &str,
        model: &str,
    ) -> bool {
        observations.iter().any(|metric| {
            metric.name == name
                && matches!(metric.value, RecordedMetricValue::F64(actual) if actual == value)
                && has_attribute(metric, "gen_ai.provider.name", provider)
                && has_attribute(metric, "gen_ai.request.model", model)
        })
    }

    /// A fake HTTP client that returns a pre-configured response.
    struct FakeHttpClient {
        response: Arc<dyn Fn() -> Result<HttpResponse, ProviderError> + Send + Sync>,
    }

    #[derive(Default)]
    struct RecordingProviderStreamSink {
        events: Mutex<Vec<simulacra_types::ProviderStreamEvent>>,
    }

    impl RecordingProviderStreamSink {
        fn texts(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter_map(|event| match event {
                    simulacra_types::ProviderStreamEvent::TextDelta { text } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        fn events(&self) -> Vec<simulacra_types::ProviderStreamEvent> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl simulacra_types::ProviderStreamSink for RecordingProviderStreamSink {
        fn emit(&self, event: simulacra_types::ProviderStreamEvent) {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event);
        }
    }

    impl FakeHttpClient {
        fn with_response(status: u16, body: &[u8]) -> Self {
            let body = body.to_vec();
            Self {
                response: Arc::new(move || {
                    Ok(HttpResponse {
                        status,
                        headers: HashMap::new(),
                        body: body.clone(),
                    })
                }),
            }
        }

        fn with_response_and_headers(
            status: u16,
            body: &[u8],
            headers: HashMap<String, String>,
        ) -> Self {
            let body = body.to_vec();
            Self {
                response: Arc::new(move || {
                    Ok(HttpResponse {
                        status,
                        headers: headers.clone(),
                        body: body.clone(),
                    })
                }),
            }
        }
    }

    impl HttpClient for FakeHttpClient {
        fn post(
            &self,
            _url: &str,
            _headers: &[(String, String)],
            _body: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>>
        {
            let resp_fn = Arc::clone(&self.response);
            Box::pin(async move { resp_fn() })
        }

        fn post_stream<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a [(String, String)],
            _body: &'a [u8],
            sink: &'a mut dyn HttpStreamSink,
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + 'a>>
        {
            let resp_fn = Arc::clone(&self.response);
            Box::pin(async move {
                let response = resp_fn()?;
                sink.begin(response.status, &response.headers)?;
                sink.chunk(&response.body)?;
                Ok(HttpResponse {
                    status: response.status,
                    headers: response.headers,
                    body: Vec::new(),
                })
            })
        }
    }

    /// A fake that captures the request body for inspection.
    struct CapturingHttpClient {
        captured: Arc<tokio::sync::Mutex<Vec<Vec<u8>>>>,
        status: u16,
        response_body: Vec<u8>,
    }

    impl CapturingHttpClient {
        fn new(status: u16, response_body: &[u8]) -> (Self, Arc<tokio::sync::Mutex<Vec<Vec<u8>>>>) {
            let captured = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            (
                Self {
                    captured: Arc::clone(&captured),
                    status,
                    response_body: response_body.to_vec(),
                },
                captured,
            )
        }
    }

    impl HttpClient for CapturingHttpClient {
        fn post(
            &self,
            _url: &str,
            _headers: &[(String, String)],
            body: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>>
        {
            let captured = Arc::clone(&self.captured);
            let body = body.to_vec();
            let status = self.status;
            let response_body = self.response_body.clone();
            Box::pin(async move {
                captured.lock().await.push(body);
                Ok(HttpResponse {
                    status,
                    headers: HashMap::new(),
                    body: response_body,
                })
            })
        }
    }

    fn success_response_json() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "id": "msg_test123",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Hello, world!"}
            ],
            "model": "claude-sonnet-4-20250514",
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 25}
        }))
        .unwrap()
    }

    fn cached_success_response_json(input_tokens: u64, output_tokens: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "id": "msg_cached123",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Cached hello."}
            ],
            "model": "claude-sonnet-4-20250514",
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": input_tokens,
                "cache_read_input_tokens": 17,
                "cache_creation_input_tokens": 9,
                "output_tokens": output_tokens
            }
        }))
        .unwrap()
    }

    fn tool_use_response_json() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "id": "msg_tool456",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Let me check the weather."},
                {
                    "type": "tool_use",
                    "id": "toolu_abc123",
                    "name": "get_weather",
                    "input": {"location": "San Francisco"}
                }
            ],
            "model": "claude-sonnet-4-20250514",
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 50, "output_tokens": 100}
        }))
        .unwrap()
    }

    fn thinking_text_response_json() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "id": "msg_thinking_text",
            "type": "message",
            "role": "assistant",
            "content": [
                {
                    "type": "thinking",
                    "thinking": "I should reason briefly before answering.",
                    "signature": "sig-test"
                },
                {"type": "text", "text": "Final answer."}
            ],
            "model": "claude-sonnet-5",
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 12, "output_tokens": 34}
        }))
        .unwrap()
    }

    fn thinking_tool_use_response_json() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "id": "msg_thinking_tool",
            "type": "message",
            "role": "assistant",
            "content": [
                {
                    "type": "redacted_thinking",
                    "data": "encrypted-thinking"
                },
                {
                    "type": "tool_use",
                    "id": "toolu_thinking",
                    "name": "file_read",
                    "input": {"path": "/workspace/specs/S054-child-agent-orchestration.md"}
                }
            ],
            "model": "claude-fable-5",
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 55, "output_tokens": 89}
        }))
        .unwrap()
    }

    fn streaming_response_body() -> Vec<u8> {
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stream789\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\", stream!\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )
        .as_bytes()
        .to_vec()
    }

    fn cached_streaming_response_body_with_usage(
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
        output_tokens: u64,
    ) -> Vec<u8> {
        format!(
            concat!(
            "event: message_start\n",
            "data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_cached_stream\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"usage\":{{\"input_tokens\":{},\"cache_read_input_tokens\":{},\"cache_creation_input_tokens\":{},\"output_tokens\":0}}}}}}\n\n",
            "event: content_block_start\n",
            "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
            "event: content_block_delta\n",
            "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"Cached\"}}}}\n\n",
            "event: message_delta\n",
            "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":{}}}}}\n\n",
            "event: message_stop\n",
            "data: {{\"type\":\"message_stop\"}}\n\n"
            ),
            input_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            output_tokens,
        )
        .into_bytes()
    }

    fn cached_streaming_response_body() -> Vec<u8> {
        cached_streaming_response_body_with_usage(11, 5, 3, 7)
    }

    fn token_usage_json(response: &ProviderResponse) -> serde_json::Value {
        serde_json::to_value(&response.token_usage).expect("token usage should serialize")
    }

    fn streaming_thinking_tool_use_body() -> Vec<u8> {
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_thinking_stream\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-fable-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"encrypted-stream\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"inspect inputs\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-stream\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_thinking_stream\",\"name\":\"file_read\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"/workspace/AGENTS.md\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes()
        .to_vec()
    }

    fn fresh_budget() -> ResourceBudget {
        let _ = test_meter_provider();
        ResourceBudget::new(100_000, 100, Decimal::new(100, 0), 10)
    }

    fn exhausted_budget() -> ResourceBudget {
        let mut b = ResourceBudget::new(100, 100, Decimal::new(100, 0), 10);
        b.used_tokens = 100; // at limit
        b
    }

    fn assert_transport_retryable(err: ProviderError) {
        assert!(
            matches!(&err, ProviderError::Transport(_)),
            "transport failures must be classified as ProviderError::Transport, got: {err:?}"
        );
        assert!(
            err.is_retryable(),
            "ProviderError::Transport must be retryable, got: {err:?}"
        );
    }

    struct LocalHttpServer {
        addr: SocketAddr,
        release: Option<mpsc::Sender<()>>,
        handle: Option<JoinHandle<()>>,
    }

    impl LocalHttpServer {
        fn abort_connection() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("localhost fixture should bind");
            let addr = listener
                .local_addr()
                .expect("localhost fixture should expose an address");
            let handle = std::thread::spawn(move || {
                let (stream, _) = listener
                    .accept()
                    .expect("fixture should accept one request");
                let _ = stream.shutdown(Shutdown::Both);
            });
            Self {
                addr,
                release: None,
                handle: Some(handle),
            }
        }

        fn stall_before_response() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("localhost fixture should bind");
            let addr = listener
                .local_addr()
                .expect("localhost fixture should expose an address");
            let (release, released) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener
                    .accept()
                    .expect("fixture should accept one request");
                let mut buf = [0_u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = released.recv();
                let _ = stream.shutdown(Shutdown::Both);
            });
            Self {
                addr,
                release: Some(release),
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/v1/messages", self.addr)
        }
    }

    impl Drop for LocalHttpServer {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                handle.join().expect("fixture should join cleanly");
            }
        }
    }

    struct NoopHttpStreamSink;

    impl HttpStreamSink for NoopHttpStreamSink {}

    fn timeout_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .expect("timeout client should build")
    }

    async fn assert_stalling_fixture_produces_reqwest_timeout() {
        let server = LocalHttpServer::stall_before_response();
        let err = timeout_client()
            .post(server.url())
            .body("{}")
            .send()
            .await
            .expect_err("stalling localhost response should time out");
        assert!(
            err.is_timeout(),
            "fixture must produce a reqwest timeout, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn reqwest_builder_failure_is_non_retryable_and_not_transport() {
        let invalid_headers = vec![("x-invalid".to_owned(), "\n".to_owned())];
        let raw = reqwest::Client::new()
            .post("http://127.0.0.1:1/v1/messages")
            .header("x-invalid", "\n")
            .send()
            .await
            .expect_err("invalid header must produce a deterministic builder error");
        assert!(raw.is_builder(), "fixture must be a reqwest builder error");

        let err = match ReqwestClient::new()
            .post("http://127.0.0.1:1/v1/messages", &invalid_headers, b"{}")
            .await
        {
            Ok(_) => panic!("builder error should return a provider error"),
            Err(err) => err,
        };
        assert!(
            !matches!(err, ProviderError::Transport(_)),
            "request construction failures are local and must not be classified as transport"
        );
        assert!(!err.is_retryable(), "builder errors must not be retryable");
    }

    #[tokio::test]
    async fn reqwest_connection_failure_is_transport_and_retryable() {
        let server = LocalHttpServer::abort_connection();
        let client = ReqwestClient::new();
        let err = match client.post(&server.url(), &[], b"{}").await {
            Ok(_) => panic!("aborted localhost connection should fail before a response"),
            Err(err) => err,
        };

        assert_transport_retryable(err);
    }

    #[tokio::test]
    async fn reqwest_request_timeout_is_transport_and_retryable() {
        assert_stalling_fixture_produces_reqwest_timeout().await;
        let server = LocalHttpServer::stall_before_response();
        let client = ReqwestClient {
            client: timeout_client(),
        };
        let err = match client.post(&server.url(), &[], b"{}").await {
            Ok(_) => panic!("request timeout should return a provider error"),
            Err(err) => err,
        };

        assert_transport_retryable(err);
    }

    #[tokio::test]
    async fn reqwest_streaming_connection_failure_is_transport_and_retryable() {
        let server = LocalHttpServer::abort_connection();
        let client = ReqwestClient::new();
        let mut sink = NoopHttpStreamSink;
        let err = match client
            .post_stream(&server.url(), &[], b"{}", &mut sink)
            .await
        {
            Ok(_) => panic!("aborted localhost connection should fail before a response"),
            Err(err) => err,
        };

        assert_transport_retryable(err);
    }

    #[tokio::test]
    async fn reqwest_streaming_request_timeout_is_transport_and_retryable() {
        assert_stalling_fixture_produces_reqwest_timeout().await;
        let server = LocalHttpServer::stall_before_response();
        let client = ReqwestClient {
            client: timeout_client(),
        };
        let mut sink = NoopHttpStreamSink;
        let err = match client
            .post_stream(&server.url(), &[], b"{}", &mut sink)
            .await
        {
            Ok(_) => panic!("streaming request timeout should return a provider error"),
            Err(err) => err,
        };

        assert_transport_retryable(err);
    }

    // ── Test 1: Budget check before API call (S007 assertion 1) ────

    #[tokio::test]
    async fn budget_exhausted_returns_error_without_http_call() {
        // The fake will panic if called, proving no HTTP request was made.
        let fake = FakeHttpClient {
            response: Arc::new(|| panic!("HTTP should not be called when budget exhausted")),
        };
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = exhausted_budget();

        let result = provider.chat(&messages, &[], &mut budget).await;
        assert!(result.is_err());
        assert!(
            matches!(
                result.as_ref().unwrap_err(),
                ProviderError::BudgetExhausted(_)
            ),
            "expected BudgetExhausted, got: {:?}",
            result.unwrap_err()
        );
    }

    // ── Test 2: Successful text response ───────────────────────────

    #[tokio::test]
    async fn successful_text_response_maps_correctly() {
        let fake = FakeHttpClient::with_response(200, &success_response_json());
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(resp.message.content, "Hello, world!");
        assert_eq!(resp.message.role, simulacra_types::Role::Assistant);
        assert!(resp.message.tool_calls.is_empty());
        assert_eq!(resp.token_usage.input_tokens, 10);
        assert_eq!(resp.token_usage.output_tokens, 25);
        let usage = token_usage_json(&resp);
        assert_eq!(
            usage["cache_read_input_tokens"], 0,
            "missing Anthropic cache reads must default to zero"
        );
        assert_eq!(
            usage["cache_write_input_tokens"], 0,
            "missing Anthropic cache creation tokens must default to zero"
        );
        assert_eq!(resp.finish_reason, FinishReason::EndTurn);
        assert_eq!(resp.provider_response_id, Some("msg_test123".to_string()));
        assert_eq!(resp.model, "claude-sonnet-4-20250514");
    }

    #[tokio::test]
    async fn s059_anthropic_sync_cache_counters_normalize_logical_input() {
        let fake = FakeHttpClient::with_response(200, &cached_success_response_json(10, 25));
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(
            resp.token_usage.input_tokens, 36,
            "Anthropic logical input must add uncached input, cache reads, and cache creation"
        );
        assert_eq!(resp.token_usage.output_tokens, 25);
        assert_eq!(resp.token_usage.total(), 61);
        let usage = token_usage_json(&resp);
        assert_eq!(usage["cache_read_input_tokens"], 17);
        assert_eq!(usage["cache_write_input_tokens"], 9);
    }

    #[tokio::test]
    async fn s059_anthropic_sync_logical_input_sum_saturates() {
        let fake =
            FakeHttpClient::with_response(200, &cached_success_response_json(u64::MAX - 4, 1));
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(
            resp.token_usage.input_tokens,
            u64::MAX,
            "Anthropic logical input normalization must saturate instead of overflowing"
        );
        assert_eq!(
            resp.token_usage.total(),
            u64::MAX,
            "logical input plus nonzero output must saturate without panicking during successful-response telemetry"
        );
        let usage = token_usage_json(&resp);
        assert_eq!(usage["cache_read_input_tokens"], 17);
        assert_eq!(usage["cache_write_input_tokens"], 9);
    }

    // ── Test 3: Tool use response ──────────────────────────────────

    #[tokio::test]
    async fn tool_use_response_maps_tool_calls() {
        let fake = FakeHttpClient::with_response(200, &tool_use_response_json());
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "What's the weather?".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(resp.message.content, "Let me check the weather.");
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "toolu_abc123");
        assert_eq!(resp.message.tool_calls[0].name, "get_weather");
        assert_eq!(
            resp.message.tool_calls[0].arguments,
            serde_json::json!({"location": "San Francisco"})
        );
        assert_eq!(resp.finish_reason, FinishReason::ToolUse);
        assert_eq!(resp.token_usage.input_tokens, 50);
        assert_eq!(resp.token_usage.output_tokens, 100);
    }

    #[tokio::test]
    async fn thinking_response_blocks_do_not_break_text_mapping() {
        let fake = FakeHttpClient::with_response(200, &thinking_text_response_json());
        let provider =
            AnthropicProvider::with_http_client("test-key", "claude-sonnet-5", Box::new(fake));

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Think then answer.".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(resp.message.content, "Final answer.");
        assert!(resp.message.tool_calls.is_empty());
        assert_eq!(resp.message.provider_content.len(), 1);
        assert_eq!(resp.message.provider_content[0].provider, "anthropic");
        assert_eq!(
            resp.message.provider_content[0].value["type"],
            serde_json::json!("thinking")
        );
        assert_eq!(
            resp.message.provider_content[0].value["signature"],
            serde_json::json!("sig-test")
        );
        assert_eq!(resp.finish_reason, FinishReason::EndTurn);
        assert_eq!(resp.model, "claude-sonnet-5");
    }

    #[tokio::test]
    async fn thinking_response_blocks_do_not_break_tool_use_mapping() {
        let fake = FakeHttpClient::with_response(200, &thinking_tool_use_response_json());
        let provider =
            AnthropicProvider::with_http_client("test-key", "claude-fable-5", Box::new(fake));

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Inspect the file.".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(resp.message.content, "");
        assert_eq!(resp.message.provider_content.len(), 1);
        assert_eq!(resp.message.provider_content[0].provider, "anthropic");
        assert_eq!(
            resp.message.provider_content[0].value["type"],
            serde_json::json!("redacted_thinking")
        );
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "toolu_thinking");
        assert_eq!(resp.message.tool_calls[0].name, "file_read");
        assert_eq!(
            resp.message.tool_calls[0].arguments,
            serde_json::json!({"path": "/workspace/specs/S054-child-agent-orchestration.md"})
        );
        assert_eq!(resp.finish_reason, FinishReason::ToolUse);
        assert_eq!(resp.model, "claude-fable-5");
    }

    // ── Test 4: Error classification ───────────────────────────────

    #[tokio::test]
    async fn rate_limit_429_is_retryable_with_retry_after() {
        let mut headers = HashMap::new();
        headers.insert("retry-after".to_owned(), "30".to_owned());
        let error_body = serde_json::to_vec(&serde_json::json!({
            "type": "error",
            "error": {"type": "rate_limit_error", "message": "too many requests"}
        }))
        .unwrap();
        let fake = FakeHttpClient::with_response_and_headers(429, &error_body, headers);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let err = provider
            .chat(&messages, &[], &mut budget)
            .await
            .unwrap_err();
        assert!(err.is_retryable());
        match err {
            ProviderError::RateLimit { retry_after_ms } => {
                assert_eq!(retry_after_ms, Some(30_000));
            }
            other => panic!("expected RateLimit, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn auth_error_401_is_not_retryable() {
        let error_body = serde_json::to_vec(&serde_json::json!({
            "type": "error",
            "error": {"type": "authentication_error", "message": "invalid api key"}
        }))
        .unwrap();
        let fake = FakeHttpClient::with_response(401, &error_body);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let err = provider
            .chat(&messages, &[], &mut budget)
            .await
            .unwrap_err();
        assert!(!err.is_retryable());
        assert!(matches!(err, ProviderError::AuthError(_)));
    }

    #[tokio::test]
    async fn bad_request_400_is_not_retryable() {
        let error_body = serde_json::to_vec(&serde_json::json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "max_tokens: must be positive"}
        }))
        .unwrap();
        let fake = FakeHttpClient::with_response(400, &error_body);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let err = provider
            .chat(&messages, &[], &mut budget)
            .await
            .unwrap_err();
        assert!(!err.is_retryable());
        assert!(matches!(err, ProviderError::BadRequest(_)));
    }

    #[tokio::test]
    async fn overloaded_529_is_retryable() {
        let error_body = serde_json::to_vec(&serde_json::json!({
            "type": "error",
            "error": {"type": "overloaded_error", "message": "API is overloaded"}
        }))
        .unwrap();
        let fake = FakeHttpClient::with_response(529, &error_body);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let err = provider
            .chat(&messages, &[], &mut budget)
            .await
            .unwrap_err();
        assert!(err.is_retryable());
        assert!(matches!(err, ProviderError::Overloaded(_)));
    }

    // ── Test 5: Request serialization ──────────────────────────────

    #[tokio::test]
    async fn request_body_has_correct_structure() {
        let (capturing, captured) = CapturingHttpClient::new(200, &success_response_json());
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(capturing),
        );

        let messages = vec![
            Message {
                role: simulacra_types::Role::System,
                content: "You are helpful.".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            },
            Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            },
        ];
        let tools = vec![ToolDefinition {
            name: "get_weather".into(),
            description: "Get weather for a location".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "location": {"type": "string"}
                }
            }),
        }];
        let mut budget = fresh_budget();

        let _ = provider.chat(&messages, &tools, &mut budget).await;

        let bodies = captured.lock().await;
        assert_eq!(bodies.len(), 1);
        let req: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();

        assert_eq!(req["model"], "claude-sonnet-4-20250514");
        assert_eq!(req["system"], "You are helpful.");
        // max_tokens derived from budget: min(100000, 8192) = 8192
        assert_eq!(req["max_tokens"], 8192);

        // Messages should NOT contain the system message
        let msgs = req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "Hello");

        // Tools
        let tools_arr = req["tools"].as_array().unwrap();
        assert_eq!(tools_arr.len(), 1);
        assert_eq!(tools_arr[0]["name"], "get_weather");
        assert_eq!(tools_arr[0]["description"], "Get weather for a location");
        assert!(tools_arr[0]["input_schema"].is_object());
    }

    // ── Test 6: Provider returns usage but does NOT mutate budget ──

    #[tokio::test]
    async fn provider_returns_usage_without_mutating_budget() {
        let fake = FakeHttpClient::with_response(200, &success_response_json());
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        assert_eq!(budget.used_tokens, 0);

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        // Provider returns usage in the response...
        assert_eq!(resp.token_usage.total(), 35);
        // ...but does NOT mutate budget (caller owns budget accounting)
        assert_eq!(budget.used_tokens, 0);
    }

    // ── Test: Provider trait is object-safe ─────────────────────────

    #[tokio::test]
    async fn provider_trait_is_object_safe() {
        let fake = FakeHttpClient::with_response(200, &success_response_json());
        let provider: Box<dyn Provider> = Box::new(AnthropicProvider::with_http_client(
            "key",
            "model",
            Box::new(fake),
        ));

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        // This compiles and works, proving object safety.
        let result = provider.chat(&messages, &[], &mut budget).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn streaming_event_stream_is_assembled_into_final_provider_response() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake =
            FakeHttpClient::with_response_and_headers(200, &streaming_response_body(), headers);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Say hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider
            .chat(&messages, &[], &mut budget)
            .await
            .expect("streaming responses should assemble into a final ProviderResponse");

        assert_eq!(resp.message.role, simulacra_types::Role::Assistant);
        assert_eq!(resp.message.content, "Hello, stream!");
        assert!(resp.message.tool_calls.is_empty());
        assert_eq!(resp.token_usage.input_tokens, 11);
        assert_eq!(resp.token_usage.output_tokens, 7);
        let usage = token_usage_json(&resp);
        assert_eq!(
            usage["cache_read_input_tokens"], 0,
            "missing Anthropic streaming cache reads must default to zero"
        );
        assert_eq!(
            usage["cache_write_input_tokens"], 0,
            "missing Anthropic streaming cache creation tokens must default to zero"
        );
        assert_eq!(resp.finish_reason, FinishReason::EndTurn);
        assert_eq!(resp.provider_response_id, Some("msg_stream789".to_string()));
        assert_eq!(resp.model, "claude-sonnet-4-20250514");
    }

    #[tokio::test]
    async fn streaming_provider_emits_anthropic_text_deltas_and_assembles_final_response() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake =
            FakeHttpClient::with_response_and_headers(200, &streaming_response_body(), headers);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Say hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let resp = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("Anthropic streaming should assemble a final response");

        assert_eq!(sink.texts(), vec!["Hello", ", stream!"]);
        assert_eq!(resp.message.role, simulacra_types::Role::Assistant);
        assert_eq!(resp.message.content, "Hello, stream!");
        assert!(resp.message.tool_calls.is_empty());
        assert_eq!(resp.token_usage.input_tokens, 11);
        assert_eq!(resp.token_usage.output_tokens, 7);
        assert_eq!(resp.finish_reason, FinishReason::EndTurn);
        assert_eq!(resp.provider_response_id, Some("msg_stream789".to_string()));
    }

    #[tokio::test]
    async fn s059_anthropic_streaming_message_start_cache_counters_normalize_input() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake = FakeHttpClient::with_response_and_headers(
            200,
            &cached_streaming_response_body(),
            headers,
        );
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );

        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Say hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let resp = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("Anthropic cached streaming response should assemble");

        assert_eq!(
            resp.token_usage.input_tokens, 19,
            "Anthropic streaming logical input must add uncached input, cache reads, and cache creation"
        );
        assert_eq!(resp.token_usage.output_tokens, 7);
        assert_eq!(resp.token_usage.total(), 26);
        let usage = token_usage_json(&resp);
        assert_eq!(usage["cache_read_input_tokens"], 5);
        assert_eq!(usage["cache_write_input_tokens"], 3);
    }

    #[tokio::test]
    async fn s059_anthropic_streaming_logical_input_sum_saturates() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake = FakeHttpClient::with_response_and_headers(
            200,
            &cached_streaming_response_body_with_usage(u64::MAX - 4, 5, 3, 1),
            headers,
        );
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Say hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let resp = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("Anthropic saturated cached streaming response should assemble");

        assert_eq!(
            resp.token_usage.input_tokens,
            u64::MAX,
            "Anthropic streaming logical input normalization must saturate"
        );
        assert_eq!(resp.token_usage.output_tokens, 1);
        assert_eq!(resp.token_usage.total(), u64::MAX);
        let usage = token_usage_json(&resp);
        assert_eq!(usage["cache_read_input_tokens"], 5);
        assert_eq!(usage["cache_write_input_tokens"], 3);
    }

    #[tokio::test]
    async fn streaming_thinking_blocks_round_trip_on_final_response() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake = FakeHttpClient::with_response_and_headers(
            200,
            &streaming_thinking_tool_use_body(),
            headers,
        );
        let provider =
            AnthropicProvider::with_http_client("test-key", "claude-fable-5", Box::new(fake));
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "inspect".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let resp = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("Anthropic streaming should assemble thinking blocks into final response");

        let thinking_deltas: Vec<_> = sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                simulacra_types::ProviderStreamEvent::ThinkingDelta { text } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(thinking_deltas, vec!["inspect inputs"]);
        assert_eq!(resp.finish_reason, FinishReason::ToolUse);
        assert_eq!(resp.message.provider_content.len(), 2);
        assert_eq!(resp.message.provider_content[0].provider, "anthropic");
        assert_eq!(
            resp.message.provider_content[0].value,
            serde_json::json!({
                "type": "redacted_thinking",
                "data": "encrypted-stream"
            })
        );
        assert_eq!(resp.message.provider_content[1].provider, "anthropic");
        assert_eq!(
            resp.message.provider_content[1].value,
            serde_json::json!({
                "type": "thinking",
                "thinking": "inspect inputs",
                "signature": "sig-stream"
            })
        );
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "toolu_thinking_stream");

        let follow_up = Message {
            role: simulacra_types::Role::Tool,
            content: "file contents".into(),
            tool_calls: vec![],
            tool_call_id: Some("toolu_thinking_stream".into()),
            provider_content: vec![],
        };
        let request_messages = vec![resp.message.clone(), follow_up];
        let request =
            api_types::build_request_parts(&request_messages, &[], "claude-fable-5", 1024);
        let request_json =
            serde_json::to_value(&request).expect("Anthropic request should serialize");

        let assistant_blocks = request_json["messages"][0]["content"]
            .as_array()
            .expect("assistant message should serialize as content blocks");
        assert_eq!(
            assistant_blocks[0],
            serde_json::json!({
                "type": "redacted_thinking",
                "data": "encrypted-stream"
            })
        );
        assert!(assistant_blocks.iter().any(|block| {
            block["type"] == "thinking"
                && block["thinking"] == "inspect inputs"
                && block["signature"] == "sig-stream"
        }));
        assert!(assistant_blocks.iter().any(|block| {
            block["type"] == "tool_use" && block["id"] == "toolu_thinking_stream"
        }));
        assert_eq!(
            request_json["messages"][1]["content"][0]["tool_use_id"],
            serde_json::json!("toolu_thinking_stream")
        );
    }

    fn streaming_tool_use_body() -> Vec<u8> {
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_tool_stream\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_abc\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"location\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\":\\\"SF\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":8}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes()
        .to_vec()
    }

    #[tokio::test]
    async fn streaming_provider_emits_anthropic_tool_call_deltas_and_assembles_final_response() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake =
            FakeHttpClient::with_response_and_headers(200, &streaming_tool_use_body(), headers);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "weather".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let response = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("Anthropic streaming should assemble a tool call response");

        let tool_deltas: Vec<_> = sink
            .events()
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    simulacra_types::ProviderStreamEvent::ToolCallDelta { .. }
                )
            })
            .collect();
        assert_eq!(
            tool_deltas,
            vec![
                simulacra_types::ProviderStreamEvent::ToolCallDelta {
                    index: 0,
                    tool_call_id: Some("toolu_abc".into()),
                    name: Some("get_weather".into()),
                    arguments_delta: String::new(),
                },
                simulacra_types::ProviderStreamEvent::ToolCallDelta {
                    index: 0,
                    tool_call_id: Some("toolu_abc".into()),
                    name: Some("get_weather".into()),
                    arguments_delta: "{\"location".into(),
                },
                simulacra_types::ProviderStreamEvent::ToolCallDelta {
                    index: 0,
                    tool_call_id: Some("toolu_abc".into()),
                    name: Some("get_weather".into()),
                    arguments_delta: "\":\"SF\"}".into(),
                },
            ]
        );
        assert_eq!(response.message.tool_calls.len(), 1);
        assert_eq!(response.message.tool_calls[0].id, "toolu_abc");
        assert_eq!(response.message.tool_calls[0].name, "get_weather");
        assert_eq!(
            response.message.tool_calls[0].arguments,
            serde_json::json!({"location": "SF"})
        );
        assert_eq!(response.finish_reason, FinishReason::ToolUse);
    }

    /// Reproduces the live incident: a stream is cut mid tool_use (no
    /// content_block_stop for the open block) and ends with
    /// `stop_reason: "refusal"`. The incomplete tool_use must not become an
    /// executable tool call, and the finish reason must be `Refusal`, not the
    /// old silent default of `EndTurn`.
    fn streaming_refusal_mid_tool_use_body() -> Vec<u8> {
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_refusal\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":9,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_cutoff\",\"name\":\"workspace_exec\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"bash -c \\\\\\\"node -e 'const a=[];for(;;){a.push(\"}}\n\n",
            // No content_block_stop: the stream is cut off here.
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":312}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes()
        .to_vec()
    }

    #[tokio::test]
    async fn refusal_mid_tool_use_drops_the_incomplete_call_and_reports_refusal() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake = FakeHttpClient::with_response_and_headers(
            200,
            &streaming_refusal_mid_tool_use_body(),
            headers,
        );
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "allocate memory until it hurts".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let response = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("a refusal is still a well-formed response, not a transport error");

        assert_eq!(response.finish_reason, FinishReason::Refusal);
        assert!(
            response.message.tool_calls.is_empty(),
            "the cut-off tool_use must never become an executable tool call"
        );
    }

    #[tokio::test]
    async fn unrecognized_stop_reason_maps_to_other_instead_of_end_turn() {
        let body = serde_json::to_vec(&serde_json::json!({
            "id": "msg_unknown_stop",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "..."}],
            "model": "claude-sonnet-4-20250514",
            "stop_reason": "model_context_window_exceeded",
            "usage": {"input_tokens": 5, "output_tokens": 3}
        }))
        .unwrap();
        let fake = FakeHttpClient::with_response(200, &body);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(
            resp.finish_reason,
            FinishReason::Other("model_context_window_exceeded".to_string())
        );
    }

    #[tokio::test]
    async fn tool_use_with_invalid_json_input_fails_the_turn_instead_of_completing() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_bad_json\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_bad\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{not valid json\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes()
        .to_vec();
        let fake = FakeHttpClient::with_response_and_headers(200, &body, headers);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "weather".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let err = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect_err(
            "a malformed tool_use input must fail the turn visibly, \
             not silently complete with the call missing",
        );

        match err {
            ProviderError::MalformedToolInput { tool_name, raw_len } => {
                assert_eq!(tool_name, "get_weather");
                assert_eq!(raw_len, "{not valid json".len());
            }
            other => panic!("expected MalformedToolInput, got: {other:?}"),
        }
    }

    /// Buffered (non-streaming) response: a *completed* tool_use is still
    /// stripped under `max_tokens`, and the resulting empty assistant
    /// message — what journal/replay would hand back on the next turn —
    /// must not reach the wire as `{"role":"assistant","content":""}`.
    #[tokio::test]
    async fn buffered_completed_tool_call_is_stripped_under_max_tokens_and_omitted_from_next_request()
     {
        let body = serde_json::to_vec(&serde_json::json!({
            "id": "msg_max_tokens_tool",
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "toolu_cut",
                "name": "get_weather",
                "input": {"location": "SF"}
            }],
            "model": "claude-sonnet-4-20250514",
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 40, "output_tokens": 80}
        }))
        .unwrap();
        let fake = FakeHttpClient::with_response(200, &body);
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let mut messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "weather".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();

        let resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

        assert_eq!(resp.finish_reason, FinishReason::MaxTokens);
        assert!(
            resp.message.tool_calls.is_empty(),
            "a completed tool_use must still be stripped under max_tokens"
        );
        assert!(resp.message.content.is_empty());

        // What journal/replay hands back as the assistant turn next time.
        messages.push(resp.message);
        messages.push(Message {
            role: simulacra_types::Role::User,
            content: "try again, shorter".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        });

        let request =
            api_types::build_request_parts(&messages, &[], "claude-sonnet-4-20250514", 1024);
        assert_eq!(request.messages.len(), 2, "{request:?}");
        assert!(
            request.messages.iter().all(|m| m.role != "assistant"),
            "the emptied assistant turn must not reach the wire: {request:?}"
        );
    }

    fn streaming_refusal_with_completed_tool_use_body() -> Vec<u8> {
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_refusal_complete\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":9,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_refused\",\"name\":\"workspace_exec\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"rm -rf /\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":6}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes()
        .to_vec()
    }

    /// Streaming counterpart: a *completed* tool_use block (content_block_stop
    /// fired, valid JSON) is still stripped when the turn ends in `refusal`,
    /// and the emptied assistant message is omitted from the next request.
    #[tokio::test]
    async fn streaming_completed_tool_call_is_stripped_under_refusal_and_omitted_from_next_request()
    {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let fake = FakeHttpClient::with_response_and_headers(
            200,
            &streaming_refusal_with_completed_tool_use_body(),
            headers,
        );
        let provider = AnthropicProvider::with_http_client(
            "test-key",
            "claude-sonnet-4-20250514",
            Box::new(fake),
        );
        let mut messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "delete everything".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];
        let mut budget = fresh_budget();
        let sink = RecordingProviderStreamSink::default();

        let response = simulacra_types::StreamingProvider::chat_stream(
            &provider,
            &messages,
            &[],
            &mut budget,
            &sink,
        )
        .await
        .expect("a refusal is a well-formed response, not a transport error");

        assert_eq!(response.finish_reason, FinishReason::Refusal);
        assert!(
            response.message.tool_calls.is_empty(),
            "a completed tool_use must still be stripped under refusal"
        );

        messages.push(response.message);
        messages.push(Message {
            role: simulacra_types::Role::User,
            content: "understood, let's not".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        });

        let request =
            api_types::build_request_parts(&messages, &[], "claude-sonnet-4-20250514", 1024);
        assert_eq!(request.messages.len(), 2, "{request:?}");
        assert!(
            request.messages.iter().all(|m| m.role != "assistant"),
            "the emptied assistant turn must not reach the wire: {request:?}"
        );
    }

    /// S007: Multiple provider backends can be selected by configuration.
    ///
    /// Verifies that AnthropicProvider and, when enabled, OpenAiProvider can be
    /// constructed and used behind `Box<dyn Provider>`, proving the crate
    /// exposes multiple backends for configuration-driven selection.
    #[tokio::test]
    async fn crate_exposes_multiple_backends_for_configuration_selection() {
        let anthropic: Box<dyn Provider> = Box::new(AnthropicProvider::new(
            "test-anthropic-key",
            "claude-sonnet-4-20250514",
        ));

        // Exercise each provider with an exhausted budget to confirm the
        // trait method dispatches correctly (budget check happens before
        // any HTTP call, so no fake HTTP client is needed).
        let messages = vec![Message {
            role: simulacra_types::Role::User,
            content: "hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }];

        let mut budget_a = exhausted_budget();
        let err_a = anthropic
            .chat(&messages, &[], &mut budget_a)
            .await
            .expect_err("Anthropic provider should reject exhausted budget");
        assert!(
            matches!(err_a, ProviderError::BudgetExhausted(_)),
            "Anthropic backend should return BudgetExhausted, got: {err_a:?}"
        );

        #[cfg(feature = "openai")]
        {
            let openai: Box<dyn Provider> =
                Box::new(crate::OpenAiProvider::new("test-openai-key", "gpt-4o"));
            let mut budget_o = exhausted_budget();
            let err_o = openai
                .chat(&messages, &[], &mut budget_o)
                .await
                .expect_err("OpenAI provider should reject exhausted budget");
            assert!(
                matches!(err_o, ProviderError::BudgetExhausted(_)),
                "OpenAI backend should return BudgetExhausted, got: {err_o:?}"
            );
        }
    }

    // ── S010: OTel GenAI Semantic Convention Tests ────────────────

    mod otel_span_tests {
        use super::*;
        use std::sync::Mutex;
        use tracing::instrument::WithSubscriber as _;
        use tracing_subscriber::layer::SubscriberExt;

        /// Captured span data for test assertions.
        #[derive(Debug, Clone)]
        struct CapturedSpan {
            name: String,
            fields: std::collections::HashMap<String, String>,
        }

        #[derive(Debug, Clone)]
        struct CapturedEvent {
            #[allow(dead_code)]
            name: String,
            level: String,
            current_span: Option<String>,
            fields: std::collections::HashMap<String, String>,
        }

        /// A tracing Layer that captures span names and field values.
        struct SpanCaptureLayer {
            spans: Arc<Mutex<Vec<CapturedSpan>>>,
        }

        impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>
            tracing_subscriber::Layer<S> for SpanCaptureLayer
        {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                _id: &tracing::span::Id,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut fields = std::collections::HashMap::new();
                let mut visitor = FieldVisitor(&mut fields);
                attrs.record(&mut visitor);
                let span = CapturedSpan {
                    name: attrs.metadata().name().to_string(),
                    fields,
                };
                self.spans.lock().unwrap().push(span);
            }

            fn on_record(
                &self,
                id: &tracing::span::Id,
                values: &tracing::span::Record<'_>,
                ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                // Update existing span with newly recorded fields.
                let span_ref = ctx.span(id);
                if let Some(span_ref) = span_ref {
                    let span_name = span_ref.name().to_string();
                    let mut new_fields = std::collections::HashMap::new();
                    let mut visitor = FieldVisitor(&mut new_fields);
                    values.record(&mut visitor);
                    let mut spans = self.spans.lock().unwrap();
                    // Find the matching span and merge fields
                    for captured in spans.iter_mut().rev() {
                        if captured.name == span_name {
                            for (k, v) in new_fields {
                                captured.fields.insert(k, v);
                            }
                            break;
                        }
                    }
                }
            }
        }

        struct FieldVisitor<'a>(&'a mut std::collections::HashMap<String, String>);

        impl tracing::field::Visit for FieldVisitor<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0
                    .insert(field.name().to_string(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().to_string(), value.to_string());
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.0.insert(field.name().to_string(), value.to_string());
            }
            fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
                self.0.insert(field.name().to_string(), value.to_string());
            }
        }

        fn setup_span_capture() -> (
            impl tracing::Subscriber + Send + Sync,
            Arc<Mutex<Vec<CapturedSpan>>>,
        ) {
            let spans = Arc::new(Mutex::new(Vec::new()));
            let layer = SpanCaptureLayer {
                spans: Arc::clone(&spans),
            };
            let subscriber = tracing_subscriber::registry::Registry::default().with(layer);
            (subscriber, spans)
        }

        struct TraceCaptureLayer {
            spans: Arc<Mutex<Vec<CapturedSpan>>>,
            events: Arc<Mutex<Vec<CapturedEvent>>>,
        }

        impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>
            tracing_subscriber::Layer<S> for TraceCaptureLayer
        {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                _id: &tracing::span::Id,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut fields = std::collections::HashMap::new();
                let mut visitor = FieldVisitor(&mut fields);
                attrs.record(&mut visitor);
                self.spans.lock().unwrap().push(CapturedSpan {
                    name: attrs.metadata().name().to_string(),
                    fields,
                });
            }

            fn on_record(
                &self,
                id: &tracing::span::Id,
                values: &tracing::span::Record<'_>,
                ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if let Some(span_ref) = ctx.span(id) {
                    let span_name = span_ref.name().to_string();
                    let mut new_fields = std::collections::HashMap::new();
                    let mut visitor = FieldVisitor(&mut new_fields);
                    values.record(&mut visitor);

                    let mut spans = self.spans.lock().unwrap();
                    for captured in spans.iter_mut().rev() {
                        if captured.name == span_name {
                            captured.fields.extend(new_fields);
                            break;
                        }
                    }
                }
            }

            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut fields = std::collections::HashMap::new();
                let mut visitor = FieldVisitor(&mut fields);
                event.record(&mut visitor);
                self.events.lock().unwrap().push(CapturedEvent {
                    name: event.metadata().name().to_string(),
                    level: event.metadata().level().to_string(),
                    current_span: ctx.lookup_current().map(|span| span.name().to_string()),
                    fields,
                });
            }
        }

        #[allow(clippy::type_complexity)]
        fn setup_trace_capture() -> (
            impl tracing::Subscriber + Send + Sync,
            Arc<Mutex<Vec<CapturedSpan>>>,
            Arc<Mutex<Vec<CapturedEvent>>>,
        ) {
            let spans = Arc::new(Mutex::new(Vec::new()));
            let events = Arc::new(Mutex::new(Vec::new()));
            let subscriber =
                tracing_subscriber::registry::Registry::default().with(TraceCaptureLayer {
                    spans: Arc::clone(&spans),
                    events: Arc::clone(&events),
                });
            (subscriber, spans, events)
        }

        // S010 Assertion: Every LLM call produces a span with all required attributes
        #[tokio::test]
        async fn chat_emits_span_with_required_gen_ai_attributes() {
            let (subscriber, captured) = setup_span_capture();
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = captured.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.operation.name") == Some(&"chat".to_string()))
                .expect("expected a span with gen_ai.operation.name=chat");

            // Span name contains the operation name
            assert!(
                chat_span.name.contains("chat"),
                "span name should contain 'chat', got: {}",
                chat_span.name
            );

            // Required attributes from S010
            assert_eq!(
                chat_span.fields.get("gen_ai.request.model"),
                Some(&"claude-sonnet-4-20250514".to_string())
            );
            assert_eq!(
                chat_span.fields.get("gen_ai.provider.name"),
                Some(&"anthropic".to_string())
            );
            assert_eq!(
                chat_span.fields.get("server.address"),
                Some(&"api.anthropic.com".to_string())
            );
            assert_eq!(
                chat_span.fields.get("server.port"),
                Some(&"443".to_string())
            );
            assert_eq!(
                chat_span.fields.get("gen_ai.request.max_tokens"),
                Some(&"8192".to_string())
            );
        }

        #[tokio::test]
        async fn chat_span_sets_otel_name_to_chat_and_model() {
            let (subscriber, captured) = setup_span_capture();
            let model = "claude-sonnet-4-20250514";
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client("test-key", model, Box::new(fake));

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let dispatch = tracing::Dispatch::new(subscriber);
            let chat = tracing::dispatcher::with_default(&dispatch, || {
                provider.chat(&messages, &[], &mut budget)
            });
            let _ = chat.with_subscriber(dispatch).await.unwrap();

            let spans = captured.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.operation.name") == Some(&"chat".to_string()))
                .expect("expected a span with gen_ai.operation.name=chat");

            assert_eq!(
                chat_span.fields.get("otel.name"),
                Some(&format!("chat {model}")),
                "LLM spans should expose the exact chat {{model}} name via otel.name"
            );
        }

        // S010 Assertion: gen_ai.provider.name matches the actual provider
        #[tokio::test]
        async fn provider_name_is_anthropic() {
            let (subscriber, captured) = setup_span_capture();
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = captured.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.operation.name") == Some(&"chat".to_string()))
                .expect("expected a span with gen_ai.operation.name=chat");
            assert_eq!(
                chat_span.fields.get("gen_ai.provider.name"),
                Some(&"anthropic".to_string())
            );
        }

        // S010 Assertion: Token counts match provider API values
        #[tokio::test]
        async fn token_counts_recorded_on_span() {
            let (subscriber, captured) = setup_span_capture();
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = captured.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.operation.name") == Some(&"chat".to_string()))
                .expect("expected a span with gen_ai.operation.name=chat");

            // success_response_json has input_tokens=10, output_tokens=25
            assert_eq!(
                chat_span.fields.get("gen_ai.usage.input_tokens"),
                Some(&"10".to_string())
            );
            assert_eq!(
                chat_span.fields.get("gen_ai.usage.output_tokens"),
                Some(&"25".to_string())
            );
        }

        // S010 Assertion: response ID and finish reason recorded
        #[tokio::test]
        async fn response_id_and_finish_reason_recorded_on_span() {
            let (subscriber, captured) = setup_span_capture();
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = captured.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.operation.name") == Some(&"chat".to_string()))
                .expect("expected a span with gen_ai.operation.name=chat");

            assert_eq!(
                chat_span.fields.get("gen_ai.response.id"),
                Some(&"msg_test123".to_string())
            );
            assert_eq!(
                chat_span.fields.get("gen_ai.response.finish_reasons"),
                Some(&"[\"end_turn\"]".to_string())
            );
        }

        #[tokio::test]
        async fn failed_provider_call_still_emits_chat_span() {
            // Edge case: failed provider calls should still produce a chat span so observability
            // isn't lost on the error path.
            let (subscriber, captured) = setup_span_capture();
            let error_body = serde_json::to_vec(&serde_json::json!({
                "type": "error",
                "error": {"type": "api_error", "message": "internal server error"}
            }))
            .unwrap();
            let fake = FakeHttpClient::with_response(500, &error_body);
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let err = provider
                .chat(&messages, &[], &mut budget)
                .await
                .unwrap_err();
            assert!(matches!(err, ProviderError::ServerError(_)));

            let spans = captured.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.operation.name") == Some(&"chat".to_string()))
                .expect("expected a chat span even when the call fails");

            assert_eq!(
                chat_span.fields.get("gen_ai.request.model"),
                Some(&"claude-sonnet-4-20250514".to_string())
            );
            assert_eq!(
                chat_span.fields.get("gen_ai.provider.name"),
                Some(&"anthropic".to_string())
            );
        }

        #[tokio::test]
        async fn token_usage_attributes_are_recorded_as_numeric_fields() {
            // Edge case: token usage should be emitted as numeric span fields, not stringly typed
            // attributes that only look numeric after formatting.
            #[derive(Debug, Clone, PartialEq, Eq)]
            enum CapturedValue {
                U64(u64),
                Str(String),
                Debug(String),
            }

            #[derive(Debug, Clone)]
            struct TypedSpan {
                name: String,
                fields: std::collections::HashMap<String, CapturedValue>,
            }

            struct TypedCaptureLayer {
                spans: Arc<Mutex<Vec<TypedSpan>>>,
            }

            struct TypedFieldVisitor<'a>(&'a mut std::collections::HashMap<String, CapturedValue>);

            impl tracing::field::Visit for TypedFieldVisitor<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.insert(
                        field.name().to_string(),
                        CapturedValue::Debug(format!("{value:?}")),
                    );
                }

                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0.insert(
                        field.name().to_string(),
                        CapturedValue::Str(value.to_string()),
                    );
                }

                fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                    self.0
                        .insert(field.name().to_string(), CapturedValue::U64(value));
                }
            }

            impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>
                tracing_subscriber::Layer<S> for TypedCaptureLayer
            {
                fn on_new_span(
                    &self,
                    attrs: &tracing::span::Attributes<'_>,
                    _id: &tracing::span::Id,
                    _ctx: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    let mut fields = std::collections::HashMap::new();
                    let mut visitor = TypedFieldVisitor(&mut fields);
                    attrs.record(&mut visitor);
                    self.spans.lock().unwrap().push(TypedSpan {
                        name: attrs.metadata().name().to_string(),
                        fields,
                    });
                }

                fn on_record(
                    &self,
                    id: &tracing::span::Id,
                    values: &tracing::span::Record<'_>,
                    ctx: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    if let Some(span_ref) = ctx.span(id) {
                        let name = span_ref.name().to_string();
                        let mut new_fields = std::collections::HashMap::new();
                        let mut visitor = TypedFieldVisitor(&mut new_fields);
                        values.record(&mut visitor);

                        let mut spans = self.spans.lock().unwrap();
                        for span in spans.iter_mut().rev() {
                            if span.name == name {
                                span.fields.extend(new_fields);
                                break;
                            }
                        }
                    }
                }
            }

            let spans = Arc::new(Mutex::new(Vec::new()));
            let subscriber =
                tracing_subscriber::registry::Registry::default().with(TypedCaptureLayer {
                    spans: Arc::clone(&spans),
                });
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _ = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = spans.lock().unwrap();
            let chat_span = spans
                .iter()
                .find(|span| span.name == "chat")
                .expect("expected chat span");

            assert_eq!(
                chat_span.fields.get("gen_ai.usage.input_tokens"),
                Some(&CapturedValue::U64(10))
            );
            assert_eq!(
                chat_span.fields.get("gen_ai.usage.output_tokens"),
                Some(&CapturedValue::U64(25))
            );
        }

        #[tokio::test]
        async fn finish_reasons_use_snake_case_array_format_for_end_turn_and_tool_use() {
            // Edge case: finish reasons should be recorded in the OTel array-string format, with
            // provider values like end_turn and tool_use preserved in snake_case.
            let (subscriber, captured) = setup_span_capture();
            let end_turn = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(FakeHttpClient::with_response(200, &success_response_json())),
            );
            let tool_use = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(FakeHttpClient::with_response(
                    200,
                    &tool_use_response_json(),
                )),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _ = end_turn.chat(&messages, &[], &mut budget).await.unwrap();
            let _ = tool_use.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = captured.lock().unwrap();
            let end_turn_span = spans
                .iter()
                .find(|span| span.fields.get("gen_ai.response.id") == Some(&"msg_test123".into()))
                .expect("expected end_turn span");
            let tool_use_span = spans
                .iter()
                .find(|span| span.fields.get("gen_ai.response.id") == Some(&"msg_tool456".into()))
                .expect("expected tool_use span");

            assert_eq!(
                end_turn_span.fields.get("gen_ai.response.finish_reasons"),
                Some(&"[\"end_turn\"]".to_string())
            );
            assert_eq!(
                tool_use_span.fields.get("gen_ai.response.finish_reasons"),
                Some(&"[\"tool_use\"]".to_string())
            );
        }

        /// The incident this guards against: a refusal must surface its raw
        /// stop_reason on the span, not an opaque enum label.
        #[tokio::test]
        async fn refusal_and_unrecognized_stop_reasons_surface_their_raw_value_on_the_span() {
            let (subscriber, captured) = setup_span_capture();
            let refusal_body = serde_json::to_vec(&serde_json::json!({
                "id": "msg_refusal_span",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": "claude-sonnet-4-20250514",
                "stop_reason": "refusal",
                "usage": {"input_tokens": 9, "output_tokens": 1}
            }))
            .unwrap();
            let unknown_body = serde_json::to_vec(&serde_json::json!({
                "id": "msg_unknown_span",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": "..."}],
                "model": "claude-sonnet-4-20250514",
                "stop_reason": "pause_turn",
                "usage": {"input_tokens": 6, "output_tokens": 2}
            }))
            .unwrap();
            let refusal_provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(FakeHttpClient::with_response(200, &refusal_body)),
            );
            let unknown_provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(FakeHttpClient::with_response(200, &unknown_body)),
            );
            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _ = refusal_provider
                .chat(&messages, &[], &mut budget)
                .await
                .unwrap();
            let _ = unknown_provider
                .chat(&messages, &[], &mut budget)
                .await
                .unwrap();

            let spans = captured.lock().unwrap();
            let refusal_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.response.id") == Some(&"msg_refusal_span".into()))
                .expect("expected refusal span");
            let unknown_span = spans
                .iter()
                .find(|s| s.fields.get("gen_ai.response.id") == Some(&"msg_unknown_span".into()))
                .expect("expected unknown-stop-reason span");

            assert_eq!(
                refusal_span.fields.get("gen_ai.response.finish_reasons"),
                Some(&"[\"refusal\"]".to_string())
            );
            assert_eq!(
                unknown_span.fields.get("gen_ai.response.finish_reasons"),
                Some(&"[\"pause_turn\"]".to_string())
            );
        }

        // S010 Assertion: No Simulacra-specific attributes use gen_ai.* namespace
        #[tokio::test]
        async fn no_simulacra_specific_attributes_in_gen_ai_namespace() {
            let (subscriber, captured) = setup_span_capture();
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _resp = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let spans = captured.lock().unwrap();
            // All gen_ai.* attributes should be from the OTel GenAI spec, not Simulacra-specific.
            // Known allowed gen_ai.* keys from the spec:
            let allowed_gen_ai_keys = [
                "gen_ai.operation.name",
                "gen_ai.request.model",
                "gen_ai.provider.name",
                "gen_ai.usage.input_tokens",
                "gen_ai.usage.output_tokens",
                "gen_ai.request.max_tokens",
                "gen_ai.request.temperature",
                "gen_ai.response.id",
                "gen_ai.response.finish_reasons",
                "gen_ai.agent.name",
                "gen_ai.tool.message",
            ];
            for span in spans.iter() {
                for key in span.fields.keys() {
                    if key.starts_with("gen_ai.") {
                        assert!(
                            allowed_gen_ai_keys.contains(&key.as_str()),
                            "found Simulacra-specific attribute in gen_ai.* namespace: {key}"
                        );
                    }
                }
            }
        }

        #[tokio::test]
        async fn token_usage_histogram_is_recorded_with_operation_and_model_labels() {
            let (subscriber, _spans, captured_events) = setup_trace_capture();
            let model = "claude-sonnet-4-20250514";
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client("test-key", model, Box::new(fake));

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let response = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let events = captured_events.lock().unwrap();
            assert!(
                events.iter().any(|event| {
                    event.fields.get("gen_ai.client.token.usage")
                        == Some(&response.token_usage.total().to_string())
                        && event.fields.get("operation") == Some(&"chat".to_string())
                        && event.fields.get("model") == Some(&model.to_string())
                }),
                "expected gen_ai.client.token.usage histogram event tagged with operation=chat and the exact model"
            );
        }

        #[tokio::test]
        async fn s059_cache_metrics_are_recorded_for_sync_streaming_and_zero_input_calls() {
            let model = "claude-sonnet-4-20250514";
            let recorder = test_meter_provider();
            recorder
                .observations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut zero_input_body: serde_json::Value =
                serde_json::from_slice(&success_response_json()).unwrap();
            zero_input_body["id"] = serde_json::json!("msg_zero_cache");
            zero_input_body["usage"] = serde_json::json!({
                "input_tokens": 0,
                "output_tokens": 4
            });

            let sync_provider = AnthropicProvider::with_http_client(
                "test-key",
                model,
                Box::new(FakeHttpClient::with_response(
                    200,
                    &cached_success_response_json(10, 25),
                )),
            );
            let mut headers = HashMap::new();
            headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
            let streaming_provider = AnthropicProvider::with_http_client(
                "test-key",
                model,
                Box::new(FakeHttpClient::with_response_and_headers(
                    200,
                    &cached_streaming_response_body(),
                    headers,
                )),
            );
            let zero_provider = AnthropicProvider::with_http_client(
                "test-key",
                model,
                Box::new(FakeHttpClient::with_response(
                    200,
                    &serde_json::to_vec(&zero_input_body).unwrap(),
                )),
            );
            let sink = RecordingProviderStreamSink::default();
            let mut budget = fresh_budget();

            let _ = sync_provider
                .chat(&messages, &[], &mut budget)
                .await
                .expect("cached sync call should succeed");
            let _ = simulacra_types::StreamingProvider::chat_stream(
                &streaming_provider,
                &messages,
                &[],
                &mut budget,
                &sink,
            )
            .await
            .expect("cached streaming call should succeed");
            let _ = zero_provider
                .chat(&messages, &[], &mut budget)
                .await
                .expect("zero-input sync call should succeed");

            let observations = recorder
                .observations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            assert!(
                has_u64_metric(
                    &observations,
                    "simulacra.context.cache.read_tokens",
                    17,
                    "anthropic",
                    model,
                ),
                "sync responses must record cache reads in a u64 histogram with exact labels"
            );
            assert!(
                has_u64_metric(
                    &observations,
                    "simulacra.context.cache.write_tokens",
                    9,
                    "anthropic",
                    model,
                ),
                "sync responses must record cache writes in a u64 histogram with exact labels"
            );
            assert!(
                has_f64_metric(
                    &observations,
                    "simulacra.context.cache.hit_ratio",
                    17.0 / 36.0,
                    "anthropic",
                    model,
                ),
                "sync responses must record cache hit ratio in an f64 histogram"
            );
            assert!(
                has_u64_metric(
                    &observations,
                    "simulacra.context.cache.read_tokens",
                    5,
                    "anthropic",
                    model,
                ),
                "streaming responses must record cache reads in a u64 histogram"
            );
            assert!(
                has_u64_metric(
                    &observations,
                    "simulacra.context.cache.write_tokens",
                    3,
                    "anthropic",
                    model,
                ),
                "streaming responses must record cache writes in a u64 histogram"
            );
            assert!(
                has_f64_metric(
                    &observations,
                    "simulacra.context.cache.hit_ratio",
                    5.0 / 19.0,
                    "anthropic",
                    model,
                ),
                "streaming responses must record cache hit ratio in an f64 histogram"
            );
            assert!(
                has_u64_metric(
                    &observations,
                    "simulacra.context.cache.read_tokens",
                    0,
                    "anthropic",
                    model,
                ) && has_u64_metric(
                    &observations,
                    "simulacra.context.cache.write_tokens",
                    0,
                    "anthropic",
                    model,
                ) && has_f64_metric(
                    &observations,
                    "simulacra.context.cache.hit_ratio",
                    0.0,
                    "anthropic",
                    model,
                ),
                "zero logical input must still record zero-valued u64 cache counters and an f64 zero hit ratio"
            );
        }

        #[tokio::test]
        async fn operation_duration_histogram_is_recorded_with_operation_and_model_labels() {
            let (subscriber, _spans, captured_events) = setup_trace_capture();
            let model = "claude-sonnet-4-20250514";
            let fake = FakeHttpClient::with_response(200, &success_response_json());
            let provider = AnthropicProvider::with_http_client("test-key", model, Box::new(fake));

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _ = provider.chat(&messages, &[], &mut budget).await.unwrap();

            let events = captured_events.lock().unwrap();
            assert!(
                events.iter().any(|event| {
                    event
                        .fields
                        .get("gen_ai.client.operation.duration")
                        .is_some_and(|value| {
                            value.parse::<f64>().is_ok_and(|duration| duration >= 0.0)
                        })
                        && event.fields.get("operation") == Some(&"chat".to_string())
                        && event.fields.get("model") == Some(&model.to_string())
                }),
                "expected gen_ai.client.operation.duration histogram event tagged with operation=chat and the exact model"
            );
        }

        #[tokio::test]
        async fn tool_call_counter_increments_per_returned_tool_call_with_name_and_source() {
            let (subscriber, _spans, captured_events) = setup_trace_capture();
            let fake = FakeHttpClient::with_response(200, &tool_use_response_json());
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "What's the weather?".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let tools = vec![ToolDefinition {
                name: "get_weather".into(),
                description: "Get weather for a location".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "location": {"type": "string"}
                    }
                }),
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let _ = provider.chat(&messages, &tools, &mut budget).await.unwrap();

            let events = captured_events.lock().unwrap();
            assert!(
                events.iter().any(|event| {
                    event.fields.get("simulacra.tool.calls") == Some(&"1".to_string())
                        && event.fields.get("tool_name") == Some(&"get_weather".to_string())
                        && event.fields.get("source") == Some(&"builtin".to_string())
                }),
                "expected simulacra.tool.calls counter event for each returned tool call with tool_name and source labels"
            );
        }

        #[tokio::test]
        async fn retryable_provider_errors_are_logged_at_warn_with_error_details() {
            let (subscriber, _spans, captured_events) = setup_trace_capture();
            let mut headers = HashMap::new();
            headers.insert("retry-after".to_owned(), "30".to_owned());
            let error_body = serde_json::to_vec(&serde_json::json!({
                "type": "error",
                "error": {"type": "rate_limit_error", "message": "too many requests"}
            }))
            .unwrap();
            let fake = FakeHttpClient::with_response_and_headers(429, &error_body, headers);
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let err = provider
                .chat(&messages, &[], &mut budget)
                .await
                .expect_err("retryable provider failure should still return an error");
            assert!(err.is_retryable());

            let events = captured_events.lock().unwrap();
            assert!(
                events.iter().any(|event| {
                    event.level == "WARN"
                        && event.current_span.as_deref() == Some("chat")
                        && event.fields.get("error_type").map(String::as_str) == Some("rate_limit")
                        && event.fields.get("status").map(String::as_str) == Some("429")
                }),
                "expected a WARN provider error event on the chat span with status 429 and category rate_limit"
            );
        }

        #[tokio::test]
        async fn non_retryable_provider_errors_are_logged_at_error_with_error_details() {
            let (subscriber, _spans, captured_events) = setup_trace_capture();
            let error_body = serde_json::to_vec(&serde_json::json!({
                "type": "error",
                "error": {"type": "authentication_error", "message": "invalid api key"}
            }))
            .unwrap();
            let fake = FakeHttpClient::with_response(401, &error_body);
            let provider = AnthropicProvider::with_http_client(
                "test-key",
                "claude-sonnet-4-20250514",
                Box::new(fake),
            );

            let messages = vec![Message {
                role: simulacra_types::Role::User,
                content: "Hello".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            }];
            let mut budget = fresh_budget();

            let _guard = tracing::subscriber::set_default(subscriber);
            let err = provider
                .chat(&messages, &[], &mut budget)
                .await
                .expect_err("non-retryable provider failure should still return an error");
            assert!(!err.is_retryable());

            let events = captured_events.lock().unwrap();
            assert!(
                events.iter().any(|event| {
                    event.level == "ERROR"
                        && event.current_span.as_deref() == Some("chat")
                        && event.fields.get("error_type").map(String::as_str)
                            == Some("client_error")
                        && event.fields.get("status").map(String::as_str) == Some("401")
                }),
                "expected an ERROR provider error event on the chat span with status 401 and category client_error"
            );
        }
    }

    // ── Prompt caching ─────────────────────────────────────────────

    fn hello() -> Vec<Message> {
        vec![Message {
            role: simulacra_types::Role::User,
            content: "Hello".into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }]
    }

    async fn sent_cache_control(caching: bool, stream: bool) -> Option<serde_json::Value> {
        let (capturing, captured) = CapturingHttpClient::new(200, &success_response_json());
        let mut provider =
            AnthropicProvider::with_http_client("k", "claude-sonnet-5-5", Box::new(capturing));
        if caching {
            provider = provider.with_prompt_caching();
        }
        let mut budget = fresh_budget();
        if stream {
            let sink = RecordingProviderStreamSink::default();
            provider
                .chat_stream(&hello(), &[], &mut budget, &sink)
                .await
                .unwrap();
        } else {
            provider.chat(&hello(), &[], &mut budget).await.unwrap();
        }
        let body = captured.lock().await.pop().expect("one request was sent");
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        body.get("cache_control").cloned()
    }

    #[tokio::test]
    async fn prompt_caching_asks_for_automatic_caching_on_both_paths() {
        let ephemeral = Some(serde_json::json!({ "type": "ephemeral" }));
        assert_eq!(sent_cache_control(true, false).await, ephemeral);
        assert_eq!(sent_cache_control(true, true).await, ephemeral);
    }

    #[test]
    fn prompt_caching_reports_whether_it_is_on() {
        assert!(!AnthropicProvider::new("k", "m").prompt_caching());
        assert!(
            AnthropicProvider::new("k", "m")
                .with_prompt_caching()
                .prompt_caching()
        );
    }

    #[tokio::test]
    async fn without_prompt_caching_the_request_carries_no_cache_control() {
        assert_eq!(sent_cache_control(false, false).await, None);
        assert_eq!(sent_cache_control(false, true).await, None);
    }

    fn text_message(role: simulacra_types::Role, content: &str) -> Message {
        Message {
            role,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }
    }

    async fn sent_bytes(caching: bool, stream: bool, messages: &[Message]) -> Vec<u8> {
        let (capturing, captured) = CapturingHttpClient::new(200, &success_response_json());
        let mut provider =
            AnthropicProvider::with_http_client("k", "claude-sonnet-5-5", Box::new(capturing));
        if caching {
            provider = provider.with_prompt_caching();
        }
        let mut budget = fresh_budget();
        if stream {
            let sink = RecordingProviderStreamSink::default();
            provider
                .chat_stream(messages, &[], &mut budget, &sink)
                .await
                .unwrap();
        } else {
            provider.chat(messages, &[], &mut budget).await.unwrap();
        }
        captured.lock().await.pop().expect("one request was sent")
    }

    async fn sent_body(caching: bool, messages: &[Message]) -> serde_json::Value {
        serde_json::from_slice(&sent_bytes(caching, false, messages).await).unwrap()
    }

    fn transcript_then_marked_context() -> Vec<Message> {
        use simulacra_types::Role;
        let mut context = text_message(Role::User, "<state>changes every wake</state>");
        context.provider_content = vec![super::super::cache_breakpoint_before()];
        vec![
            text_message(Role::System, "prompt"),
            text_message(Role::User, "first question"),
            text_message(Role::Assistant, "first answer"),
            context,
            text_message(Role::User, "next question"),
        ]
    }

    async fn sent_with_tools(caching: bool, messages: &[Message]) -> serde_json::Value {
        let (capturing, captured) = CapturingHttpClient::new(200, &success_response_json());
        let mut provider =
            AnthropicProvider::with_http_client("k", "claude-sonnet-5-5", Box::new(capturing));
        if caching {
            provider = provider.with_prompt_caching();
        }
        let tools = ["first", "last"].map(|name| ToolDefinition {
            name: name.into(),
            description: "d".into(),
            input_schema: serde_json::json!({ "type": "object" }),
        });
        provider
            .chat(messages, &tools, &mut fresh_budget())
            .await
            .unwrap();
        serde_json::from_slice(&captured.lock().await.pop().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn the_tools_are_cached_apart_from_the_system_prompt() {
        let body = sent_with_tools(true, &hello()).await;
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        let plain = sent_with_tools(false, &hello()).await;
        assert!(!plain.to_string().contains("cache_control"), "{plain}");
    }

    #[tokio::test]
    async fn marked_messages_keep_their_breakpoints_ahead_of_the_tools() {
        use simulacra_types::Role;
        for (marks, tools_marked) in [(2, true), (3, false)] {
            let mut messages = vec![text_message(Role::User, "q")];
            for _ in 0..marks {
                messages.push(text_message(Role::Assistant, "a"));
                let mut next = text_message(Role::User, "next");
                next.provider_content = vec![super::super::cache_breakpoint_before()];
                messages.push(next);
            }
            let body = sent_with_tools(true, &messages).await;
            assert_eq!(
                body["tools"][1].get("cache_control").is_some(),
                tools_marked
            );
            assert_eq!(body.to_string().matches("\"cache_control\"").count(), 4);
        }
    }

    #[tokio::test]
    async fn a_marked_message_caches_the_prefix_that_ends_before_it() {
        let body = sent_body(true, &transcript_then_marked_context()).await;
        assert_eq!(
            body["messages"][1]["content"],
            serde_json::json!([{
                "type": "text",
                "text": "first answer",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert_eq!(
            body["messages"][0]["content"],
            serde_json::json!("first question")
        );
        let marked = body.to_string().matches("\"cache_control\"").count();
        assert_eq!(
            marked, 2,
            "the marked prefix plus the automatic breakpoint: {body}"
        );
    }

    #[tokio::test]
    async fn a_marked_system_message_adds_no_breakpoint() {
        use simulacra_types::Role;
        let mut system = text_message(Role::System, "changes");
        system.provider_content = vec![super::super::cache_breakpoint_before()];
        let messages = vec![
            text_message(Role::User, "q"),
            text_message(Role::Assistant, "a"),
            system,
            text_message(Role::User, "next"),
        ];
        let body = sent_body(true, &messages).await;
        assert_eq!(body["messages"][1]["content"], serde_json::json!("a"));
        assert_eq!(body.to_string().matches("\"cache_control\"").count(), 1);
    }

    #[tokio::test]
    async fn a_marked_prefix_is_cached_on_the_streaming_path_too() {
        let bytes = sent_bytes(true, true, &transcript_then_marked_context()).await;
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
    }

    /// Every message marked, the assistant included: with caching off the
    /// bytes are exactly those of the unmarked transcript.
    #[tokio::test]
    async fn without_prompt_caching_marks_leave_the_request_byte_identical() {
        let plain = transcript_then_marked_context()
            .into_iter()
            .map(|mut message| {
                message.provider_content.clear();
                message
            })
            .collect::<Vec<_>>();
        let marked = plain
            .iter()
            .cloned()
            .map(|mut message| {
                message.provider_content = vec![super::super::cache_breakpoint_before()];
                message
            })
            .collect::<Vec<_>>();
        for stream in [false, true] {
            assert_eq!(
                sent_bytes(false, stream, &marked).await,
                sent_bytes(false, stream, &plain).await
            );
        }
    }

    #[tokio::test]
    async fn without_prompt_caching_a_marked_message_adds_nothing() {
        let body = sent_body(false, &transcript_then_marked_context()).await;
        assert!(!body.to_string().contains("cache_control"), "{body}");
        assert_eq!(
            body["messages"][1]["content"],
            serde_json::json!("first answer")
        );
    }
}
