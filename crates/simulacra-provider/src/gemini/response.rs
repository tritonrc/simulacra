use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Value, json};
use simulacra_types::{
    FinishReason, Message, ProviderError, ProviderResponse, Role, TokenUsage, ToolCallMessage,
};

use super::PROVIDER;
use crate::native::{history, malformed};

#[derive(Deserialize)]
pub(super) struct Interaction {
    #[serde(default, deserialize_with = "interaction_id")]
    pub id: Option<String>,
    pub model: Option<String>,
    status: String,
    pub steps: Option<Vec<Step>>,
    pub usage: Option<Usage>,
    #[serde(default)]
    errors: Vec<Diagnostic>,
}

// Serde supplies None for an absent field and validates every present value.
pub(super) fn interaction_id<'de, D: serde::Deserializer<'de>>(
    data: D,
) -> Result<Option<String>, D::Error> {
    let id = String::deserialize(data)?;
    if id.trim().is_empty() {
        return Err(serde::de::Error::custom("blank interaction ID"));
    }
    Ok(Some(id))
}

impl Interaction {
    pub fn complete(&self) -> bool {
        self.errors.is_empty() && matches!(self.status.as_str(), "completed" | "requires_action")
    }

    pub fn cutoff(&self) -> bool {
        self.errors.is_empty() && self.status == "incomplete"
    }
}

#[derive(Deserialize)]
struct Diagnostic {
    code: String,
}

fn code_component(code: &str) -> &str {
    code.rsplit(['/', ':']).next().unwrap_or_default()
}

// Upstream messages and even unknown codes may contain request data.
pub(super) fn diagnostic(code: Option<&str>) -> ProviderError {
    let code = code_component(code.unwrap_or_default());
    if code.eq_ignore_ascii_case("rate_limit_exceeded")
        || code.eq_ignore_ascii_case("resource_exhausted")
    {
        ProviderError::RateLimit {
            retry_after_ms: None,
        }
    } else if code.eq_ignore_ascii_case("unavailable") || code.eq_ignore_ascii_case("internal") {
        ProviderError::ServerError("Gemini service failed".into())
    } else if code.eq_ignore_ascii_case("invalid_argument") {
        ProviderError::BadRequest("Gemini rejected the request".into())
    } else if code.eq_ignore_ascii_case("unauthenticated")
        || code.eq_ignore_ascii_case("permission_denied")
    {
        ProviderError::AuthError("Gemini denied access".into())
    } else {
        ProviderError::Other("Gemini did not complete the interaction".into())
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Usage {
    total_input_tokens: Option<u64>,
    total_cached_tokens: u64,
    total_output_tokens: Option<u64>,
    total_thought_tokens: u64,
}

impl Usage {
    fn normalize(self, reason: &FinishReason) -> Result<TokenUsage, ProviderError> {
        // Interim snapshots may be partial. Only refusals can end without totals.
        let (input_tokens, visible_tokens) =
            match (self.total_input_tokens, self.total_output_tokens) {
                (Some(input), Some(output)) => (input, output),
                (input, output) if *reason == FinishReason::Refusal => {
                    (input.unwrap_or_default(), output.unwrap_or_default())
                }
                _ => return Err(malformed()),
            };
        // Cached input is part of the prompt. Thoughts are in addition
        // to visible output. Reject counters which cannot form a total.
        let output_tokens = visible_tokens
            .checked_add(self.total_thought_tokens)
            .ok_or_else(malformed)?;
        if self.total_cached_tokens > input_tokens
            || input_tokens.checked_add(output_tokens).is_none()
        {
            return Err(malformed());
        }
        Ok(TokenUsage {
            input_tokens,
            cache_read_input_tokens: self.total_cached_tokens,
            cache_write_input_tokens: 0,
            output_tokens,
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Step {
    Thought {
        signature: Option<String>,
        #[serde(default)]
        summary: Vec<Value>,
    },
    ModelOutput {
        #[serde(default, deserialize_with = "model_text")]
        content: String,
    },
    FunctionCall {
        id: String,
        name: String,
        arguments: Option<Value>,
    },
}

fn model_text<'de, D: serde::Deserializer<'de>>(data: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Part {
        Text { text: String },
    }

    Ok(Vec::<Part>::deserialize(data)?
        .into_iter()
        .map(|Part::Text { text }| text)
        .collect())
}

pub(super) fn finish(interaction: Interaction) -> Result<ProviderResponse, ProviderError> {
    let complete = interaction.complete();
    let blocked = interaction.errors.iter().any(|e| {
        let code = code_component(&e.code);
        code.eq_ignore_ascii_case("safety") || code.eq_ignore_ascii_case("safety_blocked")
    });
    let status = interaction.status.as_str();
    let mut finish_reason = match status {
        "failed" | "incomplete" | "completed" if blocked => FinishReason::Refusal,
        _ if complete => FinishReason::EndTurn,
        _ if interaction.cutoff() => FinishReason::MaxTokens,
        "failed" => {
            return Err(diagnostic(
                interaction.errors.first().map(|e| e.code.as_str()),
            ));
        }
        _ => return Err(diagnostic(None)),
    };

    let model = interaction
        .model
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(malformed)?;
    let usage = interaction
        .usage
        .unwrap_or_default()
        .normalize(&finish_reason)?;
    let mut message = Message {
        role: Role::Assistant,
        content: String::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_content: Vec::new(),
    };
    let mut ids = HashSet::new();
    for step in interaction.steps.unwrap_or_default() {
        if blocked {
            break;
        }
        match step {
            Step::ModelOutput { content } => {
                history::text(&mut message, PROVIDER, &content, None);
            }
            // Neither a partial call nor its continuation metadata can be replayed.
            _ if !complete => {}
            Step::Thought { signature, summary } => {
                let mut thought = json!({"type":"thought"});
                if let Some(signature) = signature {
                    thought["signature"] = signature.into();
                }
                if !summary.is_empty() {
                    thought["summary"] = Value::Array(summary);
                }
                history::private(&mut message, PROVIDER, thought);
            }
            Step::FunctionCall {
                id,
                name,
                arguments,
            } => {
                if id.trim().is_empty() || name.trim().is_empty() || !ids.insert(id.clone()) {
                    return Err(malformed());
                }
                let arguments = arguments.filter(Value::is_object).ok_or_else(malformed)?;
                history::call(
                    &mut message,
                    PROVIDER,
                    ToolCallMessage {
                        id,
                        name,
                        arguments,
                    },
                );
                finish_reason = FinishReason::ToolUse;
            }
        }
    }
    let no_output = message.content.is_empty()
        && !message
            .provider_content
            .iter()
            .any(|block| block.value["type"] == "thought");
    if finish_reason == FinishReason::EndTurn && (status == "requires_action" || no_output) {
        return Err(malformed());
    }
    Ok(ProviderResponse {
        message,
        model,
        provider_response_id: interaction.id,
        finish_reason,
        token_usage: usage,
    })
}
