use simulacra_types::ProviderContentBlock;

const MARKER: &str = "cache_breakpoint_before";

/// Marks a boundary before a non-system message for providers supporting
/// explicit prompt cache breakpoints.
pub fn cache_breakpoint_before() -> ProviderContentBlock {
    ProviderContentBlock {
        provider: "simulacra".into(),
        value: serde_json::json!({"type": MARKER}),
    }
}

#[cfg(any(feature = "anthropic", feature = "openai"))]
pub(crate) fn before(message: &simulacra_types::Message) -> bool {
    message.role != simulacra_types::Role::System && message.provider_content.iter().any(is_marker)
}

#[cfg(any(feature = "anthropic", feature = "openai"))]
pub(crate) fn is_marker(block: &ProviderContentBlock) -> bool {
    matches!(block.provider.as_str(), "simulacra" | "anthropic")
        && block.value.get("type").and_then(|t| t.as_str()) == Some(MARKER)
}
