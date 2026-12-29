//! Model-family settings for a host that compacts and resends its history.

use super::AnthropicProvider;
use crate::ProviderProfile;

// Strip vendor prefixes only for policy lookup. Dots can also be part of a version.
fn unqualified_model(model: &str) -> &str {
    let id = model.rsplit('/').next().unwrap_or(model);
    id.rfind(".claude-").map_or(id, |dot| &id[dot + 1..])
}

fn family(model: &str, prefixes: &[&str]) -> bool {
    let id = unqualified_model(model);
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    prefixes.iter().any(|prefix| {
        id.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '.', ':', '@']))
    })
}

const LONG_CONTEXT: &[&str] = &[
    "claude-fable-5",
    "claude-mythos-5",
    "claude-opus-5",
    "claude-sonnet-5",
];

fn output_cap(model: &str) -> u32 {
    if family(model, LONG_CONTEXT) || family(model, &["claude-haiku-5"]) {
        128_000
    } else {
        64_000
    }
}

pub(crate) fn profile(model: &str, cap: u32) -> ProviderProfile {
    // The token estimate can undercount long Claude contexts substantially.
    // Leave space for tool schemas, tokenizer differences and output.
    let context_token_limit = if model.ends_with("[1m]") || family(model, LONG_CONTEXT) {
        Some(400_000)
    } else if unqualified_model(model).starts_with("claude-") {
        Some(160_000)
    } else {
        None
    };
    ProviderProfile {
        provider_name: "anthropic",
        context_token_limit,
        image_tokens: None,
        max_output_tokens: Some(cap),
    }
}

pub(crate) fn agent_profile(model: &str) -> ProviderProfile {
    profile(model, output_cap(model))
}

pub(crate) fn agent(client: AnthropicProvider) -> AnthropicProvider {
    let edits = family(
        client.model(),
        &[
            "claude-mythos-5",
            "claude-fable-5",
            "claude-opus-5-6",
            "claude-opus-5.6",
            "claude-sonnet-5-6",
            "claude-sonnet-5.6",
        ],
    );
    let cap = output_cap(client.model());
    let client = client.with_max_output_tokens(cap).with_prompt_caching();
    if edits {
        client.with_history_edits()
    } else {
        client
    }
}
