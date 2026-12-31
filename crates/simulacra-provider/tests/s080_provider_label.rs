use simulacra_provider::provider_label;

#[test]
fn selected_provider_labels_are_static_and_bounded() {
    for provider in ["anthropic", "openai", "openai_gateway", "gemini"] {
        let input = provider.to_owned();
        let label: Option<&'static str> = provider_label(&input);
        assert_eq!(label, Some(provider));
    }

    for unknown in [
        "",
        "OpenAI",
        "openai/shared",
        "openai_gateway-tenant",
        "fake-api-key",
    ] {
        assert_eq!(provider_label(unknown), None);
    }
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
#[test]
fn bound_agent_profiles_report_the_selected_provider_label() {
    use simulacra_provider::{ModelRef, ResolvedModel};

    let check_label = |binding: ResolvedModel, expected| {
        let profile = binding.agent().profile().expect("bound agent profile");
        assert_eq!(profile.provider_name, expected);
    };
    for (route, expected) in [
        #[cfg(feature = "anthropic")]
        ("anthropic/claude-opus-5", "anthropic"),
        #[cfg(feature = "openai")]
        ("openai/gpt-5", "openai"),
        #[cfg(feature = "gemini")]
        ("gemini/gemini-3", "gemini"),
    ] {
        let binding = route.parse::<ModelRef>().unwrap().bind("test-key").unwrap();
        check_label(binding, expected);
    }

    #[cfg(feature = "openai")]
    {
        let gateway =
            ResolvedModel::gateway("gpt-5", "test-key", "https://gateway.invalid", None, None)
                .unwrap();
        check_label(gateway, "openai_gateway");
    }
}

#[cfg(feature = "anthropic")]
#[test]
fn legacy_claude_prefix_accepts_a_suffix_the_profile_rejects() {
    use simulacra_provider::{ResolvedModel, legacy_context_limit};

    let model = "claude-opus-50";
    let binding = ResolvedModel::anthropic(model, "test-key").unwrap();
    let profile = binding.agent().profile().expect("Anthropic agent profile");
    assert_eq!(legacy_context_limit(model), Some(400_000));
    assert_eq!(profile.context_token_limit, Some(160_000));
}
