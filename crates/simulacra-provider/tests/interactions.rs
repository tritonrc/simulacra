#![cfg(feature = "gemini")]

#[path = "interactions/history.rs"]
mod history;
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
#[path = "interactions/quiet.rs"]
mod quiet;
#[path = "interactions/stateless.rs"]
mod stateless;
#[path = "interactions/stream.rs"]
mod stream;
mod support;
#[path = "interactions/telemetry.rs"]
mod telemetry;

use rust_decimal::Decimal;
use serde_json::{Value, json};
use simulacra_provider::{ModelRef, Provider, ProviderError, ResolvedModel};
use simulacra_types::{FinishReason, ProviderResponse, ResourceBudget, ToolDefinition};
use support::{CannedResponse, FakeHttpClient, fresh_budget, user_message};

const KEY: &str = "s077-fixture-only-key";
const MODEL: &str = "gemini-2.5-flash";
const RESPONSE_MODEL: &str = "gemini-2.5-flash-001";
const PATH: &str = "/fixture/v1/interactions";

fn reference() -> ModelRef {
    format!("gemini/{MODEL}")
        .parse()
        .expect("Gemini model reference")
}

fn resolved(base: &str) -> ResolvedModel {
    native_telemetry::install();
    reference()
        .bind(&format!(" {KEY} "))
        .unwrap()
        .with_base_url(&format!("{base}/fixture/"))
        .unwrap()
}

fn usage() -> Value {
    json!({"total_input_tokens":20,"total_cached_tokens":7,"total_output_tokens":4,
        "total_thought_tokens":3,"total_tokens":27})
}

fn interaction(status: &str, steps: Vec<Value>) -> Value {
    json!({"id":"v1_fixture","object":"interaction","model":RESPONSE_MODEL,"status":status,
        "created":"2026-06-01T00:00:00Z","updated":"2026-06-01T00:00:00Z",
        "steps":steps,"usage":usage()})
}

fn text_step(kind: &str, text: &str) -> Value {
    json!({"type":kind,"content":[{"type":"text","text":text}]})
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"type":"function_call","id":id,"name":name,"arguments":arguments})
}

fn upstream(body: Value) -> FakeHttpClient {
    FakeHttpClient::new(CannedResponse::json(200, body))
}

fn text_upstream() -> FakeHttpClient {
    upstream(interaction(
        "completed",
        vec![text_step("model_output", "hello")],
    ))
}

fn wire(fake: &FakeHttpClient, index: usize) -> Value {
    let requests = fake.requests.lock().unwrap();
    let request = &requests[index];
    assert_eq!(request.path, PATH);
    assert_eq!(request.headers["x-goog-api-key"], KEY);
    for header in ["authorization", "x-api-key", "api-key"] {
        assert!(!request.headers.contains_key(header), "{header}");
    }
    assert!(request.headers["content-type"].starts_with("application/json"));
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["store"], false);
    assert!(body["previous_interaction_id"].is_null());
    assert!(!body.to_string().contains(KEY));
    body
}

fn assert_usage(reply: &ProviderResponse) {
    assert_eq!(reply.model, RESPONSE_MODEL);
    assert_eq!(reply.provider_response_id.as_deref(), Some("v1_fixture"));
    assert_eq!(reply.token_usage.input_tokens, 20);
    assert_eq!(reply.token_usage.cache_read_input_tokens, 7);
    assert_eq!(reply.token_usage.output_tokens, 7);
    assert_eq!(reply.token_usage.total(), 27);
}

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: format!("Run {name}"),
        input_schema: json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}),
    }
}

async fn chat(
    provider: &dyn Provider,
    budget: &mut ResourceBudget,
) -> Result<ProviderResponse, ProviderError> {
    provider.chat(&[user_message("hi")], &[], budget).await
}

async fn chat_stream(
    provider: &dyn Provider,
    budget: &mut ResourceBudget,
) -> Result<ProviderResponse, ProviderError> {
    chat_stream_with_tools(provider, &[], budget).await
}

async fn chat_stream_with_tools(
    provider: &dyn Provider,
    tools: &[ToolDefinition],
    budget: &mut ResourceBudget,
) -> Result<ProviderResponse, ProviderError> {
    provider
        .as_streaming()
        .unwrap()
        .chat_stream(
            &[user_message("hi")],
            tools,
            budget,
            &support::NullStreamSink,
        )
        .await
}

fn spent(budget: &ResourceBudget) -> (u64, u32, Decimal) {
    (budget.used_tokens, budget.used_turns, budget.used_cost)
}

