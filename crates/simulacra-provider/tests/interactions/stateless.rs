//! S101 — store:false may omit the interaction ID, never a function call ID.

use super::*;
use simulacra_types::{ProviderStreamEvent, ProviderStreamSink, TokenUsage};

const CARBON: &str = "gemini-4-carbon";
const SIGNATURE: &str = "cHJpdmF0ZS1zaWduYXR1cmU=";
const CALL_ID: &str = "call_42";

fn completed() -> Value {
    json!({"object":"interaction","model":CARBON,"status":"completed","usage":usage()})
}

fn assert_counts(usage: &TokenUsage) {
    assert_eq!(usage.input_tokens, 20);
    assert_eq!(usage.cache_read_input_tokens, 7);
    assert_eq!(usage.output_tokens, 7);
    assert_eq!(usage.total(), 27);
}

fn assert_stateless(reply: &ProviderResponse, reason: FinishReason, text: &str) {
    assert_eq!(reply.provider_response_id, None);
    assert_eq!(reply.model, CARBON);
    assert_eq!(reply.finish_reason, reason);
    assert_eq!(reply.message.content, text);
    assert_counts(&reply.token_usage);
}

fn invalid_ids() -> [Value; 4] {
    [Value::Null, json!(3), json!(""), json!(" \t")]
}

fn with_id(mut body: Value, id: Option<Value>) -> Value {
    if let Some(id) = id {
        body["id"] = id;
    }
    body
}

async fn buffered_text(id: Option<Value>) -> Result<ProviderResponse, ProviderError> {
    let mut body = with_id(completed(), id);
    body["steps"] = json!([text_step("model_output", "Hello")]);
    let fake = upstream(body);
    let agent = resolved(&fake.base_url()).agent();
    let outcome = chat(&*agent, &mut fresh_budget()).await;
    assert!(wire(&fake, 0).get("previous_interaction_id").is_none());
    outcome
}

#[tokio::test]
async fn buffered_text_only_allows_an_absent_or_nonblank_interaction_id() {
    for id in invalid_ids() {
        assert!(buffered_text(Some(id.clone())).await.is_err(), "{id}");
    }
    let reply = buffered_text(Some(json!(" opaque "))).await.unwrap();
    assert_eq!(reply.provider_response_id.as_deref(), Some(" opaque "));

    let reply = buffered_text(None).await.unwrap();
    assert_stateless(&reply, FinishReason::EndTurn, "Hello");
}

fn lookup() -> Value {
    call(CALL_ID, "lookup", json!({"q":"one"}))
}

async fn check_replay(reply: ProviderResponse, steps: &[Value]) {
    assert_stateless(&reply, FinishReason::ToolUse, "");
    let [call] = reply.message.tool_calls.as_slice() else {
        panic!("expected a single lookup");
    };
    assert_eq!(call.id, CALL_ID);
    assert_eq!(call.name, "lookup");
    assert_eq!(call.arguments, json!({"q":"one"}));
    let messages = [
        user_message("hi"),
        reply.message,
        history::result(CALL_ID, "found"),
    ];
    let fake = text_upstream();
    resolved(&fake.base_url())
        .agent()
        .chat(&messages, &[tool("lookup")], &mut fresh_budget())
        .await
        .unwrap();
    let body = wire(&fake, 0);
    assert!(body.get("previous_interaction_id").is_none());
    history::assert_replayed_turn(&body, steps);
    let result = history::steps(&body).last().unwrap();
    assert_eq!(result["type"], "function_result");
    assert_eq!(result["name"], "lookup");
    assert_eq!(result["call_id"], CALL_ID);
}

#[tokio::test]
async fn forced_tool_replays_private_signatures_in_order_with_the_call_id() {
    let steps = [
        json!({"type":"thought","signature":SIGNATURE}),
        json!({"type":"thought","signature":"c2Vjb25k"}),
        lookup(),
    ];
    let mut body = completed();
    body["status"] = json!("requires_action");
    body["steps"] = json!(steps);
    let fake = upstream(body);
    let reply = resolved(&fake.base_url())
        .side_call()
        .chat_forcing_tool(
            &[user_message("hi")],
            &[tool("lookup")],
            &mut fresh_budget(),
            "lookup",
        )
        .await
        .unwrap();
    assert!(wire(&fake, 0).get("previous_interaction_id").is_none());
    check_replay(reply, &steps).await;
}

