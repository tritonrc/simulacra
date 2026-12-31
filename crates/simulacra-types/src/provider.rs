use crate::{Message, ResourceBudget, TokenUsage, ToolDefinition};
use serde::{Deserialize, Serialize};

/// Response from an LLM provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderResponse {
    pub message: Message,
    pub token_usage: TokenUsage,
    pub finish_reason: FinishReason,
    pub provider_response_id: Option<String>,
    pub model: String,
}

/// Why the provider stopped generating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    /// The provider's safety classifier refused to continue
    /// (Anthropic `stop_reason: "refusal"`).
    Refusal,
    /// An unrecognized or missing stop reason. Carries the raw provider
    /// value (or `"missing"`) instead of silently coercing to `EndTurn`.
    Other(String),
}

impl FinishReason {
    /// A bounded label for logs and spans. An `Other` value may contain
    /// private data, so only exact public codes can appear in diagnostics.
    pub fn telemetry_label(&self) -> &'static str {
        const PUBLIC_CODES: [&str; 4] = [
            "pause_turn",
            "model_context_window_exceeded",
            "function_call",
            "missing",
        ];
        match self {
            FinishReason::EndTurn => "end_turn",
            FinishReason::ToolUse => "tool_use",
            FinishReason::MaxTokens => "max_tokens",
            FinishReason::StopSequence => "stop_sequence",
            FinishReason::Refusal => "refusal",
            FinishReason::Other(raw) => PUBLIC_CODES
                .into_iter()
                .find(|&code| code == raw.as_str())
                .unwrap_or("other"),
        }
    }

    /// The provider-facing string, including the full value carried by
    /// `Other`. Use [`Self::telemetry_label`] for logs and spans.
    pub fn as_raw(&self) -> &str {
        match self {
            FinishReason::Other(raw) => raw,
            _ => self.telemetry_label(),
        }
    }
}

/// Incremental provider events emitted while a streaming response is assembled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderStreamEvent {
    /// Assistant-visible text delta.
    TextDelta { text: String },
    /// Provider streamed part of a tool-call argument payload.
    ToolCallDelta {
        index: u64,
        tool_call_id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    /// Provider started an extended thinking block.
    ThinkingStart,
    /// Provider emitted an extended thinking delta.
    ThinkingDelta { text: String },
    /// Provider ended the current extended thinking block.
    ThinkingEnd,
}

/// Non-blocking sink for provider streaming events.
pub trait ProviderStreamSink: Send + Sync + 'static {
    fn emit(&self, event: ProviderStreamEvent);
}

/// Errors from provider operations.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("rate limited: retry after {retry_after_ms:?}ms")]
    RateLimit { retry_after_ms: Option<u64> },
    /// The provider identified a hard account limit. Backoff will not fix it.
    #[error("Provider usage limit reached. Check the account quota.")]
    UsageLimit,
    #[error("authentication error: {0}")]
    AuthError(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("server error: {0}")]
    ServerError(String),
    #[error("overloaded: {0}")]
    Overloaded(String),
    /// Transient network-level failure while connecting, sending, or waiting
    /// for response headers. No HTTP status was observed, so the provider may
    /// or may not have processed the request.
    #[error("transport failure: {0}")]
    Transport(String),
    #[error("budget exhausted: {0}")]
    BudgetExhausted(#[from] crate::BudgetExhausted),
    /// A streamed tool_use block's accumulated `input_json_delta` text did
    /// not parse as JSON. Never carries the raw (possibly sensitive)
    /// argument text, only its length.
    #[error("tool '{tool_name}' sent unparseable input ({raw_len} bytes)")]
    MalformedToolInput { tool_name: String, raw_len: usize },
    /// A decoded reply requested an unoffered tool. Keep only its verified usage.
    #[error("other: provider returned a function not offered in this request")]
    UnofferedTool { usage: TokenUsage },
    #[error("other: {0}")]
    Other(String),
}

impl ProviderError {
    /// Verified token counts from a complete reply rejected by the adapter.
    pub fn rejected_usage(&self) -> Option<&TokenUsage> {
        match self {
            Self::UnofferedTool { usage } => Some(usage),
            _ => None,
        }
    }

