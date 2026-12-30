mod support;

use std::future::Future;
use std::pin::Pin;
#[cfg(feature = "anthropic")]
use std::sync::Mutex;

#[cfg(any(feature = "anthropic", feature = "openai"))]
use serde_json::{Value, json};
#[cfg(feature = "anthropic")]
use simulacra_provider::cache_breakpoint_before;
#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
use simulacra_provider::{ModelRef, ResolvedModel};
use simulacra_provider::{Provider, ProviderError};
#[cfg(any(feature = "anthropic", feature = "openai"))]
use simulacra_types::Role;
#[cfg(feature = "anthropic")]
use simulacra_types::{FinishReason, ProviderStreamEvent, ProviderStreamSink};
use simulacra_types::{Message, ProviderResponse, ResourceBudget, ToolDefinition};
use support::fresh_budget;
#[cfg(feature = "openai")]
use support::success_response_json;
#[cfg(any(feature = "anthropic", feature = "openai"))]
use support::{CannedResponse, FakeHttpClient, user_message};

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
const KEY: &str = "s075-fixture-key";
#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
const QUERY: &str = "s075-private-query";
#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
const DIRECT_PROVIDERS: &[(&str, &str)] = &[
    #[cfg(feature = "anthropic")]
    ("anthropic", "ANTHROPIC_API_KEY"),
    #[cfg(feature = "openai")]
    ("openai", "OPENAI_API_KEY"),
    #[cfg(feature = "gemini")]
    ("gemini", "GEMINI_API_KEY"),
];

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
#[test]
fn model_ref_parses_only_explicit_provider_and_safe_model_ids() {
    const INVALID_PROVIDER: &str = "s075-private-provider";
    let input = format!("{INVALID_PROVIDER}/claude-s075");
    let error = input.parse::<ModelRef>().unwrap_err();
    assert_private(error, &[INVALID_PROVIDER, "claude-s075"]);

    for &(provider, credential) in DIRECT_PROVIDERS {
        let reference: ModelRef = format!("{provider}/Claude_5.6:release-1").parse().unwrap();
        assert_eq!(reference.provider_name(), provider);
        assert_eq!(reference.model(), "Claude_5.6:release-1");
        assert_eq!(reference.credential_key(), credential);

        for input in [
            "",
            provider,
            &format!("{provider}/"),
            &format!("{provider}/ "),
            "/model",
        ] {
            assert!(input.parse::<ModelRef>().is_err(), "{input:?}");
        }
        for input in [
            "claude-s075",
            "unsupported/claude-s075",
            &format!(" {provider}/claude-s075"),
            &format!("{provider}/claude-s075 "),
            &format!("{provider}/claude-s075\n"),
            &format!("{provider}/claude-s075é"),
            &format!("{provider}/vendor/claude-s075"),
            &format!("{provider}/https://claude-s075.example/id"),
            "https://claude-s075.example/id",
            &format!("{provider}/model?token=claude-s075"),
        ] {
            let error = input
                .parse::<ModelRef>()
                .expect_err("invalid model reference");
            assert_private(error, &["claude-s075"]);
        }
    }
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
#[test]
fn binding_and_legacy_constructors_validate_and_keep_secrets_private() {
    let suffix = "s075-private-key-tail";
    let url = format!("https://gateway.example/v1?token={QUERY}");
    let mut models = Vec::new();
    for &(provider, _) in DIRECT_PROVIDERS {
        let reference: ModelRef = format!("{provider}/claude-sonnet-5").parse().unwrap();
        assert!(reference.bind(" \t").is_err());
        for control in ["\r", "\n", "\r\n", "\t", "\0", "\u{7f}"] {
            let key = format!(" \t{KEY}{control}{suffix} \t");
            let error = reference
                .bind(&key)
                .err()
                .unwrap_or_else(|| panic!("binder accepted embedded {control:?}"));
            assert_private(error, &[KEY, suffix]);
        }
        let bound = reference.bind(KEY).unwrap().clone();
        assert_eq!(bound.model(), reference.model());
        models.push(bound.clone().with_base_url(&url).unwrap());
        models.push(bound);
    }

    #[cfg(any(feature = "anthropic", feature = "openai"))]
    let key_with_nul = format!("{KEY}\0{suffix}");
    #[cfg(feature = "anthropic")]
    {
        let anthropic = ResolvedModel::anthropic("anthropic/claude-haiku-4-5[1m]", KEY).unwrap();
        assert_eq!(anthropic.model(), "anthropic/claude-haiku-4-5[1m]");
        assert_eq!(anthropic.provider_name(), "anthropic");
        models.push(anthropic.with_base_url(&url).unwrap());
        assert_private(ResolvedModel::anthropic(" ", KEY).unwrap_err(), &[KEY]);
        assert!(ResolvedModel::anthropic("model", " ").is_err());
        assert_private(
            ResolvedModel::anthropic("model", &key_with_nul).unwrap_err(),
            &[KEY, suffix],
        );
    }
    #[cfg(feature = "openai")]
    {
        let gateway = ResolvedModel::gateway("vendor/model", KEY, &url, None, None).unwrap();
        assert_eq!(gateway.model(), "vendor/model");
        assert_eq!(gateway.provider_name(), "openai_gateway");
        models.push(gateway);
    }
    for model in &models {
        let debug = format!("{model:?}");
        assert!(!debug.contains(KEY) && !debug.contains(QUERY));
    }

    #[cfg(feature = "openai")]
    for (model, key, context, image) in [
        (" ", KEY, None, None),
        ("model", " ", None, None),
        ("model", key_with_nul.as_str(), None, None),
        ("model", KEY, Some(0), None),
        ("model", KEY, None, Some(0)),
    ] {
        let error = ResolvedModel::gateway(model, key, &url, context, image).unwrap_err();
        assert_private(error, &[KEY, QUERY, suffix]);
    }

    for url in [
        "http://?token=s075-private-query",
        "invalid-s075-url?token=s075-private-query",
        "ftp://gateway.example/v1?token=s075-private-query",
        "https://s075-user:s075-password@gateway.example/v1?token=s075-private-query",
        "https:/v1/x://y",
        "https:///gateway.example/v1",
        "https://@gateway.example/v1",
        r"https://\gateway.example/v1",
        r"https://gateway.example\v1",
    ] {
        let secrets = [KEY, QUERY, url, "s075-user", "s075-password"];
        #[cfg(feature = "openai")]
        {
            let error = ResolvedModel::gateway("vendor/model", KEY, url, None, None).unwrap_err();
            assert_private(error, &secrets);
        }
        for model in &models {
            assert_private(model.clone().with_base_url(url).unwrap_err(), &secrets);
        }
    }
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
#[test]
fn factory_exposes_matching_profiles_fresh_clients_and_side_call_limits() {
    #[cfg(feature = "openai")]
    for (window, image, target) in [
        (Some(101), Some(768), Some(80)),
        (Some(u64::MAX - 1), None, Some(14_757_395_258_967_641_291)),
        (Some(1), None, Some(1)),
        (None, None, None),
    ] {
        let model = ResolvedModel::gateway(
            "vendor/model",
            KEY,
            "https://gateway.example",
            window,
            image,
        )
        .unwrap();
        for profile in [
            model.profile(),
            model.agent().profile().unwrap(),
            model.side_call().profile().unwrap(),
        ] {
            assert_eq!(profile.provider_name, "openai_gateway");
            assert_eq!(profile.context_token_limit, target);
            assert_eq!(profile.image_tokens, image);
            assert_eq!(profile.max_output_tokens, None);
        }
        assert_eq!(model.side_call_limit(0), 1024_u64);
        assert_eq!(model.side_call_limit(2048), 2048_u64);
        assert_fresh_clients(&model);
    }

    #[cfg(feature = "anthropic")]
    {
        let model = ResolvedModel::anthropic("claude-sonnet-5", KEY).unwrap();
        let side = model.side_call().profile().unwrap();
        assert_eq!(side.provider_name, "anthropic");
        assert_eq!(side.max_output_tokens, Some(8192));
        assert_eq!(model.side_call_limit(0), 1_u64);
        assert_eq!(model.side_call_limit(2048), 2048_u64);
        assert_fresh_clients(&model);
    }
    #[cfg(any(feature = "openai", feature = "gemini"))]
    let check_side_call = |provider: &str, route: &str| {
        let model = route.parse::<ModelRef>().unwrap().bind(KEY).unwrap();
        let side = model.side_call().profile().unwrap();
        assert_eq!(side.provider_name, provider);
        assert_eq!(side.max_output_tokens, None);
        assert_eq!(model.side_call_limit(0), 1024_u64);
        assert_eq!(model.side_call_limit(2048), 2048_u64);
        assert_fresh_clients(&model);
    };
    #[cfg(feature = "openai")]
    check_side_call("openai", "openai/gpt-5");
    #[cfg(feature = "gemini")]
    check_side_call("gemini", "gemini/gemini-3");
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
fn assert_fresh_clients(model: &ResolvedModel) {
    let (agent, second_agent) = (model.agent(), model.agent());
    let (side, second_side) = (model.side_call(), model.side_call());
    assert!(!std::ptr::addr_eq(&*agent, &*second_agent));
    assert!(!std::ptr::addr_eq(&*side, &*second_side));
    assert!(agent.as_streaming().is_some());
}

#[cfg(feature = "anthropic")]
#[tokio::test(flavor = "current_thread")]
async fn anthropic_agent_policy_reaches_the_wire_for_each_model_family() {
    const HISTORY_BETA: &str = "thinking-binding-controls-2026-08-01";
    let fake = anthropic_upstream();
    let messages = [user_message("hi")];
    let cases = [
        ("claude-fable-5-2", 128_000, Some(400_000), true),
        ("claude-fable-5.2", 128_000, Some(400_000), true),
        ("claude-haiku-5-5", 128_000, Some(160_000), false),
        ("claude-mythos-5-2", 128_000, Some(400_000), true),
        (
            "anthropic/claude-opus-5-6-20260901",
            128_000,
            Some(400_000),
            true,
        ),
        ("anthropic/claude-opus-5.6", 128_000, Some(400_000), true),
        ("claude-opus-5-6:beta", 128_000, Some(400_000), true),
        ("us.anthropic.claude-opus-5-6", 128_000, Some(400_000), true),
        ("claude-opus-5.60", 128_000, Some(400_000), false),
        (
            "anthropic/claude-opus-5@20260101",
            128_000,
            Some(400_000),
            false,
        ),
        ("claude-sonnet-5-6-20260901", 128_000, Some(400_000), true),
        ("claude-sonnet-5.6.1", 128_000, Some(400_000), true),
        ("claude-opus-5-5", 128_000, Some(400_000), false),
        ("claude-sonnet-5", 128_000, Some(400_000), false),
        ("claude-haiku-4-5[1m]", 64_000, Some(400_000), false),
        ("claude-sonnet-4-5", 64_000, Some(160_000), false),
        (
            "us.anthropic.claude-sonnet-4-5",
            64_000,
            Some(160_000),
            false,
        ),
        ("custom-alias", 64_000, None, false),
    ];
    let url = fake.base_url();
    let mut budget = fresh_budget();
    budget.max_tokens = 0;
    let mut failures = Vec::new();
    for (index, (id, cap, target, edits)) in cases.iter().copied().enumerate() {
        let model = ResolvedModel::anthropic(id, KEY).unwrap();
        let model = model.with_base_url(&url).unwrap();
        let agent = model.agent();
        let profiles = [model.profile(), agent.profile().unwrap()];
        assert_eq!(profiles[0].image_tokens, profiles[1].image_tokens);
        for (source, profile) in ["resolved model", "agent"].into_iter().zip(profiles) {
            assert_eq!(profile.provider_name, "anthropic");
            let actual = (profile.context_token_limit, profile.max_output_tokens);
            let expected = (target, Some(cap));
            if actual != expected {
                failures.push(format!(
                    "{id} {source} profile (context target, output cap): expected {expected:?}, got {actual:?}"
                ));
            }
        }

        agent.chat(&messages, &[], &mut budget).await.unwrap();
        let requests = fake.requests.lock().unwrap();
        let request = &requests[index];
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], id);
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}), "{id}");
        let beta = request.headers.get("anthropic-beta").map(String::as_str);
        let thinking =
            json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}});
        let actual = (body["max_tokens"].as_u64(), beta, body.get("thinking"));
        let expected = (
            Some(u64::from(cap)),
            edits.then_some(HISTORY_BETA),
            edits.then_some(&thinking),
        );
        if actual != expected {
            failures.push(format!(
                "{id} request (max_tokens, anthropic-beta, thinking): expected {expected:?}, got {actual:?}"
            ));
        }
    }
    assert_eq!(fake.requests.lock().unwrap().len(), cases.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(feature = "anthropic")]
