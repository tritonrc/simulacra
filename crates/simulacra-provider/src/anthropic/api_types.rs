//! Serde models for the Anthropic Messages API.

use serde::{Deserialize, Serialize};

// ── Request types ──────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub(crate) struct ApiRequest<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    pub messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ApiTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice<'a>>,
    /// Automatic prompt caching: Anthropic places the breakpoint on the last
    /// cacheable block. A later call may read that prefix back (see S065).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
    /// Set when the host edits earlier messages between calls (see S069).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<super::edited_history::DropInvalidatedThinking>,
    /// Indexes into `messages` that end a host-marked cacheable prefix.
    #[serde(skip)]
    pub cache_breakpoints: Vec<usize>,
    /// The last message is a hint sent as user text, absent from the next
    /// request, so no cached prefix may include it.
    #[serde(skip)]
    pub ends_with_hint_text: bool,
}

impl ApiRequest<'_> {
    /// The wire body, with `cache_control` on each marked prefix's last block.
    pub(crate) fn body(&self) -> serde_json::Result<Vec<u8>> {
        if self.cache_breakpoints.is_empty() {
            return serde_json::to_vec(self);
        }
        let mut body = serde_json::to_value(self)?;
        super::cache_breakpoints::apply(
            &mut body,
            &self.cache_breakpoints,
            self.cache_control.is_some(),
        );
        serde_json::to_vec(&body)
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ToolChoice<'a> {
    Tool { name: &'a str },
}

#[derive(Debug, Serialize)]
pub(crate) struct CacheControl {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

impl CacheControl {
    pub(crate) const EPHEMERAL: Self = Self { kind: "ephemeral" };
}

#[derive(Debug, Serialize)]
pub(crate) struct ApiMessage {
    pub role: String,
    /// Set on a system message that applies to one request only (see S074).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_at: Option<&'static str>,
    pub content: ApiMessageContent,
}

/// Message content can be a plain string or an array of content blocks.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum ApiMessageContent {
    Text(String),
    Blocks(Vec<ApiRequestContentBlock>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ApiRequestContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
    #[serde(rename = "image")]
    Image { source: serde_json::Value },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
}

/// A `tool_result` carries either plain text or a block array.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum ToolResultContent {
    Text(String),
    Blocks(Vec<ApiRequestContentBlock>),
}

#[derive(Debug, Serialize)]
pub(crate) struct ApiTool<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub input_schema: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

// ── Response types ─────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(crate) struct ApiResponse {
    pub id: String,
    pub content: Vec<ApiResponseContentBlock>,
    pub model: String,
    pub stop_reason: Option<String>,
    pub usage: ApiUsage,
    /// What Anthropic changed in the request's history before answering.
    /// Read leniently: it is telemetry, and must not fail a good reply.
    #[serde(default)]
    pub input_transformations: serde_json::Value,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ApiResponseContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "thinking")]
    Thinking {
        #[allow(dead_code)]
        thinking: String,
        #[allow(dead_code)]
        signature: Option<String>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking {
        #[allow(dead_code)]
        data: String,
    },
}

#[derive(Debug, Deserialize)]
pub(crate) struct ApiUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
}

// ── Error response ─────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(crate) struct ApiErrorResponse {
    pub error: ApiErrorDetail,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ApiErrorDetail {
    /// Anthropic error type (e.g. "authentication_error", "rate_limit_error").
    /// Reserved for future fine-grained error classification.
    #[serde(rename = "type")]
    #[allow(dead_code)]
    pub error_type: String,
    pub message: String,
}

// ── Conversions ────────────────────────────────────────────────────

use simulacra_types::{
    FinishReason, Message, ProviderContentBlock, ProviderResponse, Role, TokenUsage,
    ToolCallMessage, ToolDefinition,
};

use crate::finish_reason::sanitize_other_reason;
use crate::tool_pairs::normalize_tool_pairs;

/// Map an Anthropic `stop_reason` to our `FinishReason`. A value we don't
/// recognize yet — or no `stop_reason` at all — carries its raw string in
/// `Other` rather than silently becoming `EndTurn`.
pub(crate) fn map_stop_reason(stop_reason: Option<&str>) -> FinishReason {
    match stop_reason {
        Some("tool_use") => FinishReason::ToolUse,
        Some("end_turn") => FinishReason::EndTurn,
        Some("max_tokens") => FinishReason::MaxTokens,
        Some("stop_sequence") => FinishReason::StopSequence,
        Some("refusal") => FinishReason::Refusal,
        Some(other) => FinishReason::Other(sanitize_other_reason(other)),
        None => FinishReason::Other("missing".to_string()),
    }
}

/// Tool calls are only safe to execute when the turn genuinely ended in
/// `tool_use`. A refusal, a truncation, or any other/unknown finish reason
/// means the accumulated tool_use blocks are not a complete, intentional
/// request, so they must not reach the dispatcher. This is the single choke
/// point both the streaming and non-streaming response paths call through.
pub(crate) fn drop_tool_calls_unless_tool_use(
    finish_reason: &FinishReason,
    tool_calls: &mut Vec<ToolCallMessage>,
) {
    if *finish_reason == FinishReason::ToolUse || tool_calls.is_empty() {
        return;
    }
    let tool_names: Vec<&str> = tool_calls.iter().map(|tc| tc.name.as_str()).collect();
    tracing::warn!(
        finish_reason = ?finish_reason,
        tool_names = ?tool_names,
        "dropping tool call(s) collected under a non-tool_use finish reason"
    );
    tool_calls.clear();
}

