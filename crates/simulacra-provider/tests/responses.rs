#![cfg(feature = "openai")]

#[path = "responses/cache.rs"]
mod cache;
#[path = "responses/errors.rs"]
mod errors;
#[path = "responses/history.rs"]
mod history;
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
#[path = "responses/stream.rs"]
mod stream;
mod support;
#[path = "responses/telemetry.rs"]
mod telemetry;

use serde_json::{Value, json};
use simulacra_provider::{ModelRef, Provider, ProviderError, ResolvedModel};
use simulacra_types::{
    FinishReason, Message, ProviderContentBlock, ProviderResponse, ProviderStreamSink, Role,
    ToolDefinition,
};
use support::{CannedResponse, FakeHttpClient, fresh_budget, user_message};

const MODEL: &str = "gpt-s076-requested";
const KEY: &str = "sk-s076-fixture-key";
const QUERY: &str = "s076-query-secret";
const RAW: &str = "s076-private-payload";

fn model_at(base: &str) -> ResolvedModel {
    named_model_at(base, MODEL)
}

fn named_model_at(base: &str, requested: &str) -> ResolvedModel {
    native_telemetry::install();
    let reference: ModelRef = format!("openai/{requested}")
        .parse()
        .expect("direct OpenAI route");
    assert_eq!(reference.credential_key(), "OPENAI_API_KEY");
    assert_eq!(reference.provider_name(), "openai");
    assert_eq!(reference.model(), requested);
    let model = reference
        .bind(&format!(" {KEY} "))
        .unwrap()
        .with_base_url(&format!("{base}/custom/?token={QUERY}"))
        .unwrap();
    assert_eq!(model.provider_name(), "openai");
    assert_eq!(model.model(), requested);
    assert_private(&format!("{model:?}"));
    model
}

fn assert_private(text: &str) {
    for secret in [KEY, QUERY, RAW] {
        assert!(!text.contains(secret), "fixture secret leaked");
    }
}

fn response(output: Value) -> Value {
    json!({
        "id":"resp_s076", "object":"response", "status":"completed", "model":"gpt-s076-actual",
        "output":output, "incomplete_details":null, "error":null,
        "usage":{"input_tokens":24,"input_tokens_details":{"cached_tokens":6},
                 "output_tokens":9,"output_tokens_details":{"reasoning_tokens":5},"total_tokens":33}
    })
}

fn text_item(text: &str) -> Value {
    json!({"type":"message","role":"assistant","id":"msg_s076","status":"completed",
           "content":[{"type":"output_text","text":text,"annotations":[]}]})
}

fn function(item: &str, call: &str, arguments: &str) -> Value {
    json!({"type":"function_call","id":item,"call_id":call,"name":"lookup",
           "arguments":arguments,"status":"completed"})
}

fn lookup() -> ToolDefinition {
    ToolDefinition {
        name: "lookup".into(),
        description: "Look up a record".into(),
        input_schema: json!({"type":"object","properties":{"id":{"type":"integer"},
                             "limit":{"type":"integer"}},"required":["id"]}),
    }
}

fn body(request: &support::CapturedRequest) -> Value {
    assert_eq!(request.path, format!("/custom/v1/responses?token={QUERY}"));
    assert_eq!(request.headers["authorization"], format!("Bearer {KEY}"));
    assert!(request.headers["content-type"].starts_with("application/json"));
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["store"], false);
    let include = body["include"].as_array().unwrap();
    assert!(include.contains(&json!("reasoning.encrypted_content")));
    for field in ["previous_response_id", "conversation"] {
        assert!(body.get(field).is_none_or(Value::is_null), "{field}");
    }
    body
}

async fn chat(agent: &dyn Provider) -> Result<ProviderResponse, ProviderError> {
    agent
        .chat(&[user_message("inspect")], &[lookup()], &mut fresh_budget())
        .await
}

async fn streaming(
    agent: &dyn Provider,
    sink: &dyn ProviderStreamSink,
) -> Result<ProviderResponse, ProviderError> {
    let streaming = agent.as_streaming().unwrap();
    let (messages, tools) = ([user_message("inspect")], [lookup()]);
    streaming
        .chat_stream(&messages, &tools, &mut fresh_budget(), sink)
        .await
}

fn assert_usage(reply: &ProviderResponse) {
    assert_eq!(reply.provider_response_id.as_deref(), Some("resp_s076"));
    assert_eq!(reply.model, "gpt-s076-actual");
    assert_eq!(reply.message.role, Role::Assistant);
    let usage = &reply.token_usage;
    assert_eq!(usage.input_tokens, 24);
    assert_eq!(usage.output_tokens, 9);
    assert_eq!(usage.cache_read_input_tokens, 6);
    assert_eq!(usage.total(), 33);
}