#[tokio::test]
async fn explicit_model_profiles_and_budget_reach_the_v1_endpoint() {
    let reference = reference();
    assert_eq!(reference.model(), MODEL);
    assert_eq!(reference.provider_name(), "gemini");
    assert_eq!(reference.credential_key(), "GEMINI_API_KEY");
    assert!(reference.bind(" ").is_err());

    let fake = text_upstream();
    let model = resolved(&fake.base_url());
    assert_eq!(model.model(), MODEL);
    assert_eq!(model.provider_name(), "gemini");
    assert_eq!(model.profile().provider_name, "gemini");
    assert_eq!(model.side_call_limit(1), 1024);
    assert_eq!(model.side_call_limit(2048), 2048);
    let agent = model.agent();
    let side = model.side_call();
    assert_eq!(agent.profile(), Some(model.profile()));
    assert_eq!(side.profile(), Some(model.profile()));

    let mut budget = fresh_budget();
    budget.used_tokens = budget.max_tokens;
    let messages = [user_message("hi")];
    let tools = [tool("lookup")];
    for outcome in [
        chat(&*agent, &mut budget).await,
        agent
            .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
            .await,
        chat_stream(&*agent, &mut budget).await,
    ] {
        let error = outcome.unwrap_err();
        assert!(matches!(&error, ProviderError::BudgetExhausted(_)));
        assert!(error.rejected_usage().is_none());
    }
    assert!(fake.requests.lock().unwrap().is_empty());

    budget.used_tokens -= 19;
    let before = spent(&budget);
    let reply = chat(&*agent, &mut budget).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert_eq!(reply.message.content, "hello");
    assert_usage(&reply);
    assert_eq!(spent(&budget), before);
    assert_eq!(wire(&fake, 0)["generation_config"]["max_output_tokens"], 19);
    budget.max_tokens = 0;
    chat(&*side, &mut budget).await.unwrap();
    assert_eq!(
        wire(&fake, 1)["generation_config"].get("max_output_tokens"),
        model.profile().max_output_tokens.map(Value::from).as_ref()
    );
}