#[tokio::test(flavor = "current_thread")]
async fn only_streaming_agent_calls_opt_in_to_anthropic_sse() {
    let fake = FakeHttpClient::responding(|request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        if body["stream"] == json!(true) {
            CannedResponse::sse(ANTHROPIC_SSE.to_vec())
        } else {
            anthropic_json_reply()
        }
    });
    let reference: ModelRef = "anthropic/claude-mythos-5".parse().unwrap();
    let model = reference
        .bind(&format!(" \t\r\n{KEY}\r\n "))
        .unwrap()
        .with_base_url(&format!("{}/custom/v1///?token={QUERY}", fake.base_url()))
        .unwrap();
    let agent = model.agent();
    let messages = [
        user_message("hi"),
        Message {
            role: Role::Assistant,
            ..user_message("stable answer")
        },
        Message {
            provider_content: vec![cache_breakpoint_before()],
            ..user_message("new context")
        },
    ];
    let tools = [ToolDefinition {
        name: "lookup".into(),
        description: "Look up a record".into(),
        input_schema: json!({"type":"object"}),
    }];
    let mut budget = fresh_budget();
    budget.used_tokens = 90_000;
    agent.chat(&messages, &tools, &mut budget).await.unwrap();
    let reply = force(&*agent, &messages, &tools, &mut budget)
        .await
        .unwrap();
    assert_eq!(reply.token_usage.input_tokens, 5);
    assert_eq!(reply.token_usage.output_tokens, 3);
    let events = StreamEvents::default();
    let streamed_reply = agent
        .as_streaming()
        .expect("bound agent supports streaming")
        .chat_stream(&messages, &tools, &mut budget, &events)
        .await
        .unwrap();
    let side = model.side_call();
    side.chat(&messages, &tools, &mut budget).await.unwrap();
    assert_eq!(budget.used_tokens, 90_000);

    let path = format!("/custom/v1/v1/messages?token={QUERY}");
    let [plain, mut forced, mut streamed, side] = request_bodies(&fake, &path, ("x-api-key", KEY));
    assert!(plain.get("stream").is_none(), "ordinary chat");
    assert!(forced.get("stream").is_none(), "forced tool chat");
    assert_eq!(plain["model"], "claude-mythos-5");
    assert_eq!(plain["max_tokens"], 10_000);
    let mut expected_tools = json!([{
        "name":"lookup","description":"Look up a record","input_schema":{"type":"object"}
    }]);
    assert_eq!(side["tools"], expected_tools);
    let ephemeral = json!({"type":"ephemeral"});
    expected_tools[0]["cache_control"] = ephemeral.clone();
    assert_eq!(plain["tools"], expected_tools);
    assert_eq!(
        forced.as_object_mut().unwrap().remove("tool_choice"),
        Some(json!({"type":"tool","name":"lookup"}))
    );
    assert_eq!(forced, plain);
    assert_eq!(side["max_tokens"], 8192);
    for field in ["cache_control", "thinking", "tool_choice", "stream"] {
        assert!(side.get(field).is_none(), "{field}");
    }
    assert!(
        !fake.requests.lock().unwrap()[3]
            .headers
            .contains_key("anthropic-beta")
    );
    assert_eq!(streamed["cache_control"], ephemeral);
    assert_eq!(
        streamed["messages"][1]["content"][0]["cache_control"],
        ephemeral
    );
    assert_eq!(
        streamed.as_object_mut().unwrap().remove("stream"),
        Some(json!(true)),
        "bound agent must request SSE with a JSON boolean"
    );
    assert_eq!(streamed, plain, "only stream should change");
    assert_eq!(
        events.0.into_inner().unwrap(),
        [
            ProviderStreamEvent::TextDelta {
                text: "Hello".into()
            },
            ProviderStreamEvent::TextDelta {
                text: ", stream!".into()
            },
        ]
    );
    assert_eq!(streamed_reply.message.content, "Hello, stream!");
    assert_eq!(
        streamed_reply.provider_response_id.as_deref(),
        Some("msg_s089")
    );
    assert_eq!(streamed_reply.token_usage.input_tokens, 11);
    assert_eq!(streamed_reply.token_usage.output_tokens, 7);
    assert_eq!(streamed_reply.finish_reason, FinishReason::EndTurn);
}