#[tokio::test]
async fn direct_agent_and_side_call_use_bound_credentials_and_caller_owned_budget() {
    let payload = response(json!([text_item("hi")]));
    let server = FakeHttpClient::new(CannedResponse::json(200, payload));
    let model = model_at(&server.base_url());
    let (agent, side) = (model.agent(), model.side_call());
    assert_eq!(model.profile().provider_name, "openai");
    assert_eq!(agent.profile(), Some(model.profile()));
    assert_eq!(side.profile(), Some(model.profile()));
    assert_eq!(model.side_call_limit(1), 1024);
    assert_eq!(model.side_call_limit(2048), 2048);

    let mut budget = fresh_budget();
    budget.used_tokens = budget.max_tokens;
    let messages = [user_message("hello")];
    let tools = [lookup()];
    for result in [
        agent.chat(&messages, &tools, &mut budget).await,
        side.chat(&messages, &tools, &mut budget).await,
        agent
            .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
            .await,
        agent
            .as_streaming()
            .unwrap()
            .chat_stream(&messages, &tools, &mut budget, &support::NullStreamSink)
            .await,
    ] {
        assert!(matches!(result, Err(ProviderError::BudgetExhausted(_))));
    }
    assert!(server.requests.lock().unwrap().is_empty());

    budget.used_tokens -= 17;
    for (client, limit) in [(agent, Some(17)), (side, None)] {
        if limit.is_none() {
            budget.max_tokens = 0;
        }
        let before = serde_json::to_value(&budget).unwrap();
        let reply = client.chat(&messages, &[], &mut budget).await.unwrap();
        assert_eq!(reply.finish_reason, FinishReason::EndTurn);
        assert_eq!(reply.message.content, "hi");
        assert_usage(&reply);
        assert_eq!(serde_json::to_value(&budget).unwrap(), before);
        let requests = server.requests.lock().unwrap();
        let sent = body(requests.last().unwrap());
        assert_eq!(
            sent.get("max_output_tokens"),
            limit.map(|limit| json!(limit)).as_ref()
        );
        assert!(sent["tools"].as_array().is_none_or(Vec::is_empty));
    }
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn request_output_limit_caps_remaining_tokens_without_charging_the_budget() {
    let payload = response(json!([function("fc_a", "call_a", r#"{"id":1}"#)]));
    let buffered = FakeHttpClient::new(CannedResponse::json(200, payload.clone()));
    let streamed = FakeHttpClient::new(CannedResponse::sse(stream::terminal(
        "response.completed",
        payload,
    )));
    let model = model_at(&buffered.base_url());
    let (agent, side) = (model.agent(), model.side_call());
    let streaming_agent = model_at(&streamed.base_url()).agent();
    let messages = [user_message("inspect")];
    let tools = [lookup()];
    let run_limit = 4_100_000;
    let ceiling = 16_384;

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
        let reply = streaming_agent
            .as_streaming()
            .unwrap()
            .chat_stream(&messages, &tools, &mut budget, &support::NullStreamSink)
            .await
            .unwrap();
        assert_usage(&reply);
        assert_eq!(serde_json::to_value(&budget).unwrap(), before, "streamed");

        let requests = buffered.requests.lock().unwrap();
        let streamed_requests = streamed.requests.lock().unwrap();
        let expected = expected.map(Value::from);
        for (mode, request) in [
            ("ordinary", &requests[2 * index]),
            ("forced side call", &requests[2 * index + 1]),
            ("streamed", &streamed_requests[index]),
        ] {
            assert_eq!(
                body(request).get("max_output_tokens"),
                expected.as_ref(),
                "{mode} with token budget {max_tokens} and {used_tokens} used"
            );
        }
    }
}

#[tokio::test]
async fn refusals_and_incomplete_responses_cannot_return_dispatchable_calls() {
    for (status, reason, expected) in [
        ("completed", None, Some(FinishReason::Refusal)),
        ("completed", None, None),
        (
            "incomplete",
            Some("content_filter"),
            Some(FinishReason::Refusal),
        ),
        (
            "incomplete",
            Some("max_output_tokens"),
            Some(FinishReason::MaxTokens),
        ),
    ] {
        let mut call = function("fc_a", "call_a", r#"{"id":1}"#);
        let mut output = vec![];
        if reason.is_some() {
            call["status"] = json!("incomplete");
            call["arguments"] = json!("{");
        } else if expected.is_some() {
            let mut refusal = text_item("");
            refusal["content"] = json!([{"type":"refusal","refusal":"Cannot do that"}]);
            output.push(refusal);
        } else {
            call["status"] = json!("incomplete");
        }
        output.push(call);
        let mut payload = response(json!(output));
        payload["status"] = json!(status);
        payload["incomplete_details"] =
            reason.map_or(Value::Null, |reason| json!({"reason":reason}));
        let server = FakeHttpClient::new(CannedResponse::json(200, payload));
        let result = chat(&*model_at(&server.base_url()).agent()).await;
        if let Some(expected) = expected {
            let reply = result.unwrap();
            assert_eq!(reply.finish_reason, expected);
            assert!(reply.message.tool_calls.is_empty());
        } else if let Ok(reply) = result {
            assert!(reply.message.tool_calls.is_empty());
        }
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}