    /// Classify an HTTP status code and message into a typed error.
    pub fn classify(status: u16, message: impl Into<String>) -> Self {
        let msg = message.into();
        match status {
            401 | 403 => Self::AuthError(msg),
            400 => Self::BadRequest(msg),
            429 => Self::RateLimit {
                retry_after_ms: None,
            },
            529 => Self::Overloaded(msg),
            500..=599 => Self::ServerError(msg),
            _ => Self::Other(format!("HTTP {status}: {msg}")),
        }
    }

    /// Whether this error is transient and the request should be retried.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimit { .. }
                | Self::ServerError(_)
                | Self::Overloaded(_)
                | Self::Transport(_)
        )
    }
}

/// Why the agent loop terminated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitReason {
    /// Model produced final text (no tool calls).
    Complete,
    /// Turn limit reached.
    MaxTurns,
    /// Budget exhausted (tokens, cost, or sub-agents).
    BudgetExhausted,
    /// Guardrail halted execution.
    GuardrailTripped(String),
    /// Awaiting human approval for a tool call.
    AwaitingApproval,
    /// Cancelled by supervisor or user.
    Cancelled,
    /// Governance hook killed execution (S026).
    PolicyKill { hook: String, reason: String },
    /// The model refused to continue (`FinishReason::Refusal`). The loop
    /// ended cleanly; this is distinct from `Complete` so an embedding app
    /// can show a refusal differently from an ordinary finished turn.
    Refusal,
    /// Unrecoverable error.
    Error(String),
}

/// Model policy available to the runtime without inspecting a provider's wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderProfile {
    pub provider_name: &'static str,
    /// Compaction target in estimated tokens, after reserving response headroom.
    pub context_token_limit: Option<u64>,
    /// Cost of one image in the context estimate. None keeps the strategy default.
    pub image_tokens: Option<u64>,
    /// Per-request output cap before applying the remaining run budget.
    pub max_output_tokens: Option<u32>,
}

/// LLM provider trait. Object-safe.
pub trait Provider: Send + Sync + 'static {
    fn chat<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
    >;

    /// Existing custom providers can rely on the runtime's defaults.
    fn profile(&self) -> Option<ProviderProfile> {
        None
    }

    /// Ask for a specific tool. A host must still verify the returned call.
    fn chat_forcing_tool<'a>(
        &'a self,
        _messages: &'a [Message],
        _tools: &'a [ToolDefinition],
        _budget: &'a mut ResourceBudget,
        _tool_name: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
    > {
        Box::pin(async {
            Err(ProviderError::Other(
                "forced tool calls are unsupported by this provider".into(),
            ))
        })
    }

    fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
        None
    }
}

/// Optional streaming companion contract for providers that can emit deltas.
///
/// Implementations must still return one final assembled `ProviderResponse`.
pub trait StreamingProvider: Provider {
    fn chat_stream<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        sink: &'a dyn ProviderStreamSink,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
    >;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NonStreamingDummyProvider;

    impl Provider for NonStreamingDummyProvider {
        fn chat<'a>(
            &'a self,
            _messages: &'a [Message],
            _tools: &'a [ToolDefinition],
            _budget: &'a mut ResourceBudget,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err(ProviderError::Other("not called".into())) })
        }
    }

    struct StreamingDummyProvider;

    impl Provider for StreamingDummyProvider {
        fn chat<'a>(
            &'a self,
            _messages: &'a [Message],
            _tools: &'a [ToolDefinition],
            _budget: &'a mut ResourceBudget,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err(ProviderError::Other("not called".into())) })
        }

        fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
            Some(self)
        }
    }

    impl StreamingProvider for StreamingDummyProvider {
        fn chat_stream<'a>(
            &'a self,
            _messages: &'a [Message],
            _tools: &'a [ToolDefinition],
            _budget: &'a mut ResourceBudget,
            _sink: &'a dyn ProviderStreamSink,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err(ProviderError::Other("not called".into())) })
        }
    }

    #[test]
    fn streaming_provider_contract_is_object_safe_and_optional() {
        let provider: Box<dyn Provider> = Box::new(NonStreamingDummyProvider);
        assert!(provider.as_streaming().is_none());

        let streaming_provider: Box<dyn Provider> = Box::new(StreamingDummyProvider);
        let streaming: &dyn StreamingProvider = streaming_provider
            .as_streaming()
            .expect("streaming providers expose the companion trait");
        let _object_safe: &dyn Provider = streaming;
    }
}
