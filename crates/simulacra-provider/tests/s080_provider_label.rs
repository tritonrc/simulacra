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
    let check_route = |route: &str, expected| {
        let binding = route.parse::<ModelRef>().unwrap().bind("test-key").unwrap();
        check_label(binding, expected);
    };
    #[cfg(feature = "anthropic")]
    check_route("anthropic/claude-opus-5", "anthropic");
    #[cfg(feature = "openai")]
    check_route("openai/gpt-5", "openai");
    #[cfg(feature = "gemini")]
    check_route("gemini/gemini-3", "gemini");

    #[cfg(feature = "openai")]
    {
        let gateway =
            ResolvedModel::gateway("gpt-5", "test-key", "https://gateway.invalid", None, None)
                .unwrap();
        check_label(gateway, "openai_gateway");
    }
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
#[test]
fn direct_model_references_follow_enabled_provider_features() {
    use simulacra_provider::{ModelError, ModelRef};

    for (enabled, provider, model, credential_key) in [
        (
            cfg!(feature = "anthropic"),
            "anthropic",
            "claude-opus-5",
            "ANTHROPIC_API_KEY",
        ),
        (
            cfg!(feature = "openai"),
            "openai",
            "gpt-5",
            "OPENAI_API_KEY",
        ),
        (
            cfg!(feature = "gemini"),
            "gemini",
            "gemini-3",
            "GEMINI_API_KEY",
        ),
    ] {
        let route = format!("{provider}/{model}");
        let parsed = route.parse::<ModelRef>();
        if enabled {
            let reference = parsed.unwrap_or_else(|error| panic!("parse {route}: {error}"));
            assert_eq!(reference.credential_key(), credential_key, "{route}");
            let binding = reference
                .bind("test-key")
                .unwrap_or_else(|error| panic!("bind {route}: {error}"));
            assert_eq!(binding.provider_name(), provider, "{route}");
            assert_eq!(binding.model(), model, "{route}");
        } else {
            assert!(
                matches!(parsed, Err(ModelError::UnsupportedProvider)),
                "{route}: expected UnsupportedProvider, got {parsed:?}"
            );
        }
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
