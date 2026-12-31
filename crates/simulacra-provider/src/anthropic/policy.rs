//! Model-family settings for a host that compacts and resends its history.

use super::AnthropicProvider;
use crate::{ProviderProfile, resolved::AnthropicPolicy};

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

const HISTORY_EDITS: &[&str] = &[
    "claude-mythos-5",
    "claude-fable-5",
    "claude-opus-5-6",
    "claude-sonnet-5-6",
];

// Allow room for tokenizer differences, tools, responses and within-turn growth.
fn context_limit(id: &str, long_context: bool) -> Option<u64> {
    if id.ends_with("[1m]") || long_context {
        Some(400_000)
    } else if id.starts_with("claude-") {
        Some(160_000)
    } else {
        None
    }
}

/// Compaction target for an unprofiled provider. Preserve the runtime's
/// original bare prefix matching, including models with nonstandard suffixes.
pub fn legacy_context_limit(model: &str) -> Option<u64> {
    context_limit(
        model,
        LONG_CONTEXT.iter().any(|prefix| model.starts_with(prefix)),
    )
}

pub(crate) fn profile(model: &str, cap: u32, legacy_context: bool) -> ProviderProfile {
    ProviderProfile {
        provider_name: "anthropic",
        context_token_limit: if legacy_context {
            legacy_context_limit(model)
        } else {
            context_limit(unqualified_model(model), family(model, LONG_CONTEXT))
        },
        image_tokens: None,
        max_output_tokens: Some(cap),
    }
}

impl AnthropicPolicy {
    pub(crate) fn uses_legacy_context(self) -> bool {
        self != Self::Standard
    }

    fn matches(self, model: &str, ids: &[&str]) -> bool {
        match self {
            Self::LegacyAgent => ids.iter().any(|id| model.contains(id)),
            Self::Standard | Self::LegacyContext => family(model, ids),
        }
    }

    fn output_cap(self, model: &str) -> u32 {
        if self.matches(model, LONG_CONTEXT) || self.matches(model, &["claude-haiku-5"]) {
            128_000
        } else {
            64_000
        }
    }

    pub(crate) fn agent_profile(self, model: &str) -> ProviderProfile {
        profile(model, self.output_cap(model), self.uses_legacy_context())
    }

    pub(crate) fn agent(self, client: AnthropicProvider) -> AnthropicProvider {
        let model = client.model();
        let edits = self.matches(model, HISTORY_EDITS)
            || (self != Self::LegacyAgent
                && family(model, &["claude-opus-5.6", "claude-sonnet-5.6"]));
        let cap = self.output_cap(model);
        let client = client.with_max_output_tokens(cap).with_prompt_caching();
        if edits {
            client.with_history_edits()
        } else {
            client
        }
    }
}