fn message_sequence_changed(original: &[Message], normalized: &[Message]) -> bool {
    if original.len() != normalized.len() {
        return true;
    }

    original
        .iter()
        .zip(normalized.iter())
        .any(|(left, right)| !messages_equal(left, right))
}

fn messages_equal(left: &Message, right: &Message) -> bool {
    // Provider-native content is part of message identity because Anthropic
    // requires thinking blocks to be returned verbatim in tool-use transcripts.
    left.role == right.role
        && left.content == right.content
        && left.tool_call_id == right.tool_call_id
        && left.provider_content == right.provider_content
        && left.tool_calls.len() == right.tool_calls.len()
        && left
            .tool_calls
            .iter()
            .zip(right.tool_calls.iter())
            .all(|(left_call, right_call)| {
                left_call.id == right_call.id
                    && left_call.name == right_call.name
                    && left_call.arguments == right_call.arguments
            })
}

fn anthropic_provider_blocks(
    provider_content: &[ProviderContentBlock],
) -> Vec<ApiRequestContentBlock> {
    provider_content
        .iter()
        .filter(|block| block.provider == "anthropic")
        .filter_map(
            |block| match block.value.get("type").and_then(|value| value.as_str()) {
                Some("thinking") => {
                    let signature = block
                        .value
                        .get("signature")
                        .and_then(|value| value.as_str())
                        .map(ToString::to_string);
                    if signature.is_none() {
                        tracing::warn!(
                            "Anthropic thinking block is missing a signature; Anthropic will likely reject the continued request"
                        );
                    }
                    Some(ApiRequestContentBlock::Thinking {
                        thinking: block
                            .value
                            .get("thinking")
                            .and_then(|value| value.as_str())
                            .unwrap_or("")
                            .to_string(),
                        signature,
                    })
                }
                Some("redacted_thinking") => Some(ApiRequestContentBlock::RedactedThinking {
                    data: block
                        .value
                        .get("data")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                }),
                _ => None,
            },
        )
        .collect()
}

/// The Anthropic `image` blocks a tool attached to its result, in order.
/// `source` is whatever the host supplied; the adapter does not read it.
fn anthropic_tool_result_images(blocks: &[ProviderContentBlock]) -> Vec<ApiRequestContentBlock> {
    blocks
        .iter()
        .filter(|block| block.provider == "anthropic")
        .filter(|block| block.value.get("type").and_then(|t| t.as_str()) == Some("image"))
        .map(|block| ApiRequestContentBlock::Image {
            source: block
                .value
                .get("source")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        })
        .collect()
}

fn tool_result_count(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .count()
}

