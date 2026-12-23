//! One chat-completions message in the request body.

use simulacra_types::{Message, Role};

pub(super) fn message(msg: &Message) -> serde_json::Value {
    let mut m = serde_json::json!({
        "role": match msg.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        },
        "content": msg.content,
    });
    if !msg.tool_calls.is_empty() {
        let tool_calls: Vec<serde_json::Value> = msg
            .tool_calls
            .iter()
            .map(|tc| {
                serde_json::json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments.to_string(),
                    }
                })
            })
            .collect();
        m["tool_calls"] = serde_json::Value::Array(tool_calls);
    }
    if let Some(ref tool_call_id) = msg.tool_call_id {
        m["tool_call_id"] = serde_json::Value::String(tool_call_id.clone());
    }
    m
}

/// End the request with its hint (S074). OpenAI's own models take a developer
/// message anywhere, and it is never a cache boundary. Other models behind a
/// compatible gateway may reject one that is not first, or have it moved to
/// the front, so they get user text. Some of their chat templates also reject
/// two user messages in a row, so that text joins a user message it follows.
pub(super) fn push_request_hint(messages: &mut Vec<serde_json::Value>, hint: &str, model: &str) {
    if is_openai_model(model) {
        messages.push(serde_json::json!({ "role": "developer", "content": hint }));
        return;
    }
    let text = crate::request_hints::as_user_text(hint);
    let Some(last) = messages.last_mut().filter(|m| m["role"] == "user") else {
        messages.push(serde_json::json!({ "role": "user", "content": text }));
        return;
    };
    let content = &mut last["content"];
    if let Some(parts) = content.as_array_mut() {
        parts.push(serde_json::json!({ "type": "text", "text": text }));
    } else {
        *content = format!("{}\n\n{text}", content.as_str().unwrap_or_default()).into();
    }
}

/// Gateways prefix the model id with a provider, as in `openai/gpt-6`.
fn is_openai_model(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    // gpt-oss is open-weight and served by other backends.
    let gpt = id.starts_with("gpt-") && !id.starts_with("gpt-oss");
    let o_series = id
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    gpt || o_series
}
