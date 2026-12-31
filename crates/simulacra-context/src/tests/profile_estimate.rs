use super::{msg, tool_msg};
use crate::{
    ContextStrategy, DEFAULT_CONTEXT_TOKEN_LIMIT, IMAGE_BLOCK_TOKENS, Role, SlidingWindowStrategy,
    estimate_context,
};
use serde_json::json;
use simulacra_types::{ProviderContentBlock, ProviderProfile, ToolCallMessage};

const PROFILE: ProviderProfile = ProviderProfile {
    provider_name: "gemini",
    context_token_limit: None,
    image_tokens: None,
    max_output_tokens: Some(1),
};

#[test]
fn empty_history_uses_only_the_profile_target_or_the_shared_default() {
    assert_eq!(DEFAULT_CONTEXT_TOKEN_LIMIT, 128_000);
    for provider_name in ["openai", "gemini", "anthropic", "custom"] {
        for (limit, expected) in [
            (None, DEFAULT_CONTEXT_TOKEN_LIMIT),
            (Some(0), 0),
            (Some(7), 7),
            (Some(u64::MAX), u64::MAX),
        ] {
            let profile = ProviderProfile {
                provider_name,
                context_token_limit: limit,
                ..PROFILE
            };
            let estimate = estimate_context(profile, &[]);
            assert_eq!((estimate.tokens, estimate.token_limit), (0, expected));
        }
    }
}

#[test]
fn tool_exchange_and_native_blocks_fit_exactly_at_the_estimated_boundary() {
    let mut call = msg(Role::Assistant, "Looking up the total");
    call.tool_calls.push(ToolCallMessage {
        id: "call_1".into(),
        name: "lookup_invoice".into(),
        arguments: json!({"invoice": 123456}),
    });
    call.provider_content.push(ProviderContentBlock {
        provider: "custom".into(),
        value: json!({"opaque":"xyz"}),
    });
    let mut result = tool_msg("€42");
    result.provider_content = vec![
        ProviderContentBlock::inline_image("image/png", "eA=="),
        ProviderContentBlock::file_image("file-1"),
    ];
    let history = [
        msg(Role::User, "Check"),
        call,
        result,
        msg(Role::User, "Continue"),
    ];
    let original = history.clone();

    // Reference encoder over the known fixture fields. The id occurs in both
    // the request and its result. Both images use the same provider tag.
    let fragments = [
        "Check",
        "Looking up the total",
        "call_1",
        "lookup_invoice",
        r#"{"invoice":123456}"#,
        "custom",
        r#"{"opaque":"xyz"}"#,
        "€42",
        "call_1",
        "anthropic",
        "anthropic",
        "Continue",
    ];
    let encoder = tiktoken_rs::cl100k_base_singleton();
    let text_cost: u64 = fragments
        .iter()
        .map(|s| encoder.encode_with_special_tokens(s).len() as u64)
        .sum();
    for image_tokens in [None, Some(0), Some(73)] {
        let profile = ProviderProfile {
            image_tokens,
            context_token_limit: Some(8),
            ..PROFILE
        };
        let estimate = estimate_context(profile, &history);
        assert_eq!(estimate.token_limit, 8);
        assert_eq!(
            estimate.tokens,
            text_cost + 2 * image_tokens.unwrap_or(IMAGE_BLOCK_TOKENS)
        );
        let mut strategy = SlidingWindowStrategy::new();
        if let Some(cost) = image_tokens {
            strategy = strategy.with_image_tokens(cost);
        }
        assert_eq!(strategy.compact(&history, estimate.tokens), original);
        assert_eq!(
            strategy.compact(&history, estimate.tokens - 1),
            original[3..]
        );
    }
    assert_eq!(history, original);
}

#[test]
fn image_cost_saturates_both_inside_a_message_and_across_messages() {
    let mut row = msg(Role::User, "see");
    row.provider_content
        .push(ProviderContentBlock::file_image("photo"));
    let mut profile = ProviderProfile {
        image_tokens: Some(u64::MAX),
        ..PROFILE
    };
    assert_eq!(
        estimate_context(profile, std::slice::from_ref(&row)).tokens,
        u64::MAX
    );
    // Once saturated, even the next block's provider tag exceeds the range.
    let mut saturated = row.clone();
    saturated.provider_content.push(ProviderContentBlock {
        provider: "custom".into(),
        value: json!({"opaque": "after the image"}),
    });
    assert_eq!(
        estimate_context(profile, std::slice::from_ref(&saturated)).tokens,
        u64::MAX
    );
    assert_eq!(
        estimate_context(profile, &[saturated, msg(Role::Assistant, "Done")]).tokens,
        u64::MAX
    );
    profile.image_tokens = Some(u64::MAX / 2);
    let one = estimate_context(profile, std::slice::from_ref(&row)).tokens;
    assert!(one > u64::MAX / 2 && one < u64::MAX);
    assert_eq!(
        estimate_context(profile, &[row.clone(), row]).tokens,
        u64::MAX
    );
}