#[tokio::test]
async fn request_output_limit_caps_remaining_tokens_without_charging_the_budget() {
    let payload = interaction(
        "requires_action",
        vec![call("a", "lookup", json!({"q":"one"}))],
    );
    let buffered = upstream(payload.clone());
    let streamed = FakeHttpClient::new(stream::canned_turn(payload));
    let model = resolved(&buffered.base_url());
    let (agent, side) = (model.agent(), model.side_call());
    let streaming_agent = resolved(&streamed.base_url()).agent();
    let messages = [user_message("hi")];
    let tools = [tool("lookup")];
    let run_limit = 4_100_000;
    let ceiling = 65_536;

    for (index, (max_tokens, used_tokens, expected)) in [
        (0, 100_000, None),
        (run_limit, run_limit - (ceiling - 1), Some(ceiling - 1)),
        (run_limit, run_limit - ceiling, Some(ceiling)),
        (run_limit, 100_000, Some(ceiling)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut budget = fresh_budget();
        budget.max_tokens = max_tokens;
        budget.used_tokens = used_tokens;
        let before = serde_json::to_value(&budget).unwrap();

        let reply = agent.chat(&messages, &tools, &mut budget).await.unwrap();
        assert_usage(&reply);
        assert_eq!(serde_json::to_value(&budget).unwrap(), before, "ordinary");
        let reply = side
            .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
            .await
            .unwrap();
        assert_usage(&reply);
        assert_eq!(serde_json::to_value(&budget).unwrap(), before, "forced");
        let reply = chat_stream_with_tools(&*streaming_agent, &tools, &mut budget)
            .await
            .unwrap();
        assert_usage(&reply);
        assert_eq!(serde_json::to_value(&budget).unwrap(), before, "streamed");

        let expected = expected.map(Value::from);
        for (mode, fake, request_index) in [
            ("ordinary", &buffered, 2 * index),
            ("forced side call", &buffered, 2 * index + 1),
            ("streamed", &streamed, index),
        ] {
            let sent = wire(fake, request_index);
            assert_eq!(
                sent["generation_config"].get("max_output_tokens"),
                expected.as_ref(),
                "{mode} with token budget {max_tokens} and {used_tokens} used"
            );
        }
    }
}

#[tokio::test]
async fn buffered_and_streamed_terminal_outcomes_prevent_partial_tool_use() {
    let tools = [tool("lookup"), tool("other")];
    let text = text_step("model_output", "partial");
    let valid = call("a", "lookup", json!({"q":"one"}));
    let duplicate = call("a", "other", json!({}));
    let malformed = call("b", "other", json!("malformed-private-argument"));
    let mut missing_id = valid.clone();
    missing_id.as_object_mut().unwrap().remove("id");
    let failed = interaction("failed", vec![text.clone(), valid.clone()]);
    let mut blocked = failed.clone();
    // Synthetic compatibility diagnostic. Google does not specify a canonical safety URI.
    blocked["errors"] = json!([{"code":"safety","message":"Response blocked by a safety filter"}]);
    let mut blocked_without_usage = blocked.clone();
    blocked_without_usage
        .as_object_mut()
        .unwrap()
        .remove("usage");
    let mut opaque_fault = failed.clone();
    opaque_fault["errors"] = json!([{"code":"urn:fixture:opaque-fault","message":KEY}]);
    let invalid = [
        ("unknown", vec![text.clone()]),
        ("in_progress", vec![text.clone()]),
        ("requires_action", vec![text.clone()]),
        ("completed", vec![]),
        ("completed", vec![valid.clone(), missing_id]),
        ("completed", vec![valid.clone(), duplicate]),
        ("completed", vec![valid.clone(), malformed]),
        (
            "completed",
            vec![valid.clone(), json!({"type":"future_step"})],
        ),
    ]
    .map(|(status, steps)| (interaction(status, steps), None));
    for (case, (response, expected)) in invalid
        .into_iter()
        .chain([
            (failed, None),
            (opaque_fault, None),
            (
                interaction("incomplete", vec![text, valid]),
                Some(FinishReason::MaxTokens),
            ),
            (blocked, Some(FinishReason::Refusal)),
            (blocked_without_usage, Some(FinishReason::Refusal)),
        ])
        .enumerate()
    {
        for streaming in [false, true] {
            let fake = if streaming {
                FakeHttpClient::new(stream::canned_turn(response.clone()))
            } else {
                upstream(response.clone())
            };
            let agent = resolved(&fake.base_url()).agent();
            let mut budget = fresh_budget();
            let outcome = if streaming {
                chat_stream_with_tools(&*agent, &tools, &mut budget).await
            } else {
                agent.chat(&[user_message("hi")], &tools, &mut budget).await
            };
            let context = format!("terminal case {case}, streaming={streaming}");
            let finish = match outcome {
                Ok(reply) => {
                    assert!(reply.message.tool_calls.is_empty(), "{context}");
                    if response.get("usage").is_none() {
                        assert_eq!(reply.token_usage.total(), 0, "{context}");
                    }
                    Some(reply.finish_reason)
                }
                Err(error) => {
                    assert!(error.rejected_usage().is_none(), "{context}");
                    let rendered = format!("{error:?}");
                    assert!(!rendered.contains(KEY), "{context}");
                    assert!(
                        !rendered.contains("malformed-private-argument"),
                        "{context}"
                    );
                    None
                }
            };
            assert_eq!(finish, expected, "{context}");
            assert_eq!(fake.requests.lock().unwrap().len(), 1, "{context}");
        }
    }
}

#[tokio::test]
async fn buffered_completed_response_validates_usage() {
    for (case, usage) in [
        (
            "cache exceeds input",
            json!({"total_input_tokens":20,"total_cached_tokens":21,"total_output_tokens":4}),
        ),
        (
            "output plus thoughts overflows",
            json!({"total_input_tokens":0,"total_output_tokens":u64::MAX,"total_thought_tokens":1}),
        ),
    ] {
        let mut response = interaction("completed", vec![text_step("model_output", "hello")]);
        response["usage"] = usage;
        let fake = upstream(response);
        let agent = resolved(&fake.base_url()).agent();
        let error = chat(&*agent, &mut fresh_budget()).await.expect_err(case);
        assert!(error.rejected_usage().is_none(), "{case}");
    }

    let mut response = interaction("completed", vec![text_step("model_output", "hello")]);
    response["usage"] = json!({"total_input_tokens":20,"total_output_tokens":4});
    let fake = upstream(response);
    let agent = resolved(&fake.base_url()).agent();
    let reply = chat(&*agent, &mut fresh_budget()).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert_eq!(reply.token_usage.input_tokens, 20);
    assert_eq!(reply.token_usage.cache_read_input_tokens, 0);
    assert_eq!(reply.token_usage.output_tokens, 4);
    assert_eq!(reply.token_usage.total(), 24);
}

#[tokio::test]
async fn terminal_usage_requires_both_totals() {
    for status in ["completed", "incomplete"] {
        for usage in [
            None,
            Some(json!({})),
            Some(json!({"total_output_tokens":4})),
            Some(json!({"total_input_tokens":20})),
        ] {
            let mut response = interaction(status, vec![text_step("model_output", "hello")]);
            let fields = response.as_object_mut().unwrap();
            fields.remove("usage");
            if let Some(usage) = &usage {
                fields.insert("usage".into(), usage.clone());
            }
            for (streaming, canned) in [
                (false, CannedResponse::json(200, response.clone())),
                (true, stream::canned_turn(response)),
            ] {
                let fake = FakeHttpClient::new(canned);
                let agent = resolved(&fake.base_url()).agent();
                let mut budget = fresh_budget();
                let reply = if streaming {
                    chat_stream(&*agent, &mut budget).await
                } else {
                    chat(&*agent, &mut budget).await
                };
                assert!(
                    reply.is_err(),
                    "{status}, streaming={streaming}, usage={usage:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn interaction_diagnostics_classify_by_code_and_keep_messages_private() {
    use ProviderError::*;

    let output = vec![text_step("model_output", "hello")];
    let success = stream::canned_turn(interaction("completed", output.clone()));
    for (code, class, retryable) in [
        ("rate_limit_exceeded", "rate limit", true),
        ("urn:fixture:RESOURCE_EXHAUSTED", "rate limit", true),
        ("urn:fixture:INTERNAL", "server", true),
        ("unavailable", "server", true),
        ("https://example.test/errors/UNAVAILABLE", "server", true),
        ("invalid_argument", "bad request", false),
        ("unauthenticated", "auth", false),
        ("permission_denied", "auth", false),
        ("urn:fixture:UNAVAILABLE:opaque", "other", false),
    ] {
        let message = format!("RESOURCE_EXHAUSTED: {KEY} {}", "x".repeat(2048));
        let diagnostic = json!({"code":code,"message":message});
        let event = json!({"event_type":"error","error":diagnostic});
        let mut failed = interaction("failed", output.clone());
        failed["errors"] = json!([diagnostic]);
        let mut sse = format!("data: {event}\n\n").into_bytes();
        sse.extend_from_slice(&success.body);
        for (fixture, streaming, canned) in [
            ("buffered", false, CannedResponse::json(200, failed.clone())),
            ("interaction.completed", true, stream::canned_turn(failed)),
            ("error event", true, CannedResponse::sse(sse)),
        ] {
            let fake = FakeHttpClient::new(canned);
            let agent = resolved(&fake.base_url()).agent();
            let mut budget = fresh_budget();
            let result = if streaming {
                chat_stream(&*agent, &mut budget).await
            } else {
                chat(&*agent, &mut budget).await
            };
            let context = format!("{code}, {fixture}");
            let error = result.expect_err(&context);
            let actual = match &error {
                RateLimit { .. } => "rate limit",
                ServerError(_) => "server",
                BadRequest(_) => "bad request",
                AuthError(_) => "auth",
                Other(_) => "other",
                _ => "unexpected",
            };
            assert_eq!(actual, class, "{context}");
            assert_eq!(error.is_retryable(), retryable, "{context}");
            for rendered in [error.to_string(), format!("{error:?}")] {
                assert!(
                    rendered.len() < 1024 && !rendered.contains(KEY),
                    "{context}"
                );
            }
            assert_eq!(fake.requests.lock().unwrap().len(), 1, "{context}");
        }
    }
}

#[tokio::test]
async fn http_errors_are_typed_bounded_and_never_retried() {
    assert_redirect_stays_local().await;
    for status in [400, 401, 403, 429, 503] {
        let mut canned = CannedResponse::json(
            status,
            json!({"error":{
                "message":format!("{KEY} {}", "x".repeat(20_000))
            }}),
        );
        canned.headers.push(("retry-after".into(), "3".into()));
        let fake = FakeHttpClient::new(canned);
        let model = resolved(&fake.base_url())
            .with_base_url(&format!(
                "{}/fixture?token=endpoint-query-secret",
                fake.base_url()
            ))
            .unwrap();
        let error = chat(&*model.agent(), &mut fresh_budget())
            .await
            .unwrap_err();
        match (status, &error) {
            (400, ProviderError::BadRequest(_))
            | (401 | 403, ProviderError::AuthError(_))
            | (
                429,
                ProviderError::RateLimit {
                    retry_after_ms: Some(3000),
                },
            )
            | (503, ProviderError::ServerError(_)) => {}
            _ => panic!("unexpected classification for {status}: {error:?}"),
        }
        assert_eq!(error.is_retryable(), status >= 429);
        for rendered in [
            error.to_string(),
            format!("{error:?}"),
            format!("{model:?}"),
        ] {
            assert!(rendered.len() < 1024);
            assert!(!rendered.contains(KEY) && !rendered.contains("endpoint-query-secret"));
        }
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }
}

async fn assert_redirect_stays_local() {
    let target = text_upstream();
    let mut canned = CannedResponse::json(307, json!({}));
    canned
        .headers
        .push(("location".into(), format!("{}{PATH}", target.base_url())));
    let fake = FakeHttpClient::new(canned);
    assert!(
        chat(&*resolved(&fake.base_url()).agent(), &mut fresh_budget())
            .await
            .is_err()
    );
    wire(&fake, 0);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    assert!(target.requests.lock().unwrap().is_empty());
}
