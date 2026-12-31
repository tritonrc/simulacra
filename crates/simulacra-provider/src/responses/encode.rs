use serde_json::{Value, json};
use simulacra_types::{Message, Role};

use super::{PROVIDER, ProviderError, Request, malformed, required};
use crate::native::{
    history::{self, Part},
    image_sources, inline_image,
};

pub(super) fn request(req: Request<'_>) -> Result<Value, ProviderError> {
    let mut input = Vec::new();
    let explicit = super::capabilities(req.model).explicit_cache_breakpoints;
    let mut messages = req.messages.iter().peekable();
    while let Some(msg) = messages.next() {
        match msg.role {
            Role::System | Role::User => {
                let mark = explicit
                    && messages
                        .peek()
                        .is_some_and(|next| crate::cache_boundary::before(next));
                input.push(json!({"role":msg.role,"content":text_part(&msg.content, mark)}));
            }
            Role::Assistant => assistant(msg, &mut input, explicit),
            Role::Tool => {
                let id = msg.tool_call_id.as_deref().ok_or_else(malformed)?;
                input.push(json!({
                    "type":"function_call_output", "call_id":id, "output":tool_output(msg, explicit)
                }));
            }
        }
    }
    if let Some(hint) = req.hint {
        input.push(json!({"role":"system", "content":hint}));
    }

    let mut body = json!({"include":["reasoning.encrypted_content"]});
    body["input"] = Value::Array(input);
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type":"function", "name":req.names.wire(&tool.name), "description":tool.description,
                    "parameters":tool.input_schema, "strict":false
                })
            })
            .collect();
    }
    if let Some(tool) = req.forced {
        body["tool_choice"] = json!({"type":"function", "name":tool});
    }
    if let Some(cap) = req.max_output_tokens {
        body["max_output_tokens"] = Value::from(cap);
    }
    Ok(body)
}

fn text_part(text: &str, explicit: bool) -> Value {
    if explicit && !text.is_empty() {
        json!([{"type":"input_text", "text":text, "prompt_cache_breakpoint":{"mode":"explicit"}}])
    } else {
        Value::from(text)
    }
}

fn assistant(msg: &Message, input: &mut Vec<Value>, explicit: bool) {
    // Reasoning belongs to the next original output. If that item was
    // removed, no later text or parallel call may inherit its reasoning.
    let mut reasoning = Vec::new();
    for part in history::parts(msg, PROVIDER) {
        let item = match part {
            Part::Private(value) => {
                if value["type"] == "reasoning" {
                    reasoning.push(value);
                }
                continue;
            }
            Part::Removed => {
                reasoning.clear();
                continue;
            }
            Part::Text(text, phase) => {
                let mut item = json!({"role":"assistant", "content":text_part(text, explicit)});
                if let Some(phase @ ("commentary" | "final_answer")) = phase {
                    item["phase"] = Value::from(phase);
                }
                item
            }
            Part::Call(call) => json!({
                "type":"function_call", "call_id":call.id, "name":call.name,
                "arguments":call.arguments.to_string()
            }),
        };
        input.extend(reasoning.drain(..).cloned());
        input.push(item);
    }
}

fn tool_output(msg: &Message, explicit: bool) -> Value {
    let mut images = image_sources(msg).peekable();
    if images.peek().is_none() {
        return text_part(&msg.content, explicit);
    }
    let mut parts = vec![json!({"type":"input_text", "text":msg.content})];
    parts.extend(images.map(image_part));
    Value::Array(parts)
}

fn image_part(source: &Value) -> Value {
    if let Some((mime, data)) = inline_image(source) {
        return json!({
            "type":"input_image", "image_url":format!("data:{mime};base64,{data}"), "detail":"high"
        });
    }
    if source["type"] == "url"
        && let Ok(url) = required(&source["url"])
    {
        return json!({"type":"input_image", "image_url":url, "detail":"high"});
    }
    tracing::warn!("tool-result image has a source this provider cannot send");
    json!({"type":"input_text","text":"[An image returned by the tool is unavailable on this provider.]"})
}
