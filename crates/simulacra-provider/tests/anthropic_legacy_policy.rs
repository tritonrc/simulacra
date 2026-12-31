#![cfg(feature = "anthropic")]

#[allow(dead_code)]
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
mod support;

use std::time::Duration;

use serde_json::{Value, json};
use simulacra_provider::{ModelError, ModelRef, ProviderProfile, ResolvedModel, ResourceBudget};
use simulacra_types::ToolDefinition;
use support::{
    CannedResponse, CapturedRequest, FakeHttpClient, NullStreamSink, fresh_budget, user_message,
};

const KEY: &str = "s097-fixture-key";
const MODEL: &str = "vendor/claude-sonnet-5-6_preview";
const DASH_ALIAS: &str = "vendor-anthropic-claude-opus-5-6";
const DOTTED_ALIAS: &str = "us.anthropic.claude-sonnet-5.6";
const PROMPT: &str = "s097-private-prompt";
const REPLY: &str = "s097-private-reply";
const SERVED_MODEL: &str = "s097-upstream-model";

fn upstream() -> (FakeHttpClient, String) {
    native_telemetry::install();
    let fake = FakeHttpClient::responding(|request| {
        if request.path == "/migration/v1/files" {
            return CannedResponse::json(201, json!({"id":"file_s097"}));
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let (content, stop_reason) = if body.get("tool_choice").is_some() {
            (
                json!([{"type":"tool_use","id":"toolu_s097","name":"lookup","input":{}}]),
                "tool_use",
            )
        } else {
            (json!([{"type":"text","text":REPLY}]), "end_turn")
        };
        CannedResponse::json(
            200,
            json!({
                "id":"msg_s097", "type":"message", "role":"assistant", "model":SERVED_MODEL,
                "content":content, "stop_reason":stop_reason,
                "usage":{"input_tokens":5,"output_tokens":3}
            }),
        )
    });
    let endpoint = format!("{}/migration", fake.base_url());
    (fake, endpoint)
}

fn unlimited_budget() -> ResourceBudget {
    let mut budget = fresh_budget();
    budget.max_tokens = 0;
    budget
}

fn profile(target: Option<u64>, cap: u32) -> ProviderProfile {
    ProviderProfile {
        provider_name: "anthropic",
        context_token_limit: target,
        image_tokens: None,
        max_output_tokens: Some(cap),
    }
}

fn assert_headers(request: &CapturedRequest) {
    assert_eq!(request.headers["x-api-key"], KEY);
    assert_eq!(request.headers["anthropic-version"], "2023-06-01");
}

fn message_body(request: &CapturedRequest, id: &str) -> Value {
    assert_eq!(request.path, "/migration/v1/messages");
    assert_headers(request);
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], id);
    body
}

fn assert_agent_wire(request: &CapturedRequest, body: &Value, edits: bool, case: &str) {
    let thinking = json!({
        "type": "adaptive",
        "block_binding": {"prefix_mismatch_behavior": "drop_block"}
    });
    assert_eq!(body["cache_control"], json!({"type":"ephemeral"}), "{case}");
    assert_eq!(
        request.headers.get("anthropic-beta").map(String::as_str),
        edits.then_some("thinking-binding-controls-2026-08-01"),
        "{case}"
    );
    assert_eq!(body.get("thinking"), edits.then_some(&thinking), "{case}");
}

