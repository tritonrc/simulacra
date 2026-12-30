//! Simulacra context crate.
//!
//! Strategies for compacting conversation history to fit within
//! a provider's token limit.

pub use simulacra_types::{ContextStrategy, Message, Role};
use tiktoken_rs::CoreBPE;

mod budget;
mod observation_masking;
mod sliding_window;
#[cfg(test)]
mod tests;

pub use observation_masking::ObservationMaskingStrategy;
pub use sliding_window::SlidingWindowStrategy;

/// Shared `cl100k_base` BPE encoder. `cl100k_base_singleton` initializes it once
/// and hands out a `&'static` reference, so estimation has no per-call setup.
///
/// All provider profiles use this deterministic offline approximation for
/// text, so a host can size history with the same costs as the runtime.
/// Actual token counts depend on the model and wire format.
pub(crate) fn bpe() -> &'static CoreBPE {
    tiktoken_rs::cl100k_base_singleton()
}

/// Real token count of a text blob under the shared encoder.
pub(crate) fn count_tokens(text: &str) -> u64 {
    bpe().encode_with_special_tokens(text).len() as u64
}

/// Estimated cost of a single message in real BPE tokens, covering `content`,
/// tool-call arguments, and provider-native content blocks. `provider_content`
/// must round-trip unchanged, so `enforce_token_budget` counts it but can only
/// reclaim space from `content`; the `MIN_KEPT_CONTENT_TOKENS` floor keeps that
/// pressure from gutting short turns.
pub(crate) fn message_tokens(message: &Message, image_tokens: u64) -> u64 {
    let mut tokens = count_tokens(&message.content);
    // Tool-call arguments and provider-native blocks (`thinking` etc.) are
    // sent to the provider too; leaving them uncounted is how an "in budget"
    // window overshoots the real limit. Ids/names are short, but counted.
    for call in &message.tool_calls {
        tokens = tokens
            .saturating_add(count_tokens(&call.id))
            .saturating_add(count_tokens(&call.name))
            .saturating_add(count_tokens(&call.arguments.to_string()));
    }
    if let Some(id) = &message.tool_call_id {
        tokens = tokens.saturating_add(count_tokens(id));
    }
    for block in &message.provider_content {
        let cost = if block.value.get("type").and_then(|t| t.as_str()) == Some("image") {
            image_tokens
        } else {
            count_tokens(&block.value.to_string())
        };
        tokens = tokens
            .saturating_add(count_tokens(&block.provider))
            .saturating_add(cost);
    }
    tokens
}

/// What one image costs a request, whatever its source carries. A provider
/// counts an image by its pixels, not its encoding, so tokenizing a base64
/// source as text overcounts by orders of magnitude and a file id undercounts.
/// This is the ceiling: Claude 4.7 and later downscale any image to at most
/// 4,784 visual tokens, which also covers GPT-4o and the patch-capped
/// GPT-4.1/5 mini family. Models outside it (GPT-4.1 mini at high detail
/// reaches about 6.6k, GPT-4o mini about 25k for 1024x1024) need the host to
/// declare their cost with `with_image_tokens` on the strategy; this is only
/// the default.
pub const IMAGE_BLOCK_TOKENS: u64 = 4_800;

/// The share of a message's cost that compaction cannot reclaim: tool-call
/// ids/names/arguments, `tool_call_id`, and provider-native blocks all must
/// reach the provider verbatim. Only `content` is shrinkable.
pub(crate) fn immutable_tokens(message: &Message, image_tokens: u64) -> u64 {
    message_tokens(message, image_tokens).saturating_sub(count_tokens(&message.content))
}

/// Historical compaction target when the context window is unknown.
pub const DEFAULT_CONTEXT_TOKEN_LIMIT: u64 = 128_000;

/// History cost and compaction target for a bound provider profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextEstimate {
    /// Estimated tokens in the supplied messages, saturating at `u64::MAX`.
    pub tokens: u64,
    /// Profile target before any loop override or remaining budget is applied.
    pub token_limit: u64,
}

/// Estimate history using the sliding window's message costs. If the profile
/// specifies an image cost, pass it to [`SlidingWindowStrategy::with_image_tokens`]
/// on the window too. This excludes wire overhead and messages the runtime
/// may add later.
pub fn estimate_context(
    profile: simulacra_types::ProviderProfile,
    messages: &[Message],
) -> ContextEstimate {
    let image_tokens = profile.image_tokens.unwrap_or(IMAGE_BLOCK_TOKENS);
    ContextEstimate {
        tokens: messages
            .iter()
            .map(|message| message_tokens(message, image_tokens))
            .fold(0, u64::saturating_add),
        token_limit: profile
            .context_token_limit
            .unwrap_or(DEFAULT_CONTEXT_TOKEN_LIMIT),
    }
}