/// Convert simulacra Messages into Anthropic API messages, extracting system messages separately.
/// `max_tokens` should be derived from the remaining budget by the caller.
pub(crate) fn build_request_parts<'a>(
    messages: &'a [Message],
    tools: &'a [ToolDefinition],
    model: &'a str,
    max_tokens: u32,
) -> ApiRequest<'a> {
    let (without_hints, hint_text) = if super::mid_system::supported(model) {
        (None, None)
    } else {
        let (history, hint) = crate::request_hints::split(messages);
        (Some(history), hint)
    };
    let messages = without_hints.as_deref().unwrap_or(messages);
    let normalized = normalize_tool_pairs(messages);
    if message_sequence_changed(messages, &normalized) {
        let original_tool_results = tool_result_count(messages);
        let normalized_tool_results = tool_result_count(&normalized);
        tracing::debug!(
            original_tool_results,
            normalized_tool_results,
            "normalized Anthropic tool_result sequence"
        );
    }

    let mut system_text: Option<String> = None;
    let mut api_messages: Vec<ApiMessage> = Vec::new();
    let mut cache_breakpoints = Vec::new();
    let mut hint_text_at = None;

    for msg in &normalized {
        // Anthropic takes a system message only between a user message and an
        // assistant one, or last.
        if msg.role != Role::Assistant && api_messages.last().is_some_and(is_system) {
            api_messages.pop();
        }
        // System content leads every request, so it can never end a prefix.
        if msg.role != Role::System
            && super::cache_breakpoints::is_marked(msg)
            && !api_messages.is_empty()
        {
            // A cleared message is in no cached prefix.
            cache_breakpoints.extend(api_messages.iter().rposition(|m| !is_system(m)));
        }
        match msg.role {
            Role::System if msg.is_request_hint() => {
                let after_user = api_messages.last().is_some_and(|m| m.role == "user");
                api_messages.push(if after_user {
                    ApiMessage {
                        role: "system".into(),
                        clear_at: Some(super::mid_system::CLEAR_AT),
                        content: ApiMessageContent::Text(msg.content.clone()),
                    }
                } else {
                    hint_text_at = Some(api_messages.len());
                    user_text(crate::request_hints::as_user_text(&msg.content))
                });
            }
            Role::System => {
                // Anthropic takes system as a top-level field, not in messages.
                // Concatenate if multiple system messages exist (defensive).
                system_text = Some(match system_text {
                    Some(existing) => format!("{existing}\n\n{}", msg.content),
                    None => msg.content.clone(),
                });
            }
            Role::User => {
                api_messages.push(ApiMessage {
                    role: "user".into(),
                    clear_at: None,
                    content: ApiMessageContent::Text(msg.content.clone()),
                });
            }
            Role::Assistant => {
                // Build content blocks: text + tool_use (required for multi-turn tool conversations)
                let mut blocks: Vec<ApiRequestContentBlock> =
                    anthropic_provider_blocks(&msg.provider_content);
                if !msg.content.is_empty() {
                    blocks.push(ApiRequestContentBlock::Text {
                        text: msg.content.clone(),
                    });
                }
                for tc in &msg.tool_calls {
                    blocks.push(ApiRequestContentBlock::ToolUse {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        input: tc.arguments.clone(),
                    });
                }
                if blocks.is_empty() {
                    // A response reduced to nothing (no text, no tool_use,
                    // and no *supported* provider block — unsupported
                    // provider_content, like a dropped assistant image,
                    // doesn't count) is journal evidence, not a wire
                    // message. This must be decided after filtering
                    // provider_content into wire blocks: a message whose
                    // only provider_content is unsupported still has
                    // nothing left to send. Anthropic rejects an empty
                    // assistant content block, and there is nothing to
                    // resume from, so omit it instead of encoding
                    // `{"role":"assistant","content":""}`.
                    continue;
                }
                let content = if super::cache_breakpoints::only_markers(&msg.provider_content)
                    && blocks.len() == 1
                    && msg.tool_calls.is_empty()
                {
                    ApiMessageContent::Text(msg.content.clone())
                } else {
                    ApiMessageContent::Blocks(blocks)
                };
                api_messages.push(ApiMessage {
                    role: "assistant".into(),
                    clear_at: None,
                    content,
                });
            }
            Role::Tool => {
                // Tool results go as user messages with tool_result content blocks.
                let Some(tool_call_id) = msg.tool_call_id.clone() else {
                    continue;
                };
                let images = anthropic_tool_result_images(&msg.provider_content);
                let content = if images.is_empty() {
                    ToolResultContent::Text(msg.content.clone())
                } else {
                    let mut blocks = Vec::with_capacity(images.len() + 1);
                    if !msg.content.is_empty() {
                        blocks.push(ApiRequestContentBlock::Text {
                            text: msg.content.clone(),
                        });
                    }
                    blocks.extend(images);
                    ToolResultContent::Blocks(blocks)
                };
                api_messages.push(ApiMessage {
                    role: "user".into(),
                    clear_at: None,
                    content: ApiMessageContent::Blocks(vec![ApiRequestContentBlock::ToolResult {
                        tool_use_id: tool_call_id,
                        content,
                        is_error: false,
                    }]),
                });
            }
        }
    }

    if let Some(hint) = hint_text {
        hint_text_at = Some(api_messages.len());
        api_messages.push(user_text(crate::request_hints::as_user_text(hint)));
    }

    let api_tools: Vec<ApiTool<'_>> = tools
        .iter()
        .map(|t| ApiTool {
            name: &t.name,
            description: &t.description,
            input_schema: &t.input_schema,
            cache_control: None,
        })
        .collect();

    ApiRequest {
        model,
        max_tokens,
        stream: false,
        ends_with_hint_text: hint_text_at.is_some_and(|at| at + 1 == api_messages.len()),
        messages: api_messages,
        system: system_text,
        tools: api_tools,
        tool_choice: None,
        thinking: None,
        cache_control: None,
        cache_breakpoints,
    }
}

fn is_system(message: &ApiMessage) -> bool {
    message.role == "system"
}

fn user_text(text: String) -> ApiMessage {
    ApiMessage {
        role: "user".into(),
        clear_at: None,
        content: ApiMessageContent::Text(text),
    }
}

