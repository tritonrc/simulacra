//! Stateless JSON/SSE providers. A wire implementation is created for one
//! stream and owns only its protocol's in-progress response state.

use std::{future::Future, marker::PhantomData, pin::Pin, time::Instant};

use reqwest::{RequestBuilder, Url, header};
use serde_json::Value;
use simulacra_types::{BudgetExhausted, ProviderStreamSink, StreamingProvider};
use tracing::{Instrument, Span};

use crate::{
    Message, Provider, ProviderError, ProviderProfile, ProviderResponse, ResourceBudget,
    ToolDefinition, request_hints, tool_pairs::normalize_tool_pairs, transport,
};

pub(crate) mod history;
mod names;
mod sse;
mod telemetry;

pub(crate) use names::{Events, ToolNames};

type Reply = Result<ProviderResponse, ProviderError>;
type Pending<'a> = Pin<Box<dyn Future<Output = Reply> + Send + 'a>>;

pub(crate) trait Wire: Default + Send + Sync + 'static {
    const BASE_URL: &'static str;
    const PATH: &'static str;
    const MIN_OUTPUT_TOKENS: u64 = 0;
    /// Conservative ceiling when a multi-turn budget limits one request.
    const MAX_OUTPUT_TOKENS: u64;

    fn authenticate(req: RequestBuilder, key: &str) -> RequestBuilder;
    /// Most 429s only throttle the caller. Some protocols include a machine
    /// code that distinguishes a hard usage limit in the response body.
    fn throttle(
        _response: reqwest::Response,
        retry_after_ms: Option<u64>,
    ) -> impl Future<Output = ProviderError> + Send {
        std::future::ready(ProviderError::RateLimit { retry_after_ms })
    }
    /// Any other HTTP error status, for protocols that explain some codes.
    fn rejection(response: reqwest::Response) -> impl Future<Output = ProviderError> + Send {
        std::future::ready(rejected(response.status().as_u16()))
    }

    fn encode(req: Request<'_>) -> Result<Value, ProviderError>;
    fn decode(value: Value) -> Reply;

    /// Return Some only on an authoritative terminal event.
    fn event(
        &mut self,
        event: Value,
        sink: &mut Events<'_>,
    ) -> Result<Option<ProviderResponse>, ProviderError>;

    /// Keep what [`Self::record`] needs from a terminal response body.
    fn observe(&mut self, _response: &Value) {}

    /// Called only once the reply has been accepted.
    fn record(&self, _span: &Span) {}
}

pub(crate) struct Request<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub hint: Option<&'a str>,
    pub tools: &'a [ToolDefinition],
    pub forced: Option<&'a str>,
    pub names: &'a ToolNames,
    pub max_output_tokens: Option<u64>,
}

pub(crate) struct Native<W> {
    key: String,
    model: String,
    base_url: String,
    profile: ProviderProfile,
    client: reqwest::Client,
    /// One more top-level field for every request body.
    pub(crate) body_field: Option<(&'static str, Value)>,
    wire: PhantomData<W>,
}

impl<W: Wire> Native<W> {
    pub(crate) fn new(
        key: &str,
        model: &str,
        base_url: Option<&str>,
        profile: ProviderProfile,
    ) -> Self {
        Self {
            key: key.to_owned(),
            model: model.to_owned(),
            base_url: base_url.unwrap_or(W::BASE_URL).to_owned(),
            profile,
            client: transport::provider_http_client(transport::READ_IDLE_TIMEOUT),
            body_field: None,
            wire: PhantomData,
        }
    }

