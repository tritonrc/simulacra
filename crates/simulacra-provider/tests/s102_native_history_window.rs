#![cfg(any(feature = "openai", feature = "gemini"))]

use simulacra_provider::{ModelRef, ProviderProfile, ResolvedModel};

const OPENAI: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.1-terra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6-sol",
];
const GEMINI: &[&str] = &[
    "gemini-4-carbon",
    "gemini-4-neon",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
    "gemini-3.7-flash",
    "gemini-3.5-flash-lite",
];
const ENDPOINT: &str = "https://custom.invalid/v1";

fn check_clients(model: &ResolvedModel, expected: ProviderProfile) {
    let id = model.model();
    assert_eq!(model.profile(), expected, "{id} binding");
    assert_eq!(model.agent().profile(), Some(expected), "{id} agent");
    assert_eq!(
        model.side_call().profile(),
        Some(expected),
        "{id} side call"
    );
    assert_eq!(model.side_call_limit(0), 1_024, "{id}");
    assert_eq!(model.side_call_limit(2_048), 2_048, "{id}");
}

fn direct_target(provider: &'static str, id: &str) -> Option<u64> {
    let route = format!("{provider}/{id}").parse::<ModelRef>().unwrap();
    let model = route.bind("fixture").unwrap();
    let expected = ProviderProfile {
        provider_name: provider,
        context_token_limit: model.profile().context_token_limit,
        image_tokens: None,
        max_output_tokens: None,
    };
    check_clients(&model, expected);
    check_clients(&model.with_base_url(ENDPOINT).unwrap(), expected);
    expected.context_token_limit
}

fn check_targets(provider: &'static str, listed: &[&str], other: &[&str], near_matches: &[&str]) {
    for &id in other.iter().chain(near_matches) {
        assert_eq!(direct_target(provider, id), None, "{provider}/{id}");
    }
    let incorrect: Vec<_> = listed
        .iter()
        .map(|id| (id, direct_target(provider, id)))
        .filter(|(_, limit)| *limit != Some(400_000))
        .collect();
    assert!(
        incorrect.is_empty(),
        "{provider} expected 400000 for {incorrect:?}"
    );
}

#[cfg(feature = "openai")]
#[test]
fn only_exact_responses_routes_get_the_long_window() {
    for id in ["gpt-6.3-astra", "gemini-4-carbon"] {
        for (window, target, image) in
            [(None, None, None), (Some(100_001), Some(80_000), Some(768))]
        {
            let gateway = ResolvedModel::gateway(id, "fixture", ENDPOINT, window, image).unwrap();
            check_clients(
                &gateway,
                ProviderProfile {
                    provider_name: "openai_gateway",
                    context_token_limit: target,
                    image_tokens: image,
                    max_output_tokens: None,
                },
            );
        }
    }
    check_targets(
        "openai",
        OPENAI,
        GEMINI,
        &[
            "gpt-6.3-astra-preview",
            "GPT-6.3-ASTRA",
            "vendor.gpt-6-sol",
            "gpt-6.4-sol",
            "claude-opus-5-6",
        ],
    );
}

#[cfg(feature = "gemini")]
#[test]
fn only_exact_interactions_routes_get_the_long_window() {
    check_targets(
        "gemini",
        GEMINI,
        OPENAI,
        &[
            "gemini-4-carbon:latest",
            "Gemini-4-neon",
            "vendor.gemini-3.8-flash",
            "gemini-3.9-flash",
            "gemini-3.5-flash",
            "claude-opus-5-6",
        ],
    );
}
