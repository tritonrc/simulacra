//! System messages placed after the latest turn, for that request only (S074).

/// The beta that lets a system message carry `clear_at`.
pub(super) const BETA: &str = "mid-conversation-system-clear-at-2026-08-21";

pub(super) const CLEAR_AT: &str = "next_user_message";

/// The models Anthropic documents. Any other gets the hint as user text.
const MODELS: [&str; 7] = [
    "claude-fable-5",
    "claude-haiku-5-5",
    "claude-mythos-5",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-sonnet-5-5",
    "claude-sonnet-5-6",
];

pub(super) fn supported(model: &str) -> bool {
    MODELS.iter().any(|id| model.contains(id))
}