#[test]
fn legacy_policy_reuses_validation_and_redacts_credentials_and_endpoints() {
    let bind = ResolvedModel::anthropic_with_legacy_policy;
    assert!(matches!(bind(" \t", KEY), Err(ModelError::InvalidModel)));
    assert!(matches!(bind(MODEL, " \t"), Err(ModelError::MissingKey)));

    let invalid_key = bind(MODEL, &format!("{KEY}\ns097-private-suffix")).unwrap_err();
    assert!(matches!(invalid_key, ModelError::InvalidKey));
    let bound = bind(MODEL, KEY).unwrap();
    let invalid_endpoint = bound
        .clone()
        .with_base_url("https://user:s097-private-suffix@example.invalid")
        .unwrap_err();
    assert!(matches!(invalid_endpoint, ModelError::InvalidEndpoint));
    for error in [invalid_key, invalid_endpoint] {
        for diagnostic in [error.to_string(), format!("{error:?}")] {
            assert!(!diagnostic.contains(KEY));
            assert!(!diagnostic.contains("s097-private-suffix"));
        }
    }

    let overridden = bound
        .clone()
        .with_base_url("http://127.0.0.1:1/migration?token=s097-private-query")
        .unwrap();
    for binding in [bound, overridden] {
        assert_eq!(binding.model(), MODEL);
        assert_eq!(binding.provider_name(), "anthropic");
        let debug = format!("{binding:?}");
        assert!(!debug.contains(KEY));
        assert!(!debug.contains("s097-private-query"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_substrings_set_agent_profiles_and_wire_policy() {
    let (fake, endpoint) = upstream();
    // Raw ID, legacy context target, output cap, history edits.
    let cases = [
        ("claude-fable-5_preview", Some(400_000), 128_000, true),
        ("claude-haiku-5_preview", Some(160_000), 128_000, false),
        ("claude-mythos-5_preview", Some(400_000), 128_000, true),
        (DASH_ALIAS, None, 128_000, true),
        ("claude-sonnet-5_preview", Some(400_000), 128_000, false),
        ("claude-sonnet-5-6_preview", Some(400_000), 128_000, true),
        ("claude-opus-50", Some(400_000), 128_000, false),
        ("claude-fable-5/vendor-alias", Some(400_000), 128_000, true),
        (MODEL, None, 128_000, true),
        ("us.anthropic.claude-opus-5-6", None, 128_000, true),
        (DOTTED_ALIAS, None, 128_000, false),
        ("claude-opus-5.6", Some(400_000), 128_000, false),
        ("claude-opus-5-5", Some(400_000), 128_000, false),
        ("claude-sonnet-5-5", Some(400_000), 128_000, false),
        ("claude-haiku-5-6", Some(160_000), 128_000, false),
        ("vendor/custom-alias[1m]", Some(400_000), 64_000, false),
        ("claude-sonnet-4-5", Some(160_000), 64_000, false),
        ("vendor-CLAUDE-SONNET-5-6", None, 64_000, false),
        ("claude_sonnet_5_6", None, 64_000, false),
        ("custom-alias", None, 64_000, false),
    ];
    let messages = [user_message(PROMPT)];
    let mut profiles = Vec::new();
    for (id, _, _, _) in cases {
        let binding = ResolvedModel::anthropic_with_legacy_policy(id, KEY).unwrap();
        let overridden = binding.clone().with_base_url(&endpoint).unwrap();
        let agent = overridden.agent();
        profiles.push([
            binding.profile(),
            overridden.profile(),
            agent.profile().unwrap(),
        ]);
        agent
            .chat(&messages, &[], &mut unlimited_budget())
            .await
            .unwrap();
    }

    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), cases.len());
    for (((id, target, cap, edits), actual_profiles), request) in
        cases.into_iter().zip(profiles).zip(requests.iter())
    {
        assert_eq!(actual_profiles, [profile(target, cap); 3], "{id}");
        let body = message_body(request, id);
        assert_eq!(body["max_tokens"], cap, "{id}");
        assert_agent_wire(request, &body, edits, id);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn s075_and_s094_keep_their_agent_policy() {
    let (fake, endpoint) = upstream();
    let messages = [user_message(PROMPT)];
    let ordinary = ResolvedModel::anthropic(DASH_ALIAS, KEY).unwrap();
    let context_only = ResolvedModel::anthropic_with_legacy_context;
    let reference: ModelRef = format!("anthropic/{DOTTED_ALIAS}").parse().unwrap();
    let cases = [
        (ordinary, profile(None, 64_000), false),
        (
            context_only(DASH_ALIAS, KEY).unwrap(),
            profile(None, 64_000),
            false,
        ),
        (
            reference.bind(KEY).unwrap(),
            profile(Some(400_000), 128_000),
            true,
        ),
        (
            context_only(DOTTED_ALIAS, KEY).unwrap(),
            profile(None, 128_000),
            true,
        ),
    ];
    for (binding, expected, _) in &cases {
        let agent = binding.clone().with_base_url(&endpoint).unwrap().agent();
        assert_eq!(binding.profile(), *expected);
        assert_eq!(agent.profile(), Some(*expected));
        agent
            .chat(&messages, &[], &mut unlimited_budget())
            .await
            .unwrap();
    }

    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), cases.len());
    for ((binding, expected, edits), request) in cases.into_iter().zip(requests.iter()) {
        let id = binding.model();
        let body = message_body(request, id);
        assert_eq!(
            body["max_tokens"].as_u64(),
            expected.max_output_tokens.map(u64::from),
            "{id}"
        );
        assert_agent_wire(request, &body, edits, id);
    }
}

fn lookup_tool() -> [ToolDefinition; 1] {
    [ToolDefinition {
        name: "lookup".into(),
        description: "Find a record".into(),
        input_schema: json!({"type":"object"}),
    }]
}

#[tokio::test(flavor = "current_thread")]
async fn overridden_legacy_agent_can_stream_and_force_a_tool() {
    let (fake, endpoint) = upstream();
    let binding =
        ResolvedModel::anthropic_with_legacy_policy(MODEL, &format!(" \t{KEY}\r\n")).unwrap();
    let overridden = binding.clone().with_base_url(&endpoint).unwrap();
    let agent = overridden.agent();
    assert!(!std::ptr::addr_eq(&*agent, &*overridden.agent()));
    let messages = [user_message(PROMPT)];
    let tools = lookup_tool();
    let mut budget = fresh_budget();
    budget.used_tokens = 90_000;

    // The fake returns JSON to exercise the streaming request and its fallback.
    agent
        .as_streaming()
        .unwrap()
        .chat_stream(&messages, &tools, &mut budget, &NullStreamSink)
        .await
        .unwrap();
    let forced = agent
        .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
        .await
        .unwrap();
    let [call] = forced.message.tool_calls.as_slice() else {
        panic!("expected one forced tool call");
    };
    assert_eq!(call.name, "lookup");
    assert_eq!(budget.used_tokens, 90_000);

    let requests = fake.requests.lock().unwrap();
    let [stream, forced] = requests.as_slice() else {
        panic!("expected one streaming and one forced-tool request");
    };
    let [stream_body, forced_body] = [stream, forced].map(|request| message_body(request, MODEL));
    assert_eq!(stream_body["stream"], true);
    assert!(stream_body.get("tool_choice").is_none());
    assert!(forced_body.get("stream").is_none());
    assert_eq!(
        forced_body["tool_choice"],
        json!({"type":"tool","name":"lookup"})
    );
    let mut expected_tools = json!(tools);
    expected_tools[0]["cache_control"] = json!({"type":"ephemeral"});
    for (request, body) in [(stream, stream_body), (forced, forced_body)] {
        assert_eq!(body["max_tokens"], 10_000);
        assert_eq!(body["tools"], expected_tools);
        assert_agent_wire(request, &body, true, MODEL);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_binding_keeps_plain_side_calls_and_file_uploads() {
    let (fake, endpoint) = upstream();
    let legacy = ResolvedModel::anthropic_with_legacy_policy(MODEL, KEY)
        .unwrap()
        .with_base_url(&endpoint)
        .unwrap();
    assert_eq!(legacy.side_call_limit(0), 1);
    assert_eq!(legacy.side_call_limit(256), 256);
    assert!(!std::ptr::addr_eq(
        &*legacy.side_call(),
        &*legacy.side_call()
    ));

    let messages = [user_message(PROMPT)];
    let tools = lookup_tool();
    let ordinary = ResolvedModel::anthropic(MODEL, KEY).unwrap();
    let context_only = ResolvedModel::anthropic_with_legacy_context(MODEL, KEY).unwrap();
    let cases = [
        (ordinary, Some(400_000), 0, 8_192),
        (context_only, None, 0, 8_192),
        (legacy.clone(), None, 0, 8_192),
        (legacy.clone(), None, 99_983, 17),
    ];
    for (binding, target, used, _) in &cases {
        let side = binding
            .clone()
            .with_base_url(&endpoint)
            .unwrap()
            .side_call();
        assert_eq!(side.profile(), Some(profile(*target, 8_192)));
        let mut budget = fresh_budget();
        budget.used_tokens = *used;
        side.chat(&messages, &tools, &mut budget).await.unwrap();
        assert_eq!(budget.used_tokens, *used);
    }
    let file = legacy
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
    assert_eq!(file, "file_s097");

    let requests = fake.requests.lock().unwrap();
    let (upload, side_calls) = requests.split_last().unwrap();
    assert_eq!(upload.path, "/migration/v1/files");
    assert_headers(upload);
    assert_eq!(side_calls.len(), cases.len());
    for (request, (_, _, _, cap)) in side_calls.iter().zip(cases) {
        let body = message_body(request, MODEL);
        assert_eq!(body["max_tokens"], cap);
        assert_eq!(body["tools"], json!(tools));
        assert!(!request.headers.contains_key("anthropic-beta"));
        for field in ["cache_control", "thinking", "tool_choice", "stream"] {
            assert!(body.get(field).is_none(), "side request included {field}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_policy_keeps_usage_attributed_to_the_requested_model() {
    let (fake, endpoint) = upstream();
    let (reply, telemetry) = native_telemetry::capture(async {
        let binding = ResolvedModel::anthropic_with_legacy_policy(MODEL, KEY)
            .unwrap()
            .with_base_url(&endpoint)
            .unwrap();
        binding
            .agent()
            .chat(&[user_message(PROMPT)], &[], &mut unlimited_budget())
            .await
    })
    .await;
    let reply = reply.unwrap();
    assert_eq!(reply.message.content, REPLY);
    assert_eq!(reply.model, SERVED_MODEL);
    telemetry.assert_usage("anthropic", MODEL, [5, 3, 0], "end_turn");
    assert!(
        telemetry
            .chat_span(MODEL)
            .contains(r#"gen_ai.response.id="msg_s097""#)
    );

    let logs = telemetry.logs();
    for marker in [KEY, PROMPT, REPLY] {
        assert!(!logs.contains(marker), "{marker} in a log or span");
    }

    // The event fields and metric labels use the requested model.
    for event in ["token usage", "operation duration"] {
        let fields = logs
            .lines()
            .find_map(|line| line.split_once(&format!(": {event} ")))
            .map(|(_, fields)| fields)
            .unwrap_or_else(|| panic!("missing {event} event"));
        assert!(!fields.contains(SERVED_MODEL), "returned model in {event}");
    }
    for metric in [
        "gen_ai.client.operation.duration",
        "gen_ai.client.token.usage",
        "simulacra.context.cache.read_tokens",
        "simulacra.context.cache.write_tokens",
        "simulacra.context.cache.hit_ratio",
    ] {
        for (_, attrs) in telemetry.measurements(metric) {
            for marker in [KEY, PROMPT, REPLY, SERVED_MODEL] {
                assert!(
                    attrs.iter().all(|attr| {
                        !attr.key.as_str().contains(marker) && !attr.value.as_str().contains(marker)
                    }),
                    "{marker} in {metric}"
                );
            }
        }
    }
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    message_body(&requests[0], MODEL);
}