// Carbon sends indexed steps, then final usage without repeating the steps.
fn stream_turn(
    created: Value,
    step: Value,
    delta: Value,
    stopped: bool,
    terminal: Value,
) -> FakeHttpClient {
    let mut events = vec![
        json!({"event_type":"interaction.created","interaction":created}),
        json!({"event_type":"interaction.status_update","status":"in_progress"}),
        json!({"event_type":"step.start","index":0,"step":{"type":"thought"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":SIGNATURE}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"step.start","index":1,"step":step}),
        json!({"event_type":"step.delta","index":1,"delta":delta}),
    ];
    if stopped {
        events.push(json!({"event_type":"step.stop","index":1}));
    }
    events.push(json!({"event_type":"interaction.completed","interaction":terminal}));
    let body: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    FakeHttpClient::new(CannedResponse::sse(body.into_bytes()))
}

fn created() -> Value {
    json!({"object":"interaction","model":CARBON})
}

async fn streamed_text(
    start: Option<Value>,
    end: Option<Value>,
) -> Result<ProviderResponse, ProviderError> {
    let fake = stream_turn(
        with_id(created(), start),
        json!({"type":"model_output"}),
        json!({"type":"text","text":"Hello"}),
        true,
        with_id(completed(), end),
    );
    let agent = resolved(&fake.base_url()).agent();
    let outcome = chat_stream(&*agent, &mut fresh_budget()).await;
    assert!(wire(&fake, 0).get("previous_interaction_id").is_none());
    outcome
}

#[tokio::test]
async fn streamed_text_does_not_need_ids_or_terminal_steps() {
    let reply = streamed_text(None, None).await.unwrap();
    assert_stateless(&reply, FinishReason::EndTurn, "Hello");
}

#[tokio::test]
async fn stream_requires_valid_creation_ids_to_match_the_terminal_id() {
    let id = Some(json!(" opaque "));
    for start in [None, id.clone()] {
        let reply = streamed_text(start, id.clone()).await.unwrap();
        assert_eq!(reply.provider_response_id.as_deref(), Some(" opaque "));
    }
    assert!(streamed_text(id.clone(), None).await.is_err());
    assert!(
        streamed_text(id.clone(), Some(json!("opaque")))
            .await
            .is_err()
    );
    for bad in invalid_ids() {
        assert!(
            streamed_text(None, Some(bad.clone())).await.is_err(),
            "completion {bad}"
        );
        assert!(
            streamed_text(Some(bad.clone()), id.clone()).await.is_err(),
            "creation {bad}"
        );
    }
}

#[tokio::test]
async fn stream_checks_the_required_completion_id_before_failure_diagnostics() {
    async fn run(code: &str, id: Option<Value>) -> Result<ProviderResponse, ProviderError> {
        let mut end = with_id(completed(), id);
        end["status"] = json!("failed");
        end["errors"] = json!([{"code":code}]);
        let fake = stream_turn(
            with_id(created(), Some(json!("a"))),
            json!({"type":"model_output"}),
            json!({"type":"text","text":"partial"}),
            true,
            end,
        );
        let agent = resolved(&fake.base_url()).agent();
        chat_stream(&*agent, &mut fresh_budget()).await
    }

    let limit = run("rate_limit_exceeded", Some(json!("a")))
        .await
        .unwrap_err();
    assert!(matches!(limit, ProviderError::RateLimit { .. }));
    assert!(limit.is_retryable());
    let refusal = run("safety", Some(json!("a"))).await.unwrap();
    assert_eq!(refusal.finish_reason, FinishReason::Refusal);
    assert_eq!(refusal.provider_response_id.as_deref(), Some("a"));

    for code in ["rate_limit_exceeded", "safety"] {
        for id in [None, Some(json!("b"))] {
            let case = format!("{code}, id={id:?}");
            let error = run(code, id).await.expect_err(&case);
            assert!(
                !matches!(error, ProviderError::RateLimit { .. }) && !error.is_retryable(),
                "{case}, got {error:?}"
            );
        }
    }
}

#[tokio::test]
async fn stream_rejects_conflicting_creation_ids_in_either_order() {
    async fn run(ids: &[&str]) -> Result<ProviderResponse, ProviderError> {
        let mut body = Vec::new();
        for id in ids {
            let start = with_id(created(), Some(json!(id)));
            let event = json!({"event_type":"interaction.created","interaction":start});
            body.extend_from_slice(format!("data: {event}\n\n").as_bytes());
        }
        let mut end = with_id(completed(), Some(json!("b")));
        end["steps"] = json!([text_step("model_output", "Hello")]);
        body.extend(stream::canned_turn(end).body);
        let fake = FakeHttpClient::new(CannedResponse::sse(body));
        let agent = resolved(&fake.base_url()).agent();
        chat_stream(&*agent, &mut fresh_budget()).await
    }

    let reply = run(&["b"]).await.unwrap();
    assert_eq!(reply.provider_response_id.as_deref(), Some("b"));
    assert_eq!(reply.message.content, "Hello");
    assert!(run(&["a", "b"]).await.is_err());
    assert!(run(&["b", "a"]).await.is_err());
}

struct PrivateThoughts;

impl ProviderStreamSink for PrivateThoughts {
    fn emit(&self, event: ProviderStreamEvent) {
        assert!(!format!("{event:?}").contains(SIGNATURE));
    }
}

async fn streamed_call(
    id: Option<Value>,
    stopped: bool,
    end: Value,
) -> Result<ProviderResponse, ProviderError> {
    let start = json!({"type":"function_call","name":"lookup"});
    let fake = stream_turn(
        created(),
        with_id(start, id),
        json!({"type":"arguments_delta","arguments":"{\"q\":\"one\"}"}),
        stopped,
        end,
    );
    let agent = resolved(&fake.base_url()).agent();
    let messages = [user_message("hi")];
    let tools = [tool("lookup")];
    agent
        .as_streaming()
        .unwrap()
        .chat_stream(&messages, &tools, &mut fresh_budget(), &PrivateThoughts)
        .await
}

#[tokio::test]
async fn streamed_call_requires_its_own_id_stop_and_usage_to_replay_the_signed_step() {
    for id in std::iter::once(None).chain(invalid_ids().map(Some)) {
        let result = streamed_call(id.clone(), true, completed()).await;
        assert!(result.is_err(), "call id {id:?}");
    }
    let mut missing_usage = completed();
    missing_usage.as_object_mut().unwrap().remove("usage");
    let call_id = Some(json!(CALL_ID));
    assert!(
        streamed_call(call_id.clone(), true, missing_usage)
            .await
            .is_err()
    );
    assert!(
        streamed_call(call_id.clone(), false, completed())
            .await
            .is_err()
    );

    let reply = streamed_call(call_id, true, completed()).await.unwrap();
    check_replay(
        reply,
        &[json!({"type":"thought","signature":SIGNATURE}), lookup()],
    )
    .await;
}

async fn terminal_outcomes(
    status: &str,
    code: Option<&str>,
    id: Option<Value>,
) -> [Result<ProviderResponse, ProviderError>; 2] {
    let mut body = with_id(completed(), id);
    body["status"] = json!(status);
    body["steps"] = json!([text_step("model_output", "partial"), lookup()]);
    if let Some(code) = code {
        body["errors"] = json!([{"code":code}]);
    }
    let buffered = upstream(body.clone());
    let streamed = FakeHttpClient::new(stream::canned_turn(body));
    let tools = [tool("lookup")];
    [
        resolved(&buffered.base_url())
            .agent()
            .chat(&[user_message("hi")], &tools, &mut fresh_budget())
            .await,
        chat_stream_with_tools(
            &*resolved(&streamed.base_url()).agent(),
            &tools,
            &mut fresh_budget(),
        )
        .await,
    ]
}

#[tokio::test]
async fn stateless_truncation_preserves_text_and_usage_without_authorizing_calls() {
    let outcomes = terminal_outcomes("incomplete", None, None).await;
    let [Ok(buffered), Ok(streamed)] = &outcomes else {
        panic!("expected truncated replies, got {outcomes:?}");
    };
    for reply in [buffered, streamed] {
        assert_stateless(reply, FinishReason::MaxTokens, "partial");
        assert!(reply.message.tool_calls.is_empty());
    }
}

#[tokio::test]
async fn stateless_safety_block_refuses_calls() {
    let outcomes = terminal_outcomes("failed", Some("safety"), None).await;
    let [Ok(buffered), Ok(streamed)] = &outcomes else {
        panic!("expected refusals, got {outcomes:?}");
    };
    for reply in [buffered, streamed] {
        assert_stateless(reply, FinishReason::Refusal, "");
        assert!(reply.message.tool_calls.is_empty());
    }
}

#[tokio::test]
async fn stateless_rate_limit_remains_retryable() {
    let outcomes = terminal_outcomes("failed", Some("rate_limit_exceeded"), None).await;
    for outcome in &outcomes {
        let error = outcome.as_ref().unwrap_err();
        assert!(
            matches!(error, ProviderError::RateLimit { .. }),
            "{outcomes:?}"
        );
        assert!(error.is_retryable());
    }
}

#[tokio::test]
async fn malformed_interaction_ids_fail_before_diagnostic_classification() {
    for code in ["rate_limit_exceeded", "safety"] {
        for id in invalid_ids() {
            let outcomes = terminal_outcomes("failed", Some(code), Some(id.clone())).await;
            for (mode, outcome) in ["buffered", "streamed"].into_iter().zip(outcomes) {
                let case = format!("{mode}, {code}, id={id}");
                let error = outcome.expect_err(&case);
                assert!(
                    !matches!(error, ProviderError::RateLimit { .. }) && !error.is_retryable(),
                    "{case}, got {error:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn omitted_interaction_id_does_not_relax_output_usage_model_or_call_checks() {
    let mut body = completed();
    body["steps"] = json!([lookup()]);
    let mut invalid = vec![];
    for field in ["model", "usage", "steps"] {
        let mut missing = body.clone();
        missing.as_object_mut().unwrap().remove(field);
        invalid.push(missing);
    }
    invalid.extend(invalid_ids().map(|id| with_id(body.clone(), Some(id))));
    for id in std::iter::once(None).chain(invalid_ids().map(Some)) {
        let mut bad_call = body.clone();
        let step = json!({"type":"function_call","name":"lookup","arguments":{"q":"one"}});
        bad_call["steps"][0] = with_id(step, id);
        invalid.push(bad_call);
    }
    let messages = [user_message("hi")];
    let tools = [tool("lookup")];
    for bad in invalid {
        let fake = upstream(bad.clone());
        let agent = resolved(&fake.base_url()).agent();
        for outcome in [
            agent.chat(&messages, &tools, &mut fresh_budget()).await,
            agent
                .chat_forcing_tool(&messages, &tools, &mut fresh_budget(), "lookup")
                .await,
        ] {
            let error = outcome.expect_err(&bad.to_string());
            assert!(error.rejected_usage().is_none());
        }
    }

    let fake = upstream(body);
    let agent = resolved(&fake.base_url()).agent();
    let reply = agent
        .chat(&messages, &tools, &mut fresh_budget())
        .await
        .unwrap();
    assert_stateless(&reply, FinishReason::ToolUse, "");
    assert_eq!(reply.message.tool_calls[0].id, CALL_ID);
    let error = chat(&*agent, &mut fresh_budget()).await.unwrap_err();
    assert_counts(
        error
            .rejected_usage()
            .expect("verified usage for an unoffered call"),
    );
}
