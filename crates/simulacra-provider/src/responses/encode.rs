use serde_json::{Value, json};
use simulacra_types::{Message, Role};

use super::{PROVIDER, ProviderError, Request, malformed, required};
use crate::native::{
    history::{self, Part},
    image_sources, inline_image,
};

pub(super) fn request(req: Request<'_>) -> Result<Value, ProviderError> {
    let mut input: Vec<Value> = Vec::new();
    let explicit = super::capabilities(req.model).explicit_cache_breakpoints;
    for msg in req.messages {
        if explicit
            && crate::cache_boundary::before(msg)
            && let Some(previous) = input.last_mut()
            && matches!(previous["role"].as_str(), Some("system" | "user"))
        {
            mark_text(&mut previous["content"]);
        }
        match msg.role {
            Role::System | Role::User => {
                input.push(json!({"role":msg.role,"content":msg.content}));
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
    let mut content = Value::from(text);
    if explicit {
        mark_text(&mut content);
    }
    content
}

fn mark_text(content: &mut Value) {
    if content.as_str().is_some_and(|text| !text.is_empty()) {
        let mut part = json!({"type":"input_text", "prompt_cache_breakpoint":{"mode":"explicit"}});
        part["text"] = content.take();
        *content = Value::Array(vec![part]);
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