/// Convert an Anthropic API response into a simulacra ProviderResponse.
pub(crate) fn into_provider_response(resp: ApiResponse) -> ProviderResponse {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut provider_content = Vec::new();

    for block in &resp.content {
        match block {
            ApiResponseContentBlock::Text { text } => {
                text_parts.push(text.clone());
            }
            ApiResponseContentBlock::ToolUse { id, name, input } => {
                tool_calls.push(ToolCallMessage {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: input.clone(),
                });
            }
            ApiResponseContentBlock::Thinking {
                thinking,
                signature,
            } => {
                provider_content.push(ProviderContentBlock {
                    provider: "anthropic".to_string(),
                    value: serde_json::json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": signature,
                    }),
                });
            }
            ApiResponseContentBlock::RedactedThinking { data } => {
                provider_content.push(ProviderContentBlock {
                    provider: "anthropic".to_string(),
                    value: serde_json::json!({
                        "type": "redacted_thinking",
                        "data": data,
                    }),
                });
            }
        }
    }

    let finish_reason = map_stop_reason(resp.stop_reason.as_deref());
    drop_tool_calls_unless_tool_use(&finish_reason, &mut tool_calls);

    ProviderResponse {
        message: Message {
            role: Role::Assistant,
            content: text_parts.join(""),
            tool_calls,
            tool_call_id: None,
            provider_content,
        },
        token_usage: TokenUsage {
            input_tokens: resp
                .usage
                .input_tokens
                .saturating_add(resp.usage.cache_read_input_tokens)
                .saturating_add(resp.usage.cache_creation_input_tokens),
            output_tokens: resp.usage.output_tokens,
            cache_read_input_tokens: resp.usage.cache_read_input_tokens,
            cache_write_input_tokens: resp.usage.cache_creation_input_tokens,
        },
        finish_reason,
        provider_response_id: Some(resp.id),
        model: resp.model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn map_stop_reason_sanitizes_odd_characters_and_caps_length() {
        let raw = "weird\"va\\lue\nhere";
        let reason = map_stop_reason(Some(raw));
        assert_eq!(reason, FinishReason::Other("weird_va_lue_here".to_string()));

        // The journal persists FinishReason via Debug and replay_helpers.rs
        // reconstructs it by stripping a literal `Other("` / `")` wrapper;
        // a sanitized value can never contain the quote/backslash that
        // would break that round trip.
        let debug = format!("{reason:?}");
        assert_eq!(debug, "Other(\"weird_va_lue_here\")");

        let long_raw = "a".repeat(100);
        match map_stop_reason(Some(&long_raw)) {
            FinishReason::Other(s) => assert_eq!(s.len(), 64),
            other => panic!("expected Other, got {other:?}"),
        }
    }

    fn assistant(content: &str, tool_call_ids: &[&str]) -> Message {
        Message {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: tool_call_ids
                .iter()
                .map(|id| ToolCallMessage {
                    id: (*id).into(),
                    name: format!("tool_{id}"),
                    arguments: json!({ "id": id }),
                })
                .collect(),
            tool_call_id: None,
            provider_content: vec![],
        }
    }

    fn user(content: &str) -> Message {
        Message {
            role: Role::User,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }
    }

    fn tool(tool_call_id: &str, content: &str) -> Message {
        Message {
            role: Role::Tool,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: Some(tool_call_id.into()),
            provider_content: vec![],
        }
    }

    fn malformed_tool(content: &str) -> Message {
        Message {
            role: Role::Tool,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        }
    }

    fn assert_message(message: &Message, role: Role, content: &str, tool_call_id: Option<&str>) {
        assert_eq!(message.role, role);
        assert_eq!(message.content, content);
        assert_eq!(message.tool_call_id.as_deref(), tool_call_id);
    }

    fn tool_result_id(api_message: &ApiMessage) -> Option<&str> {
        let ApiMessageContent::Blocks(blocks) = &api_message.content else {
            return None;
        };
        blocks.iter().find_map(|block| {
            if let ApiRequestContentBlock::ToolResult { tool_use_id, .. } = block {
                Some(tool_use_id.as_str())
            } else {
                None
            }
        })
    }

    /// The whole wire form of an API message. Assertions compare against this
    /// rather than a single block so a stray block anywhere in the message
    /// fails the test.
    fn api_message_json(api_message: &ApiMessage) -> serde_json::Value {
        serde_json::to_value(api_message).expect("api message should serialize to JSON")
    }

    /// The wire form of the first `tool_result` block in an API message.
    fn tool_result_json(api_message: &ApiMessage) -> Option<serde_json::Value> {
        api_message_json(api_message)["content"]
            .as_array()?
            .iter()
            .find(|block| block["type"] == "tool_result")
            .cloned()
    }

    /// The plain-string `content` of the first `tool_result` block, if it is
    /// a plain string on the wire.
    fn tool_result_content(api_message: &ApiMessage) -> Option<String> {
        tool_result_json(api_message)?["content"]
            .as_str()
            .map(ToOwned::to_owned)
    }

    fn tool_with_provider_content(
        tool_call_id: &str,
        content: &str,
        provider_content: Vec<ProviderContentBlock>,
    ) -> Message {
        Message {
            role: Role::Tool,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: Some(tool_call_id.into()),
            provider_content,
        }
    }

    /// An Anthropic `image` block whose `source` is whatever the host supplied.
    fn anthropic_image_block(source: serde_json::Value) -> ProviderContentBlock {
        ProviderContentBlock {
            provider: "anthropic".into(),
            value: json!({ "type": "image", "source": source }),
        }
    }

    fn base64_source(data: &str) -> serde_json::Value {
        json!({ "type": "base64", "media_type": "image/png", "data": data })
    }

    fn url_source(url: &str) -> serde_json::Value {
        json!({ "type": "url", "url": url })
    }

    /// A `file` source carrying an extra nested field the adapter has never
    /// heard of; it must come out exactly as it went in.
    fn file_source(file_id: &str) -> serde_json::Value {
        json!({ "type": "file", "file_id": file_id, "extra": { "nested": true } })
    }

    fn serialized_request(request: &ApiRequest<'_>) -> String {
        serde_json::to_string(request).expect("request should serialize to JSON")
    }

    /// Exact bytes the adapter produced for `assistant("use tool", &["X"])`
    /// followed by `tool("X", "plain result")` before tool results could carry
    /// provider blocks. Captured by running `build_request_parts` on that
    /// input and recording `serde_json::to_string` of the result.
    const PLAIN_TOOL_RESULT_REQUEST: &str = r#"{"model":"claude-test","max_tokens":1024,"messages":[{"role":"assistant","content":[{"type":"text","text":"use tool"},{"type":"tool_use","id":"X","name":"tool_X","input":{"id":"X"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"X","content":"plain result"}]}]}"#;

    /// Exact bytes the adapter produced for a lone assistant message whose
    /// `provider_content` holds one Anthropic block it does not forward,
    /// captured the same way as `PLAIN_TOOL_RESULT_REQUEST`.
    const ASSISTANT_TEXT_ONLY_REQUEST: &str = r#"{"model":"claude-test","max_tokens":1024,"messages":[{"role":"assistant","content":[{"type":"text","text":"assistant text"}]}]}"#;

    fn has_tool_use(api_message: &ApiMessage, id: &str) -> bool {
        let ApiMessageContent::Blocks(blocks) = &api_message.content else {
            return false;
        };
        blocks.iter().any(|block| {
            matches!(
                block,
                ApiRequestContentBlock::ToolUse { id: tool_use_id, .. } if tool_use_id == id
            )
        })
    }

    fn has_thinking(api_message: &ApiMessage, signature: &str) -> bool {
        let ApiMessageContent::Blocks(blocks) = &api_message.content else {
            return false;
        };
        blocks.iter().any(|block| {
            matches!(
                block,
                ApiRequestContentBlock::Thinking {
                    signature: Some(block_signature),
                    ..
                } if block_signature == signature
            )
        })
    }

    fn has_unsigned_thinking(api_message: &ApiMessage) -> bool {
        let ApiMessageContent::Blocks(blocks) = &api_message.content else {
            return false;
        };
        blocks.iter().any(|block| {
            matches!(
                block,
                ApiRequestContentBlock::Thinking {
                    signature: None,
                    ..
                }
            )
        })
    }

    fn has_redacted_thinking(api_message: &ApiMessage, data: &str) -> bool {
        let ApiMessageContent::Blocks(blocks) = &api_message.content else {
            return false;
        };
        blocks.iter().any(|block| {
            matches!(
                block,
                ApiRequestContentBlock::RedactedThinking { data: block_data } if block_data == data
            )
        })
    }

    fn assert_same_messages(actual: &[Message], expected: &[Message]) {
        let actual = serde_json::to_vec(actual).expect("actual messages should serialize");
        let expected = serde_json::to_vec(expected).expect("expected messages should serialize");
        assert_eq!(actual, expected);
    }

    #[derive(Clone, Default)]
    struct CapturedEvents(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl<S> tracing_subscriber::Layer<S> for CapturedEvents
    where
        S: tracing::Subscriber,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Visitor<'a> {
                fields: &'a mut Vec<String>,
            }

            impl tracing::field::Visit for Visitor<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.fields.push(format!("{}={value:?}", field.name()));
                }
            }

            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }

            let mut fields = Vec::new();
            event.record(&mut Visitor {
                fields: &mut fields,
            });
            self.0
                .lock()
                .expect("captured events mutex poisoned")
                .push(fields.into_iter().collect::<Vec<_>>().join(" "));
        }
    }

    #[test]
    fn normalize_dedups_and_reorders_resume_sequence() {
        let messages = vec![
            assistant("", &["X"]),
            tool("X", "paused"),
            assistant("evidence", &[]),
            user("ship it"),
            tool("X", "real"),
        ];

        let normalized = normalize_tool_pairs(&messages);

        assert_eq!(normalized.len(), 4);
        assert_message(&normalized[0], Role::Assistant, "", None);
        assert_eq!(normalized[0].tool_calls[0].id, "X");
        assert_message(&normalized[1], Role::Tool, "paused", Some("X"));
        assert_message(&normalized[2], Role::Assistant, "evidence", None);
        assert_message(&normalized[3], Role::User, "ship it", None);
    }

    #[test]
    fn normalize_dedups_tool_results_per_assistant_turn() {
        let messages = vec![
            assistant("first", &["X"]),
            tool("X", "first result"),
            assistant("second", &["X"]),
            tool("X", "second result"),
            user("done"),
        ];

        let normalized = normalize_tool_pairs(&messages);

        assert_eq!(normalized.len(), 5);
        assert_message(&normalized[0], Role::Assistant, "first", None);
        assert_message(&normalized[1], Role::Tool, "first result", Some("X"));
        assert_message(&normalized[2], Role::Assistant, "second", None);
        assert_message(&normalized[3], Role::Tool, "second result", Some("X"));
        assert_message(&normalized[4], Role::User, "done", None);
    }

    #[test]
    fn normalize_drops_orphan_tool_result() {
        let messages = vec![user("hello"), tool("orphan", "no matching call")];

        let normalized = normalize_tool_pairs(&messages);

        assert_eq!(normalized.len(), 1);
        assert_message(&normalized[0], Role::User, "hello", None);
    }

    #[test]
    fn normalize_drops_malformed_tool_result_without_tool_call_id() {
        let messages = vec![user("hello"), malformed_tool("missing id")];

        let normalized = normalize_tool_pairs(&messages);

        assert_eq!(normalized.len(), 1);
        assert_message(&normalized[0], Role::User, "hello", None);
    }

    #[test]
    fn normalize_places_multiple_tool_results_after_their_assistant() {
        let messages = vec![
            assistant("needs tools", &["A", "B"]),
            user("later"),
            tool("B", "result b"),
            tool("A", "result a"),
        ];

        let normalized = normalize_tool_pairs(&messages);

        assert_eq!(normalized.len(), 4);
        assert_message(&normalized[0], Role::Assistant, "needs tools", None);
        assert_message(&normalized[1], Role::Tool, "result a", Some("A"));
        assert_message(&normalized[2], Role::Tool, "result b", Some("B"));
        assert_message(&normalized[3], Role::User, "later", None);
    }

    #[test]
    fn normalize_is_identity_for_valid_transcript() {
        let messages = vec![
            assistant("needs tool", &["A"]),
            tool("A", "result"),
            user("done"),
        ];

        let normalized = normalize_tool_pairs(&messages);

        assert_eq!(normalized.len(), messages.len());
        for (actual, expected) in normalized.iter().zip(messages.iter()) {
            assert_message(
                actual,
                expected.role.clone(),
                &expected.content,
                expected.tool_call_id.as_deref(),
            );
            assert_eq!(actual.tool_calls.len(), expected.tool_calls.len());
        }
    }

    #[test]
    fn normalize_is_identity_for_valid_two_turn_multi_tool_transcript() {
        let messages = vec![
            assistant("first", &["A"]),
            tool("A", "result a"),
            assistant("second", &["B"]),
            tool("B", "result b"),
            user("done"),
        ];

        let normalized = normalize_tool_pairs(&messages);

        assert_same_messages(&normalized, &messages);
    }

    #[test]
    fn build_request_parts_preserves_anthropic_thinking_blocks_on_assistant_tool_use() {
        let mut assistant = assistant("use tool", &["X"]);
        assistant.provider_content = vec![
            ProviderContentBlock {
                provider: "anthropic".to_string(),
                value: json!({
                    "type": "thinking",
                    "thinking": "summary",
                    "signature": "sig-123"
                }),
            },
            ProviderContentBlock {
                provider: "anthropic".to_string(),
                value: json!({
                    "type": "redacted_thinking",
                    "data": "encrypted"
                }),
            },
        ];
        let messages = vec![assistant, tool("X", "result")];

        let request = build_request_parts(&messages, &[], "claude-fable-5", 1024);

        assert_eq!(request.messages.len(), 2);
        assert!(has_thinking(&request.messages[0], "sig-123"));
        assert!(has_redacted_thinking(&request.messages[0], "encrypted"));
        assert!(has_tool_use(&request.messages[0], "X"));
        assert_eq!(tool_result_id(&request.messages[1]), Some("X"));
    }

    #[test]
    fn build_request_parts_uses_blocks_for_provider_only_assistant_content() {
        let assistant = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![ProviderContentBlock {
                provider: "anthropic".to_string(),
                value: json!({
                    "type": "thinking",
                    "thinking": "",
                    "signature": "sig-only"
                }),
            }],
        };

        let messages = vec![assistant];
        let request = build_request_parts(&messages, &[], "claude-fable-5", 1024);

        assert_eq!(request.messages.len(), 1);
        assert!(has_thinking(&request.messages[0], "sig-only"));
    }

    #[test]
    fn build_request_parts_warns_for_unsigned_anthropic_thinking_blocks() {
        use tracing_subscriber::prelude::*;

        let assistant = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![ProviderContentBlock {
                provider: "anthropic".to_string(),
                value: json!({
                    "type": "thinking",
                    "thinking": "unsigned"
                }),
            }],
        };
        let captured = CapturedEvents::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let messages = vec![assistant];

        let request = tracing::subscriber::with_default(subscriber, || {
            build_request_parts(&messages, &[], "claude-fable-5", 1024)
        });

        assert!(has_unsigned_thinking(&request.messages[0]));
        let events = captured.0.lock().expect("captured events mutex poisoned");
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("thinking block is missing a signature"));
    }

    #[test]
    fn build_request_parts_warns_for_unmatched_assistant_tool_use() {
        use tracing_subscriber::prelude::*;

        let captured = CapturedEvents::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let messages = vec![assistant("need the missing value", &["missing"])];

        tracing::subscriber::with_default(subscriber, || {
            let _request = build_request_parts(&messages, &[], "claude-test", 1024);
        });

        let events = captured.0.lock().expect("captured events mutex poisoned");
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("tool_use_id=missing"));
        assert!(events[0].contains("content_preview=need the missing value"));
        assert!(events[0].contains("the provider will likely reject"));
    }

    #[test]
    fn build_request_parts_emits_one_tool_result_per_id() {
        let messages = vec![
            assistant("", &["X"]),
            tool("X", "paused"),
            assistant("evidence", &[]),
            user("ship it"),
            tool("X", "real"),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);
        let tool_results: Vec<_> = request
            .messages
            .iter()
            .filter(|message| tool_result_id(message) == Some("X"))
            .collect();

        assert_eq!(tool_results.len(), 1);
        assert_eq!(
            tool_result_content(tool_results[0]).as_deref(),
            Some("paused")
        );
        assert_eq!(request.messages.len(), 4);
        assert!(has_tool_use(&request.messages[0], "X"));
        assert_eq!(tool_result_id(&request.messages[1]), Some("X"));
        assert_eq!(request.messages[2].role, "assistant");
        assert!(matches!(
            &request.messages[2].content,
            ApiMessageContent::Text(content) if content == "evidence"
        ));
        assert_eq!(request.messages[3].role, "user");
        assert!(matches!(
            &request.messages[3].content,
            ApiMessageContent::Text(content) if content == "ship it"
        ));
    }

    #[test]
    fn build_request_parts_keeps_tool_result_without_images_byte_identical() {
        let messages = vec![assistant("use tool", &["X"]), tool("X", "plain result")];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(serialized_request(&request), PLAIN_TOOL_RESULT_REQUEST);
        assert_eq!(
            tool_result_content(&request.messages[1]).as_deref(),
            Some("plain result")
        );
    }

    #[test]
    fn build_request_parts_places_tool_text_before_anthropic_images_with_sources_untouched() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content(
                "X",
                "screen follows",
                vec![
                    anthropic_image_block(base64_source("first")),
                    anthropic_image_block(url_source("https://example.test/second.png")),
                    anthropic_image_block(file_source("file_third")),
                ],
            ),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(request.messages.len(), 2);
        assert_eq!(
            api_message_json(&request.messages[1]),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "X",
                    "content": [
                        { "type": "text", "text": "screen follows" },
                        { "type": "image", "source": base64_source("first") },
                        { "type": "image", "source": url_source("https://example.test/second.png") },
                        { "type": "image", "source": file_source("file_third") }
                    ]
                }]
            })
        );
    }

    #[test]
    fn build_request_parts_omits_empty_tool_text_when_images_are_present() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content("X", "", vec![anthropic_image_block(base64_source("only"))]),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(
            api_message_json(&request.messages[1]),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "X",
                    "content": [
                        { "type": "image", "source": base64_source("only") }
                    ]
                }]
            })
        );
    }

    /// Blocks the `Role::Tool` branch must ignore: a foreign provider's image,
    /// and Anthropic blocks whose type is not `image`.
    fn ignored_tool_blocks() -> Vec<ProviderContentBlock> {
        vec![
            ProviderContentBlock {
                provider: "openai".into(),
                value: json!({
                    "type": "image",
                    "source": url_source("https://example.test/ignored-foreign.png")
                }),
            },
            ProviderContentBlock {
                provider: "anthropic".into(),
                value: json!({
                    "type": "thinking",
                    "thinking": "ignored-thinking",
                    "signature": "sig"
                }),
            },
            ProviderContentBlock {
                provider: "anthropic".into(),
                value: json!({ "type": "text", "text": "ignored-text-block" }),
            },
        ]
    }

    #[test]
    fn build_request_parts_ignores_non_image_tool_blocks_and_stays_byte_identical() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content("X", "plain result", ignored_tool_blocks()),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);
        let serialized = serialized_request(&request);

        assert_eq!(serialized, PLAIN_TOOL_RESULT_REQUEST);
        assert!(!serialized.contains("ignored-"));
    }

    #[test]
    fn build_request_parts_ignores_non_image_tool_blocks_alongside_images() {
        let mut blocks = ignored_tool_blocks();
        blocks.insert(
            1,
            anthropic_image_block(url_source("https://example.test/kept.png")),
        );
        blocks.push(anthropic_image_block(base64_source("kept-last")));
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content("X", "plain result", blocks),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(request.messages.len(), 2);
        assert_eq!(
            serde_json::to_value(&request).expect("request should serialize to JSON"),
            json!({
                "model": "claude-test",
                "max_tokens": 1024,
                "messages": [
                    {
                        "role": "assistant",
                        "content": [
                            { "type": "text", "text": "use tool" },
                            {
                                "type": "tool_use",
                                "id": "X",
                                "name": "tool_X",
                                "input": { "id": "X" }
                            }
                        ]
                    },
                    {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": "X",
                            "content": [
                                { "type": "text", "text": "plain result" },
                                { "type": "image", "source": url_source("https://example.test/kept.png") },
                                { "type": "image", "source": base64_source("kept-last") }
                            ]
                        }]
                    }
                ]
            })
        );
    }

    /// The adapter passes `source` through; it does not require one. A block
    /// with no `source` key is still forwarded, with a null source.
    #[test]
    fn build_request_parts_forwards_an_image_block_that_has_no_source() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content(
                "X",
                "plain result",
                vec![ProviderContentBlock {
                    provider: "anthropic".into(),
                    value: json!({ "type": "image" }),
                }],
            ),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(
            api_message_json(&request.messages[1]),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "X",
                    "content": [
                        { "type": "text", "text": "plain result" },
                        { "type": "image", "source": null }
                    ]
                }]
            })
        );
    }

    /// Which source shapes Anthropic accepts is the host's contract, not the
    /// adapter's: a scalar and an array both go out as they came in.
    #[test]
    fn build_request_parts_forwards_a_source_that_is_not_an_object() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content(
                "X",
                "plain result",
                vec![
                    anthropic_image_block(json!("not-an-object")),
                    anthropic_image_block(json!([1, 2])),
                ],
            ),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(
            api_message_json(&request.messages[1]),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "X",
                    "content": [
                        { "type": "text", "text": "plain result" },
                        { "type": "image", "source": "not-an-object" },
                        { "type": "image", "source": [1, 2] }
                    ]
                }]
            })
        );
    }

    /// A block whose `value` is not an object has no `type` to read, so it is
    /// ignored like any other non-image block rather than emitted or panicked
    /// on.
    #[test]
    fn build_request_parts_ignores_an_anthropic_block_whose_value_is_not_an_object() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content(
                "X",
                "plain result",
                vec![
                    ProviderContentBlock {
                        provider: "anthropic".into(),
                        value: json!("ignored-scalar-value"),
                    },
                    ProviderContentBlock {
                        provider: "anthropic".into(),
                        value: json!(7),
                    },
                    ProviderContentBlock {
                        provider: "anthropic".into(),
                        value: json!(["ignored-array-value"]),
                    },
                ],
            ),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(serialized_request(&request), PLAIN_TOOL_RESULT_REQUEST);
    }

    /// An error result is carried as an `ERROR: ` prefix on the text (the wire
    /// `is_error` stays off, which this spec does not change). The prefixed
    /// text still leads the block array.
    #[test]
    fn build_request_parts_keeps_error_prefixed_text_ahead_of_the_images() {
        let messages = vec![
            assistant("use tool", &["X"]),
            tool_with_provider_content(
                "X",
                "ERROR: tool blew up",
                vec![anthropic_image_block(base64_source("after-the-error"))],
            ),
        ];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(
            api_message_json(&request.messages[1]),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "X",
                    "content": [
                        { "type": "text", "text": "ERROR: tool blew up" },
                        { "type": "image", "source": base64_source("after-the-error") }
                    ]
                }]
            })
        );
    }

    /// A tool message with no `tool_call_id` is an orphan. It produces no
    /// request message, and its images reach no other message either.
    #[test]
    fn build_request_parts_emits_nothing_for_an_orphan_tool_message_with_images() {
        let mut orphan = tool_with_provider_content(
            "X",
            "plain result",
            vec![anthropic_image_block(base64_source("orphan-image"))],
        );
        orphan.tool_call_id = None;
        let messages = vec![assistant("use tool", &["X"]), orphan];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(
            serde_json::to_value(&request).expect("request should serialize to JSON"),
            json!({
                "model": "claude-test",
                "max_tokens": 1024,
                "messages": [{
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "use tool" },
                        {
                            "type": "tool_use",
                            "id": "X",
                            "name": "tool_X",
                            "input": { "id": "X" }
                        }
                    ]
                }]
            })
        );
    }

    #[test]
    fn build_request_parts_does_not_emit_assistant_image_blocks() {
        let mut message = assistant("assistant text", &[]);
        message.provider_content = vec![anthropic_image_block(base64_source("assistant-image"))];
        let messages = vec![message];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);
        let serialized = serialized_request(&request);

        assert!(!serialized.contains("assistant-image"));
        assert_eq!(serialized, ASSISTANT_TEXT_ONLY_REQUEST);
    }

    /// Dropping the assistant image must not be done by dropping the assistant
    /// branch's provider blocks wholesale: a `thinking` block on the same
    /// message still has to reach the request, in its existing position.
    #[test]
    fn build_request_parts_keeps_assistant_thinking_while_dropping_an_image() {
        let mut message = assistant("assistant text", &[]);
        message.provider_content = vec![
            ProviderContentBlock {
                provider: "anthropic".into(),
                value: json!({
                    "type": "thinking",
                    "thinking": "assistant thinking",
                    "signature": "sig"
                }),
            },
            anthropic_image_block(base64_source("assistant-image")),
        ];
        let messages = vec![message];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(
            serde_json::to_value(&request).expect("request should serialize to JSON"),
            json!({
                "model": "claude-test",
                "max_tokens": 1024,
                "messages": [{
                    "role": "assistant",
                    "content": [
                        {
                            "type": "thinking",
                            "thinking": "assistant thinking",
                            "signature": "sig"
                        },
                        { "type": "text", "text": "assistant text" }
                    ]
                }]
            })
        );
    }

    /// An assistant turn with every tool call stripped (non-tool_use finish
    /// reason, an incomplete block, or unparseable input) and no text is
    /// journal/replay evidence, not a wire message. Anthropic rejects an
    /// empty assistant `content`, so it must never reach the next request —
    /// this is the BLOCKER the live incident's follow-up request would have
    /// hit.
    #[test]
    fn build_request_parts_omits_an_emptied_assistant_message() {
        let emptied = assistant("", &[]);
        let messages = vec![user("do it"), emptied, user("try again")];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(request.messages.len(), 2, "{request:?}");
        assert!(
            request
                .messages
                .iter()
                .all(|message| message.role != "assistant"),
            "an emptied assistant turn must not be encoded onto the wire: {request:?}"
        );
    }

    /// The emptiness check must run *after* filtering provider_content into
    /// supported Anthropic wire blocks, not before: a message with no text
    /// and no tool_calls but a non-empty `provider_content` that is entirely
    /// unsupported (here, an assistant image, which `anthropic_provider_blocks`
    /// never forwards) still has nothing left to send and must be omitted —
    /// not fall through to `{"role":"assistant","content":""}`.
    #[test]
    fn build_request_parts_omits_an_emptied_assistant_message_whose_only_provider_content_is_unsupported()
     {
        let mut emptied = assistant("", &[]);
        emptied.provider_content = vec![anthropic_image_block(base64_source("orphaned"))];
        let messages = vec![user("do it"), emptied, user("try again")];

        let request = build_request_parts(&messages, &[], "claude-test", 1024);

        assert_eq!(request.messages.len(), 2, "{request:?}");
        assert!(
            request
                .messages
                .iter()
                .all(|message| message.role != "assistant"),
            "an assistant turn with only an unsupported provider block must not be \
             encoded onto the wire: {request:?}"
        );
    }
}
