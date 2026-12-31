//! Stateless Interactions history. The agent's current messages are the
//! source of truth, including any calls or text the host has removed.

use std::collections::HashMap;

use serde_json::{Value, json};
use simulacra_types::{Message, ProviderError, Role};

use crate::native::{
    Request,
    history::{self, Part},
    image_sources, inline_image, malformed,
};
use crate::request_hints::as_user_text;

use super::PROVIDER;

pub(super) fn encode(req: Request<'_>) -> Result<Value, ProviderError> {
    let leading = req
        .messages
        .iter()
        .take_while(|m| m.role == Role::System)
        .count();
    let mut body = json!({});
    if leading > 0 {
        let instructions = req.messages[..leading]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        body["system_instruction"] = Value::String(instructions);
    }
    body["input"] = input(&req.messages[leading..], req.hint)?;
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function", "name": req.names.wire(&tool.name),
                        "description": tool.description, "parameters": tool.input_schema
                    })
                })
                .collect(),
        );
    }
    if let Some(name) = req.forced {
        body["generation_config"]["tool_choice"] =
            json!({"allowed_tools": {"mode": "any", "tools": [name]}});
    }
    if let Some(limit) = req.max_output_tokens {
        body["generation_config"]["max_output_tokens"] = limit.into();
    }
    Ok(body)
}

fn input(messages: &[Message], hint: Option<&str>) -> Result<Value, ProviderError> {
    let mut steps = Vec::with_capacity(messages.len());
    let mut names = HashMap::new();
    for message in messages {
        match message.role {
            Role::User => steps.push(text_step("user_input", &message.content)),
            Role::System => steps.push(text_step(
                "user_input",
                &format!(
                    "[Persistent guidance from the agent runtime]\n{}",
                    message.content
                ),
            )),
            Role::Assistant => {
                names.clear();
                for part in history::parts(message, PROVIDER) {
                    match part {
                        Part::Text(text, _phase) => steps.push(text_step("model_output", text)),
                        Part::Call(call) => {
                            if names.insert(call.id.as_str(), call.name.as_str()).is_some() {
                                return Err(malformed());
                            }
                            steps.push(json!({
                                "type": "function_call", "id": call.id,
                                "name": call.name, "arguments": call.arguments
                            }));
                        }
                        Part::Private(step) if step["type"] == "thought" => {
                            let mut thought = json!({"type":"thought"});
                            if let Some(signature) = step["signature"].as_str() {
                                thought["signature"] = signature.into();
                            }
                            if step["summary"].is_array() {
                                thought["summary"] = step["summary"].clone();
                            }
                            steps.push(thought);
                        }
                        Part::Private(_) | Part::Removed => {}
                    }
                }
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().ok_or_else(malformed)?;
                let name = names.remove(id).ok_or_else(malformed)?;
                let mut result = vec![json!({"type":"text","text":message.content})];
                result.extend(image_sources(message).map(image_part));
                steps.push(json!({
                    "type":"function_result", "name":name, "call_id":id, "result":result
                }));
            }
        }
    }
    if let Some(hint) = hint {
        steps.push(text_step("user_input", &as_user_text(hint)));
    }
    Ok(Value::Array(steps))
}

fn text_step(kind: &str, text: &str) -> Value {
    json!({"type":kind,"content":[{"type":"text","text":text}]})
}

fn image_part(source: &Value) -> Value {
    if let Some((mime, data)) = inline_image(source)
        && matches!(
            mime,
            "image/png" | "image/jpeg" | "image/webp" | "image/heic" | "image/heif" | "image/gif"
        )
        && is_base64(data)
    {
        return json!({"type": "image", "mime_type": mime, "data": data});
    }
    tracing::warn!("tool-result image has a source this provider cannot send");
    json!({"type":"text","text":"[An image returned by the tool is unavailable on this provider.]"})
}

// Check the standard alphabet and optional padding without decoding the image.
fn is_base64(data: &str) -> bool {
    let body = data.trim_end_matches('=');
    let padding = data.len() - body.len();
    !body.is_empty()
        && matches!((body.len() % 4, padding), (0 | 2 | 3, 0) | (2, 2) | (3, 1))
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}