#[cfg(feature = "anthropic")]
const ANTHROPIC_SSE: &[u8] = br#"event: message_start
data: {"type":"message_start","message":{"id":"msg_s089","type":"message","role":"assistant","model":"fixture","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":", stream!"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":7}}

event: message_stop
data: {"type":"message_stop"}

"#;

#[cfg(feature = "anthropic")]
#[derive(Default)]
struct StreamEvents(Mutex<Vec<ProviderStreamEvent>>);

#[cfg(feature = "anthropic")]
impl ProviderStreamSink for StreamEvents {
    fn emit(&self, event: ProviderStreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[cfg(feature = "anthropic")]
#[tokio::test(flavor = "current_thread")]
async fn streaming_agent_still_accepts_a_buffered_anthropic_reply() {
    let fake = anthropic_upstream();
    let reference: ModelRef = "anthropic/claude-mythos-5".parse().unwrap();
    let agent = reference
        .bind(KEY)
        .unwrap()
        .with_base_url(&fake.base_url())
        .unwrap()
        .agent();
    let events = StreamEvents::default();
    let reply = agent
        .as_streaming()
        .expect("bound agent supports streaming")
        .chat_stream(&[user_message("hi")], &[], &mut fresh_budget(), &events)
        .await
        .unwrap();

    let [request] = request_bodies(&fake, "/v1/messages", ("x-api-key", KEY));
    assert_eq!(request.get("stream"), Some(&json!(true)));
    assert!(events.0.into_inner().unwrap().is_empty());
    assert_eq!(reply.message.content, "hi");
    assert_eq!(reply.provider_response_id.as_deref(), Some("msg_s075"));
    assert_eq!(reply.token_usage.input_tokens, 5);
    assert_eq!(reply.token_usage.output_tokens, 3);
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
}

#[cfg(feature = "anthropic")]
fn anthropic_upstream() -> FakeHttpClient {
    FakeHttpClient::new(anthropic_json_reply())
}

#[cfg(feature = "anthropic")]
fn anthropic_json_reply() -> CannedResponse {
    CannedResponse::json(
        200,
        json!({
            "id":"msg_s075", "type":"message", "role":"assistant", "model":"fixture",
            "content":[{"type":"text","text":"hi"}], "stop_reason":"end_turn",
            "usage":{"input_tokens":5,"output_tokens":3}
        }),
    )
}

#[cfg(feature = "openai")]
#[tokio::test(flavor = "current_thread")]
async fn gateway_forcing_merges_into_a_leading_system_message_or_prepends_one() {
    let fake = FakeHttpClient::new(CannedResponse::json(200, success_response_json("stop")));
    let url = format!("{}/api/v1/?token={QUERY}", fake.base_url());
    let model =
        ResolvedModel::gateway("vendor/model", &format!(" {KEY} "), &url, None, None).unwrap();
    let agent = model.agent();
    let first = Message {
        role: Role::System,
        ..user_message("First instruction.")
    };
    let second = Message {
        role: Role::System,
        ..user_message("Second instruction.")
    };
    let messages = [first, user_message("hi"), second];
    let user_only = &messages[1..2];

    let mut budget = fresh_budget();
    budget.used_tokens = 99_980;
    agent.chat(&messages, &[], &mut budget).await.unwrap();
    let reply = force(&*agent, &messages, &[], &mut budget).await.unwrap();
    assert_eq!(reply.token_usage.input_tokens, 5);
    assert_eq!(reply.token_usage.output_tokens, 3);
    assert_eq!(budget.used_tokens, 99_980);
    force(&*agent, &messages[1..], &[], &mut budget)
        .await
        .unwrap();
    budget.max_tokens = 0;
    force(&*model.side_call(), user_only, &[], &mut budget)
        .await
        .unwrap();
    let hint = [Message::request_hint("Check the current record.")];
    force(&*agent, &hint, &[], &mut budget).await.unwrap();
    budget.max_tokens = budget.used_tokens;
    let exhausted = force(&*agent, &messages, &[], &mut budget).await;
    assert!(matches!(exhausted, Err(ProviderError::BudgetExhausted(_))));

    let path = format!("/api/v1/chat/completions?token={QUERY}");
    let auth = format!("Bearer {KEY}");
    let [
        mut ordinary,
        merged,
        prepended_with_later_system,
        prepended_user_only,
        forced_with_hint,
    ] = request_bodies(&fake, &path, ("authorization", &auth));
    assert_eq!(ordinary["model"], "vendor/model");
    assert_eq!(ordinary["max_completion_tokens"], 20);
    assert_eq!(
        ordinary["messages"],
        json!([
            {"role":"system","content":"First instruction."}, {"role":"user","content":"hi"},
            {"role":"system","content":"Second instruction."}
        ])
    );
    let instruction = "Respond only by calling the `lookup` tool.";
    ordinary["messages"][0]["content"] = json!(format!("First instruction.\n\n{instruction}"));
    assert_eq!(merged, ordinary);
    assert_eq!(
        prepended_with_later_system["messages"],
        json!([
            {"role":"system","content":instruction}, {"role":"user","content":"hi"},
            {"role":"system","content":"Second instruction."}
        ])
    );
    assert_eq!(
        prepended_user_only["messages"],
        json!([
            {"role":"system","content":instruction}, {"role":"user","content":"hi"}
        ])
    );
    assert!(prepended_user_only.get("max_completion_tokens").is_none());
    assert_eq!(
        forced_with_hint["messages"],
        json!([
            {"role":"system","content":instruction},
            {"role":"user","content":"[Note from the agent runtime for this step only, not from the user]\nCheck the current record."}
        ])
    );

    let rejecting = FakeHttpClient::new(CannedResponse::json(
        400,
        json!({"error": {"message": format!("invalid tool for {KEY}")}}),
    ));
    let override_url = format!("{}/replacement/v1?token={QUERY}", rejecting.base_url());
    let overridden = model.with_base_url(&override_url).unwrap().agent();
    let error = force(&*overridden, user_only, &[], &mut fresh_budget())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ProviderError::BadRequest(message) if message.contains("invalid tool"))
    );
    assert!(!error.is_retryable());
    assert_private(error, &[KEY]);
    let expected_path = format!("/replacement/v1/chat/completions?token={QUERY}");
    let [rejected] = request_bodies(&rejecting, &expected_path, ("authorization", &auth));
    assert_eq!(rejected["messages"], prepended_user_only["messages"]);
    assert_eq!(fake.requests.lock().unwrap().len(), 5);
}

struct ExternalProvider;

impl Provider for ExternalProvider {
    fn chat<'a>(
        &'a self,
        _: &'a [Message],
        _: &'a [ToolDefinition],
        _: &'a mut ResourceBudget,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        panic!("unsupported forced-tool calls must never fall back to ordinary chat")
    }
}

#[tokio::test(flavor = "current_thread")]
async fn external_provider_defaults_to_no_profile_and_explicitly_unsupported_forcing() {
    let provider: &dyn Provider = &ExternalProvider;
    assert!(provider.profile().is_none());
    let error = force(provider, &[], &[], &mut fresh_budget())
        .await
        .unwrap_err();
    let message = error.to_string().to_lowercase();
    assert!(message.contains("unsupported") || message.contains("not supported"));
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
fn assert_private(error: impl std::fmt::Display + std::fmt::Debug, secrets: &[&str]) {
    for (rendering, text) in [
        ("Display", error.to_string()),
        ("Debug", format!("{error:?}")),
    ] {
        assert!(
            secrets.iter().all(|secret| !text.contains(secret)),
            "{rendering} disclosed invalid input or a secret"
        );
    }
}

async fn force(
    provider: &dyn Provider,
    messages: &[Message],
    tools: &[ToolDefinition],
    budget: &mut ResourceBudget,
) -> Result<ProviderResponse, ProviderError> {
    provider
        .chat_forcing_tool(messages, tools, budget, "lookup")
        .await
}

#[cfg(any(feature = "anthropic", feature = "openai"))]
fn request_bodies<const N: usize>(
    fake: &FakeHttpClient,
    path: &str,
    (header, value): (&str, &str),
) -> [Value; N] {
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), N);
    std::array::from_fn(|i| {
        let request = &requests[i];
        assert_eq!(request.path, path);
        assert_eq!(request.headers[header], value);
        serde_json::from_slice(&request.body).expect("captured request body is JSON")
    })
}