    fn call<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a ResourceBudget,
        forced: Option<&'a str>,
        sink: Option<&'a dyn ProviderStreamSink>,
    ) -> Pending<'a> {
        let provider = self.profile.provider_name;
        let span = telemetry::span(provider, &self.model);
        let call = async move {
            let mut started = None;
            let result = self
                .send(messages, tools, budget, forced, sink, &mut started)
                .await;
            telemetry::record(provider, &self.model, started, &result);
            result
        };
        Box::pin(call.instrument(span))
    }

    async fn send(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        budget: &ResourceBudget,
        forced: Option<&str>,
        sink: Option<&dyn ProviderStreamSink>,
        started: &mut Option<Instant>,
    ) -> Reply {
        budget.check_budget()?;
        let max_output_tokens = (budget.max_tokens != 0).then(|| {
            let remaining = budget.max_tokens.saturating_sub(budget.used_tokens);
            remaining.min(W::MAX_OUTPUT_TOKENS)
        });
        if max_output_tokens.is_some_and(|n| n < W::MIN_OUTPUT_TOKENS) {
            return Err(BudgetExhausted {
                resource: format!("tokens (minimum {} per request)", W::MIN_OUTPUT_TOKENS),
                used: budget.used_tokens.to_string(),
                limit: budget.max_tokens.to_string(),
            }
            .into());
        }
        let mut url = Url::parse(&self.base_url).map_err(|_| {
            ProviderError::Other("invalid provider URL; check configuration".into())
        })?;
        url.set_path(&format!("{}{}", url.path().trim_end_matches('/'), W::PATH));
        let span = tracing::Span::current();
        if let Some(host) = url.host_str() {
            span.record("server.address", host.trim_matches(['[', ']']));
        }
        if let Some(port) = url.port_or_known_default() {
            span.record("server.port", port);
        }
        let names = ToolNames::new(messages, tools, forced)?;
        let body = {
            let (history, hint) = request_hints::split(messages);
            let mut messages = normalize_tool_pairs(&history);
            names.encode_history(&mut messages);
            let req = Request {
                model: &self.model,
                messages: &messages,
                hint,
                tools,
                forced: forced.map(|name| names.wire(name)),
                names: &names,
                max_output_tokens,
            };
            let model = req.model;
            let mut body = W::encode(req)?;
            body["model"] = Value::from(model);
            body["store"] = Value::Bool(false);
            if let Some((name, value)) = &self.body_field {
                body[*name] = value.clone();
            }
            if sink.is_some() {
                body["stream"] = Value::Bool(true);
            }
            body
        };
        let send_error =
            |err| transport::transport_error(transport::TransportStage::SendRequest, &err);
        let request = W::authenticate(self.client.post(url), &self.key)
            .json(&body)
            .build()
            .map_err(send_error)?;
        // Local rejections still have a chat span, but no HTTP latency.
        *started = Some(Instant::now());
        let response = self.client.execute(request).await.map_err(send_error)?;
        if !response.status().is_success() {
            return Err(http_error::<W>(response).await);
        }
        let mut wire = W::default();
        let reply = if let Some(sink) = sink {
            sse::read(response, &mut wire, names.events(sink)).await?
        } else {
            let bytes = response
                .bytes()
                .await
                .map_err(transport::read_error("response body"))?;
            let value = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
            wire.observe(&value);
            W::decode(value)?
        };
        let reply = names.restore(reply)?;
        wire.record(&span);
        Ok(reply)
    }
}

impl<W: Wire> Provider for Native<W> {
    fn profile(&self) -> Option<ProviderProfile> {
        Some(self.profile)
    }

    fn chat<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
    ) -> Pending<'a> {
        self.call(messages, tools, budget, None, None)
    }

    fn chat_forcing_tool<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        tool_name: &'a str,
    ) -> Pending<'a> {
        self.call(messages, tools, budget, Some(tool_name), None)
    }

    fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
        Some(self)
    }
}

impl<W: Wire> StreamingProvider for Native<W> {
    fn chat_stream<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        sink: &'a dyn ProviderStreamSink,
    ) -> Pending<'a> {
        self.call(messages, tools, budget, None, Some(sink))
    }
}

// Error payloads can quote credentials, entire prompts and tool arguments.
// Never surface their prose, even when inspecting a structured error code.
async fn http_error<W: Wire>(response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    if status == 429 {
        let retry_after_ms = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .map(|seconds| seconds.saturating_mul(1000));
        return W::throttle(response, retry_after_ms).await;
    }
    W::rejection(response).await
}

pub(crate) fn rejected(status: u16) -> ProviderError {
    ProviderError::classify(status, format!("provider rejected request (HTTP {status})"))
}

pub(crate) fn malformed() -> ProviderError {
    ProviderError::Other("invalid provider response; check endpoint and model compatibility".into())
}

pub(crate) fn image_sources(msg: &Message) -> impl Iterator<Item = &Value> {
    msg.provider_content
        .iter()
        .filter(|block| block.provider == "anthropic" && block.value["type"] == "image")
        .map(|block| &block.value["source"])
}

pub(crate) fn inline_image(source: &Value) -> Option<(&str, &str)> {
    if source["type"] != "base64" {
        return None;
    }
    let mime = source["media_type"].as_str()?;
    let data = source["data"].as_str()?;
    (!mime.is_empty() && !data.is_empty()).then_some((mime, data))
}
