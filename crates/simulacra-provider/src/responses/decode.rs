use std::collections::HashSet;

use serde_json::Value;
use simulacra_types::{FinishReason, Message, Role, TokenUsage, ToolCallMessage};

use super::{PROVIDER, ProviderError, ProviderResponse, malformed, required};
use crate::native::history;
use crate::openai_quota::is_hard_quota_code;

pub(super) fn failure(error: &Value) -> ProviderError {
    // Classify by machine-readable code. Never return or log upstream text.
    let error = error.get("error").filter(|e| !e.is_null()).unwrap_or(error);
    let code = error["code"].as_str();
    if code.is_some_and(is_hard_quota_code) {
        return ProviderError::UsageLimit;
    }
    [code, error["type"].as_str()]
        .into_iter()
        .flatten()
        .find_map(known_failure)
        .unwrap_or_else(|| {
            ProviderError::Other("provider response failed; check model configuration".into())
        })
}

fn known_failure(code: &str) -> Option<ProviderError> {
    Some(match code {
        "server_is_overloaded" | "overloaded" | "service_unavailable_error" => {
            ProviderError::Overloaded("provider overloaded, try again later".into())
        }
        "server_error" | "internal_error" => {
            ProviderError::ServerError("provider failed to generate a response".into())
        }
        "rate_limit_exceeded" | "slow_down" | "rate_limit_error" => ProviderError::RateLimit {
            retry_after_ms: None,
        },
        "invalid_api_key" | "invalid_authentication" => {
            ProviderError::AuthError("check the provider key".into())
        }
        "invalid_request_error" | "invalid_prompt" | "context_length_exceeded" => {
            ProviderError::BadRequest(
                "provider rejected the request; check the prompt and tools".into(),
            )
        }
        _ => return None,
    })
}

pub(super) fn response(value: Value) -> Result<ProviderResponse, ProviderError> {
    let mut finish = match required(&value["status"])? {
        "completed" if value["incomplete_details"].is_null() => FinishReason::EndTurn,
        "incomplete" => match required(&value["incomplete_details"]["reason"])? {
            "max_output_tokens" => FinishReason::MaxTokens,
            "content_filter" => FinishReason::Refusal,
            _ => return Err(malformed()),
        },
        "failed" => return Err(failure(&value["error"])),
        _ => return Err(malformed()),
    };
    if !value["error"].is_null() {
        return Err(failure(&value["error"]));
    }

    let mut msg = Message {
        role: Role::Assistant,
        content: String::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_content: Vec::new(),
    };
    // Only attach reasoning once its original text or call survives decoding.
    let mut reasoning = Vec::new();
    let mut ids = HashSet::new();
    let complete = finish == FinishReason::EndTurn;
    for item in value["output"].as_array().ok_or_else(malformed)? {
        if complete
            && item
                .get("status")
                .is_some_and(|status| !status.is_null() && status != "completed")
        {
            return Err(malformed());
        }
        match required(&item["type"])? {
            "reasoning" => {
                if item["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                {
                    reasoning.push(item);
                }
            }
            "message" => {
                if item["role"] != "assistant" {
                    return Err(malformed());
                }
                for part in item["content"].as_array().ok_or_else(malformed)? {
                    match required(&part["type"])? {
                        "output_text" => {
                            let text = part["text"].as_str().ok_or_else(malformed)?;
                            if !text.is_empty() {
                                attach_reasoning(&mut msg, &mut reasoning);
                                history::text(&mut msg, PROVIDER, text, item["phase"].as_str());
                            }
                        }
                        "refusal" => {
                            reasoning.clear();
                            finish = FinishReason::Refusal;
                        }
                        _ => return Err(malformed()),
                    }
                }
            }
            "function_call" => {
                // An incomplete call can end in the middle of a JSON token.
                if complete && finish != FinishReason::Refusal {
                    let id = required(&item["call_id"])?;
                    if !ids.insert(id) {
                        return Err(malformed());
                    }
                    let arguments: Value = serde_json::from_str(required(&item["arguments"])?)
                        .map_err(|_| malformed())?;
                    if !arguments.is_object() {
                        return Err(malformed());
                    }
                    attach_reasoning(&mut msg, &mut reasoning);
                    history::call(
                        &mut msg,
                        PROVIDER,
                        ToolCallMessage {
                            id: id.to_owned(),
                            name: required(&item["name"])?.to_owned(),
                            arguments,
                        },
                    );
                } else {
                    reasoning.clear();
                }
            }
            _ => return Err(malformed()),
        }
    }
    if finish == FinishReason::Refusal {
        msg.tool_calls.clear();
    } else if !msg.tool_calls.is_empty() {
        finish = FinishReason::ToolUse;
    }

    Ok(ProviderResponse {
        message: msg,
        token_usage: usage(&value["usage"])?,
        finish_reason: finish,
        provider_response_id: Some(required(&value["id"])?.to_owned()),
        model: required(&value["model"])?.to_owned(),
    })
}

fn attach_reasoning(msg: &mut Message, pending: &mut Vec<&Value>) {
    for item in pending.drain(..) {
        history::private(msg, PROVIDER, item.clone());
    }
}

fn usage(usage: &Value) -> Result<TokenUsage, ProviderError> {
    let input_tokens = usage["input_tokens"].as_u64().ok_or_else(malformed)?;
    let details = &usage["input_tokens_details"];
    if !details.is_null() && !details.is_object() {
        return Err(malformed());
    }
    let cache_count = |field: &str| match &details[field] {
        Value::Null => Ok(0),
        count => count.as_u64().ok_or_else(malformed),
    };
    let cache_read_input_tokens = cache_count("cached_tokens")?;
    let cache_write_input_tokens = cache_count("cache_write_tokens")?;
    if cache_read_input_tokens
        .checked_add(cache_write_input_tokens)
        .ok_or_else(malformed)?
        > input_tokens
    {
        return Err(malformed());
    }
    Ok(TokenUsage {
        input_tokens,
        // Reasoning tokens are already included in output_tokens.
        output_tokens: usage["output_tokens"].as_u64().ok_or_else(malformed)?,
        cache_read_input_tokens,
        cache_write_input_tokens,
    })
}
