//! Preserve the interleaving of private steps, assistant text and calls
//! without persisting a second copy of visible content. The current public
//! message is authoritative after compaction or a tool denial.

use std::collections::HashMap;

use serde_json::{Value, json};
use simulacra_types::{Message, ProviderContentBlock, ToolCallMessage};

pub(crate) fn private(message: &mut Message, provider: &str, value: Value) {
    message.provider_content.push(ProviderContentBlock {
        provider: provider.to_owned(),
        value,
    });
}

pub(crate) fn text(message: &mut Message, provider: &str, text: &str, phase: Option<&str>) {
    message.content.push_str(text);
    private(
        message,
        provider,
        json!({
            "type":"text_position", "bytes":text.len(), "phase":phase,
            "fnv1a": fingerprint(text)
        }),
    );
}

// Use a stable checksum to detect edits after hydration. Hex preserves
// all 64 bits across JSON number conversions.
fn fingerprint(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn split_text<'a>(text: &'a str, marker: &Value) -> Option<(&'a str, &'a str)> {
    let len = usize::try_from(marker["bytes"].as_u64()?).ok()?;
    text.split_at_checked(len)
}

fn text_positions_match(message: &Message, provider: &str) -> bool {
    let mut remaining = message.content.as_str();
    for block in &message.provider_content {
        if block.provider != provider || block.value["type"] != "text_position" {
            continue;
        }
        let Some((piece, rest)) = split_text(remaining, &block.value) else {
            return false;
        };
        if block.value["fnv1a"] != fingerprint(piece) {
            return false;
        }
        remaining = rest;
    }
    remaining.is_empty()
}

pub(crate) fn call(message: &mut Message, provider: &str, call: ToolCallMessage) {
    private(
        message,
        provider,
        json!({"type":"call_position", "id":call.id}),
    );
    message.tool_calls.push(call);
}

pub(crate) enum Part<'a> {
    Text(&'a str, Option<&'a str>),
    Call(&'a ToolCallMessage),
    Private(&'a Value),
    // A marker whose visible text or call no longer survives in history.
    Removed,
}

pub(crate) fn parts<'a>(message: &'a Message, provider: &str) -> Vec<Part<'a>> {
    let mut pending: HashMap<_, _> = message
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call))
        .collect();
    let unchanged = text_positions_match(message, provider);
    let mut text = message.content.as_str();
    let mut parts = Vec::new();
    for block in &message.provider_content {
        if block.provider != provider {
            continue;
        }
        let value = &block.value;
        match value["type"].as_str() {
            Some("text_position") if !unchanged => {
                // Clear the reasoning at each stale position. Emit the edited
                // text only at the first one, leaving call positions intact.
                parts.push(Part::Removed);
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text), None));
                }
            }
            Some("text_position") => {
                let (piece, rest) = split_text(text, value).unwrap_or((text, ""));
                if !piece.is_empty() {
                    parts.push(Part::Text(piece, value["phase"].as_str()));
                } else {
                    parts.push(Part::Removed);
                }
                text = rest;
            }
            Some("call_position") => {
                if let Some(call) = value["id"].as_str().and_then(|id| pending.remove(id)) {
                    parts.push(Part::Call(call));
                } else {
                    parts.push(Part::Removed);
                }
            }
            _ => parts.push(Part::Private(value)),
        }
    }

    // Hydrated and edited histories can lack some or all order markers.
    if !text.is_empty() {
        parts.push(Part::Text(text, None));
    }
    for call in &message.tool_calls {
        if pending.remove(call.id.as_str()).is_some() {
            parts.push(Part::Call(call));
        }
    }
    parts
}
