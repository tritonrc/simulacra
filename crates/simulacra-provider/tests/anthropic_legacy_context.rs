#![cfg(feature = "anthropic")]

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use simulacra_provider::{ModelError, ModelRef, ProviderProfile, ResolvedModel};
use simulacra_types::ToolDefinition;
use support::{CannedResponse, FakeHttpClient, NullStreamSink, fresh_budget, user_message};

const KEY: &str = "s094-fixture-key";
const SLASH_MODEL: &str = "vendor/claude-sonnet-5-5";
const DOT_MODEL: &str = "us.anthropic.claude-opus-5-6";

fn target(profile: ProviderProfile) -> u64 {
    // S080 uses this limit when a profiled provider leaves its target unset.
    profile.context_token_limit.unwrap_or(128_000)
}

#[test]
fn raw_names_use_legacy_targets_in_bindings_and_clients() {
    let direct: ModelRef = "anthropic/us.anthropic.claude-opus-5-6".parse().unwrap();
    assert_eq!(direct.model(), DOT_MODEL);
    assert_eq!(direct.credential_key(), "ANTHROPIC_API_KEY");
    assert_eq!(
        direct.bind(KEY).unwrap().profile().context_token_limit,
        Some(400_000)
    );
    assert!(
        "anthropic/vendor/claude-sonnet-5-5"
            .parse::<ModelRef>()
            .is_err()
    );

    for (id, legacy_target, ordinary_target, agent_cap) in [
        ("claude-sonnet-5-5", 400_000, Some(400_000), 128_000),
        ("claude-sonnet-4-5", 160_000, Some(160_000), 64_000),
        ("claude-opus-50", 400_000, Some(160_000), 64_000),
        ("claude-opus-5@preview", 400_000, Some(400_000), 128_000),
        ("custom-alias", 128_000, None, 64_000),
        ("claude-haiku-4-5[1m]", 400_000, Some(400_000), 64_000),
        ("vendor/custom-alias[1m]", 400_000, Some(400_000), 64_000),
        (SLASH_MODEL, 128_000, Some(400_000), 128_000),
        (DOT_MODEL, 128_000, Some(400_000), 128_000),
    ] {
        let legacy = ResolvedModel::anthropic_with_legacy_context(id, KEY).unwrap();
        let ordinary = ResolvedModel::anthropic(id, KEY).unwrap();
        assert_eq!(
            ordinary.profile().context_token_limit,
            ordinary_target,
            "{id}: ordinary binding"
        );

        let overridden = legacy
            .clone()
            .with_base_url("http://127.0.0.1:1/migration")
            .unwrap();
        for (endpoint, model) in [("default", &legacy), ("overridden", &overridden)] {
            assert_eq!(model.model(), id);
            assert_eq!(model.provider_name(), "anthropic");
            let binding = model.profile();
            for (source, profile, cap) in [
                ("binding", binding, agent_cap),
                ("agent", model.agent().profile().unwrap(), agent_cap),
                ("side call", model.side_call().profile().unwrap(), 8_192),
            ] {
                let case = format!("{id}: {source}, {endpoint} endpoint");
                assert_eq!(target(profile), legacy_target, "{case}");
                assert_eq!(
                    profile.context_token_limit, binding.context_token_limit,
                    "{case}"
                );
                assert_eq!(profile.provider_name, "anthropic", "{case}");
                assert_eq!(profile.image_tokens, None, "{case}");
                assert_eq!(profile.max_output_tokens, Some(cap), "{case}");
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_selection_keeps_anthropic_validation_and_wire_behavior() {
    let invalid_key = format!("{KEY}\0s094-private-suffix");
    let bind = ResolvedModel::anthropic_with_legacy_context;
    assert!(matches!(bind(" ", KEY), Err(ModelError::InvalidModel)));
    assert!(matches!(bind(DOT_MODEL, " "), Err(ModelError::MissingKey)));
    let error = bind(DOT_MODEL, &invalid_key).unwrap_err();
    assert!(matches!(error, ModelError::InvalidKey));
    assert_private(&error);

    let fake = FakeHttpClient::responding(|request| {
        if request.path == "/migration/v1/files" {
            return CannedResponse::json(201, json!({"id":"file_s094"}));
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let (content, stop_reason) = if body.get("tool_choice").is_some() {
            (
                json!([{"type":"tool_use","id":"toolu_s094","name":"lookup","input":{}}]),
                "tool_use",
            )
        } else {
            (json!([{"type":"text","text":"ready"}]), "end_turn")
        };
        CannedResponse::json(
            200,
            json!({
                "id":"msg_s094", "type":"message", "role":"assistant", "model":body["model"],
                "content":content, "stop_reason":stop_reason,
                "usage":{"input_tokens":5,"output_tokens":3}
            }),
        )
    });
    let endpoint = format!("{}/migration", fake.base_url());
    let dot = bind(DOT_MODEL, &format!(" \t{KEY}\n")).unwrap();
    assert!(!format!("{dot:?}").contains(KEY));
    let error = dot
        .clone()
        .with_base_url("https://user:pass@example.invalid")
        .unwrap_err();
    assert!(matches!(error, ModelError::InvalidEndpoint));
    assert_private(&error);
    let dot = dot.with_base_url(&endpoint).unwrap();
    let slash = bind(SLASH_MODEL, KEY)
        .unwrap()
        .with_base_url(&endpoint)
        .unwrap();
    assert_eq!(dot.side_call_limit(0), 1);
    assert_eq!(dot.side_call_limit(256), 256);

    let messages = [user_message("Look up the record")];
    let tools = [ToolDefinition {
        name: "lookup".into(),
        description: "Find a record".into(),
        input_schema: json!({"type":"object"}),
    }];
    let mut budget = fresh_budget();
    budget.max_tokens = 0;
    let agent = dot.agent();
    let side = dot.side_call();
    assert!(!std::ptr::addr_eq(&*agent, &*dot.agent()));
    assert!(!std::ptr::addr_eq(&*side, &*dot.side_call()));
    // Exercise the binding's streaming request and JSON fallback. SSE has separate tests.
    let reply = agent
        .as_streaming()
        .unwrap()
        .chat_stream(&messages, &tools, &mut budget, &NullStreamSink)
        .await
        .unwrap();
    assert_eq!(reply.message.content, "ready");
    assert_eq!(reply.provider_response_id.as_deref(), Some("msg_s094"));
    assert_eq!(reply.token_usage.input_tokens, 5);
    assert_eq!(reply.token_usage.output_tokens, 3);
    let forced = slash
        .agent()
        .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
        .await
        .unwrap();
    let [call] = forced.message.tool_calls.as_slice() else {
        panic!("expected one forced tool call");
    };
    assert_eq!(call.name, "lookup");
    side.chat(&messages, &tools, &mut budget).await.unwrap();
    assert_eq!(budget.used_tokens, 0);
    let file = dot
        .file_store()
        .unwrap()
        .upload(
            "test.png",
            "image/png",
            b"fixture".to_vec(),
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
    assert_eq!(file, "file_s094");

    let requests = fake.requests.lock().unwrap();
    let [stream, forced, side, upload] = requests.as_slice() else {
        panic!("expected three message requests and one file upload");
    };
    for request in requests.iter() {
        assert_eq!(request.headers["x-api-key"], KEY);
        assert_eq!(request.headers["anthropic-version"], "2023-06-01");
    }
    assert_eq!(upload.path, "/migration/v1/files");
    let [streamed, forced_tool, plain] = [stream, forced, side].map(|request| {
        assert_eq!(request.path, "/migration/v1/messages");
        serde_json::from_slice::<Value>(&request.body).unwrap()
    });
    for (body, id, cap) in [
        (&streamed, DOT_MODEL, 128_000),
        (&forced_tool, SLASH_MODEL, 128_000),
        (&plain, DOT_MODEL, 8_192),
    ] {
        assert_eq!(body["model"], id);
        assert_eq!(body["max_tokens"], cap);
    }
    let mut expected_tools =
        json!([{"name":"lookup","description":"Find a record","input_schema":{"type":"object"}}]);
    assert_eq!(plain["tools"], expected_tools);
    expected_tools[0]["cache_control"] = json!({"type":"ephemeral"});
    for agent in [&streamed, &forced_tool] {
        assert_eq!(agent["tools"], expected_tools);
        assert_eq!(agent["cache_control"], json!({"type":"ephemeral"}));
    }
    assert_eq!(streamed["stream"], true);
    assert_eq!(
        stream.headers["anthropic-beta"],
        "thinking-binding-controls-2026-08-01"
    );
    assert_eq!(
        streamed["thinking"],
        json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}})
    );
    assert_eq!(
        forced_tool["tool_choice"],
        json!({"type":"tool","name":"lookup"})
    );
    assert!(streamed.get("tool_choice").is_none());
    assert!(forced_tool.get("stream").is_none());
    assert!(forced_tool.get("thinking").is_none());
    for request in [forced, side] {
        assert!(!request.headers.contains_key("anthropic-beta"));
    }
    for field in ["cache_control", "thinking", "tool_choice", "stream"] {
        assert!(plain.get(field).is_none(), "side request included {field}");
    }
    assert_eq!(
        [target(slash.profile()), target(dot.profile())],
        [128_000; 2]
    );
}

fn assert_private(error: &ModelError) {
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(KEY));
        assert!(!text.contains("s094-private-suffix"));
    }
}
