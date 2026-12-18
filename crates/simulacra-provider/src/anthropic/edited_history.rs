//! Requests from a host that edits earlier messages between calls.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

/// The beta that lets a request set `block_binding`.
pub(super) const BETA: &str = "thinking-binding-controls-2026-08-01";

/// The `thinking` request field that has Anthropic drop the thinking blocks
/// an edit invalidated, where a model enforcing the binding would otherwise
/// reject the request.
#[derive(Debug, Serialize)]
pub(crate) struct DropInvalidatedThinking {
    #[serde(rename = "type")]
    kind: &'static str,
    block_binding: BlockBinding,
}

#[derive(Debug, Serialize)]
struct BlockBinding {
    prefix_mismatch_behavior: &'static str,
}

pub(crate) const DROP_INVALIDATED_THINKING: DropInvalidatedThinking = DropInvalidatedThinking {
    kind: "adaptive",
    block_binding: BlockBinding {
        prefix_mismatch_behavior: "drop_block",
    },
};

/// The reasons Anthropic documents; later ones are counted as `other` so the
/// attribute stays bounded.
const REASONS: [&str; 3] = [
    "prefix_binding_mismatch",
    "model_binding_mismatch",
    "organization_binding_mismatch",
];

/// Emit one counter event per reason for the thinking blocks a response's
/// `input_transformations` reports dropped. Anything but a list is ignored.
pub(super) fn record_dropped_thinking(input_transformations: Option<&Value>, model: &str) {
    let entries = input_transformations
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut dropped: BTreeMap<&'static str, u64> = BTreeMap::new();
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) != Some("thinking_dropped") {
            continue;
        }
        let reason = entry.get("reason").and_then(Value::as_str);
        let reason = REASONS
            .into_iter()
            .find(|known| Some(*known) == reason)
            .unwrap_or("other");
        *dropped.entry(reason).or_default() += 1;
    }
    for (reason, count) in dropped {
        tracing::info!(
            simulacra.provider.thinking_blocks_dropped = count,
            reason,
            model,
            "thinking blocks dropped after a history edit"
        );
    }
}
