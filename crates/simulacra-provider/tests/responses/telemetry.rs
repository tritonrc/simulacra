use super::*;
use native_telemetry::{Capture, capture};

const MODELS: [&str; 3] = ["gpt-s076-buffered", "gpt-s076-forced", "gpt-s076-streamed"];
const DURATION: &str = "gen_ai.client.operation.duration";

pub(super) async fn call(
    mode: &str,
    agent: &dyn Provider,
) -> Result<ProviderResponse, ProviderError> {
    match mode {
        "buffered" => chat(agent).await,
        "forced" => {
            agent
                .chat_forcing_tool(
                    &[user_message("inspect")],
                    &[lookup()],
                    &mut fresh_budget(),
                    "lookup",
                )
                .await
        }
        "streamed" => streaming(agent, &support::NullStreamSink).await,
        _ => unreachable!("unknown fixture mode: {mode}"),
    }
}

pub(super) const MODES: [&str; 3] = ["buffered", "forced", "streamed"];

#[tokio::test(flavor = "current_thread")]
async fn all_call_modes_emit_chat_spans_and_metrics_for_the_requested_model() {
    const ID_MARKER: &str = "s088-private-response-id";
    const MODEL_MARKER: &str = "s088-private-openai-model";
    let id = format!("resp_{ID_MARKER}_{KEY}");
    let actual_model = format!("gpt-sk-{MODEL_MARKER}");
    for (mode, model) in MODES.into_iter().zip(MODELS) {
        let (mut output, finish) = if mode == "buffered" {
            let mut output = response(json!([text_item("Partial answer")]));
            output["status"] = json!("incomplete");
            output["incomplete_details"] = json!({"reason":"max_output_tokens"});
            (output, FinishReason::MaxTokens)
        } else {
            (
                response(json!([function("fc_a", "call_a", r#"{"id":1}"#)])),
                FinishReason::ToolUse,
            )
        };
        output["id"] = json!(id);
        output["model"] = json!(actual_model);
        let canned = if mode == "streamed" {
            let created = json!({
                "id": id, "model": actual_model, "object": "response",
                "status": "in_progress", "output": [], "usage": null
            });
            let sse = stream::event("response.created", 0, json!({"response": created}))
                + &stream::event("response.completed", 1, json!({"response": output}));
            CannedResponse::sse(sse.into_bytes())
        } else {
            CannedResponse::json(200, output)
        };
        let server = FakeHttpClient::new(canned);
        let agent = named_model_at(&server.base_url(), model).agent();
        let (reply, recorded) = capture(call(mode, &*agent)).await;
        let request = server.first_request();
        assert_eq!(server.requests.lock().unwrap().len(), 1, "{mode}");
        assert_eq!(request.path, format!("/custom/v1/responses?token={QUERY}"));
        assert_eq!(request.headers["authorization"], format!("Bearer {KEY}"));
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], model, "{mode}");
        assert_eq!(body["stream"] == true, mode == "streamed", "{mode}");
        if mode == "forced" {
            assert_eq!(
                body["tool_choice"],
                json!({"type":"function","name":"lookup"})
            );
        }

        let reply = reply.unwrap();
        assert_eq!(
            reply.provider_response_id.as_deref(),
            Some(id.as_str()),
            "{mode}"
        );
        assert_eq!(reply.model, actual_model, "{mode}");
        assert_eq!(reply.finish_reason, finish, "{mode}");
        assert_eq!(reply.token_usage.total(), 33, "{mode}");
        if mode == "buffered" {
            assert_eq!(reply.message.content, "Partial answer");
        } else {
            let [tool] = reply.message.tool_calls.as_slice() else {
                panic!("{mode}: expected one lookup call");
            };
            assert_eq!(tool.name, "lookup", "{mode}");
            assert_eq!(tool.arguments, json!({"id":1}), "{mode}");
        }
        recorded.assert_usage("openai", model, [24, 9, 6], finish.as_raw());
        recorded
            .assert_response_metadata_private(&[KEY, QUERY, RAW, ID_MARKER, MODEL_MARKER], mode);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn http_errors_are_typed_scrubbed_logged_and_never_retried_internally() {
    for (status, level, error_type, expected) in [
        (
            400,
            "ERROR",
            "bad_request",
            ProviderError::BadRequest(String::new()),
        ),
        (
            401,
            "ERROR",
            "auth",
            ProviderError::AuthError(String::new()),
        ),
        (
            429,
            "WARN",
            "rate_limit",
            ProviderError::RateLimit {
                retry_after_ms: Some(7000),
            },
        ),
        (
            503,
            "WARN",
            "server_error",
            ProviderError::ServerError(String::new()),
        ),
    ] {
        let mut canned = CannedResponse::json(
            status,
            json!({"error":{"message":format!("upstream echoed {KEY} {QUERY} {RAW}")},
                "usage":{"input_tokens":24,"output_tokens":9}}),
        );
        if status == 429 {
            canned.headers.push(("retry-after".into(), "7".into()));
        }
        for mode in MODES {
            let error = observed_error(mode, canned.clone(), level, error_type).await;
            assert_eq!(error.is_retryable(), status >= 429, "{status} {mode}");
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{status} {mode}"
            );
            if let ProviderError::RateLimit { retry_after_ms } = error {
                assert_eq!(retry_after_ms, Some(7000), "{mode}");
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn failed_responses_distinguish_server_errors_from_overload() {
    let failure = |code| json!({"code":code,"message":format!("{KEY} {QUERY} {RAW}")});
    let mut failed = response(json!([function("fc_a", "call_a", r#"{"id":1}"#)]));
    failed["status"] = json!("failed");
    failed["error"] = failure("server_error");
    for (mode, canned) in [
        ("buffered", CannedResponse::json(200, failed.clone())),
        (
            "streamed",
            stream::after_call_delta(stream::terminal("response.failed", failed.clone())),
        ),
    ] {
        let error = observed_error(mode, canned, "WARN", "server_error").await;
        assert!(matches!(error, ProviderError::ServerError(_)), "{error:?}");
        assert!(error.is_retryable());
    }

    failed["error"] = failure("overloaded");
    let error = observed_error(
        "streamed",
        stream::after_call_delta(stream::terminal("response.failed", failed)),
        "WARN",
        "overloaded",
    )
    .await;
    assert!(matches!(error, ProviderError::Overloaded(_)), "{error:?}");
    assert!(error.is_retryable());
}

#[tokio::test(flavor = "current_thread")]
async fn flat_and_nested_sse_errors_distinguish_server_overload_and_request_failures() {
    let message = format!("{KEY} {QUERY} {RAW}");
    for (mut payload, envelopes, level, error_type, expected) in [
        (
            json!({"code":"server_error","param":null}),
            &[false, true][..],
            "WARN",
            "server_error",
            ProviderError::ServerError(String::new()),
        ),
        (
            json!({"code":"server_error","error":null}),
            &[false],
            "WARN",
            "server_error",
            ProviderError::ServerError(String::new()),
        ),
        (
            json!({"type":"server_error","error":null}),
            &[false],
            "WARN",
            "server_error",
            ProviderError::ServerError(String::new()),
        ),
        (
            json!({"code":"server_is_overloaded","param":null}),
            &[false, true],
            "WARN",
            "overloaded",
            ProviderError::Overloaded(String::new()),
        ),
        (
            json!({"code":"invalid_request_error","param":null}),
            &[false, true],
            "ERROR",
            "bad_request",
            ProviderError::BadRequest(String::new()),
        ),
        (
            json!({"type":"invalid_request_error","code":null,"param":null}),
            &[true],
            "ERROR",
            "bad_request",
            ProviderError::BadRequest(String::new()),
        ),
        (
            json!({"type":"server_error","param":null}),
            &[true],
            "WARN",
            "server_error",
            ProviderError::ServerError(String::new()),
        ),
        (
            json!({"type":"server_error","code":"unrecognized","param":null}),
            &[false, true],
            "WARN",
            "server_error",
            ProviderError::ServerError(String::new()),
        ),
        (
            json!({"type":"server_error","code":"invalid_request_error","param":null}),
            &[false, true],
            "ERROR",
            "bad_request",
            ProviderError::BadRequest(String::new()),
        ),
    ] {
        payload["message"] = json!(message);
        payload["sequence_number"] = json!(2);
        for &nested in envelopes {
            let event = if nested {
                stream::event("error", 2, json!({"error":payload}))
            } else if payload.get("type").is_some() {
                // The event helper overwrites type. Keep the flat error's type in data.
                format!("event: error\ndata: {payload}\n\n")
            } else {
                stream::event("error", 2, payload.clone())
            };
            let canned = stream::after_call_delta(event.into_bytes());
            let error = observed_error("streamed", canned, level, error_type).await;
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "nested={nested}, expected {error_type}, got {error:?}"
            );
            assert_eq!(error.is_retryable(), level == "WARN", "{error:?}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn sse_error_event_cannot_complete_a_tool_call() {
    let completed = response(json!([function("fc_a", "call_a", r#"{"id":1}"#)]));
    let data = json!({
        "type":"response.completed", "sequence_number":2, "response":completed,
        "message":format!("{KEY} {QUERY} {RAW}")
    });
    let event = format!("event: error\ndata: {data}\n\n");
    let mut bytes = event.into_bytes();
    // Ignoring the error frame would allow the next frame to finish the call.
    bytes
        .extend(stream::event("response.completed", 3, json!({"response":completed})).into_bytes());
    let error = observed_error(
        "streamed",
        stream::after_call_delta(bytes),
        "ERROR",
        "other",
    )
    .await;
    assert!(matches!(error, ProviderError::Other(_)), "{error:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn local_budget_rejection_emits_a_span_error_and_log_without_http_duration() {
    let server = FakeHttpClient::new(CannedResponse::json(
        200,
        response(json!([text_item("hi")])),
    ));
    let agent = model_at(&server.base_url()).agent();
    let messages = [user_message("inspect")];
    for remaining in [0, 15] {
        let mut budget = fresh_budget();
        budget.used_tokens = budget.max_tokens - remaining;
        let (result, recorded) = capture(agent.chat(&messages, &[], &mut budget)).await;
        assert!(
            matches!(result, Err(ProviderError::BudgetExhausted(_))),
            "remaining={remaining}: {result:?}"
        );
        assert!(
            server.requests.lock().unwrap().is_empty(),
            "remaining={remaining}"
        );
        assert_error_signals(&recorded, "ERROR", "budget_exhausted");
        assert!(
            recorded.measurements(DURATION).next().is_none(),
            "remaining={remaining}"
        );
    }
}

async fn observed_error(
    mode: &str,
    canned: CannedResponse,
    level: &str,
    error_type: &str,
) -> ProviderError {
    let server = FakeHttpClient::new(canned);
    let agent = model_at(&server.base_url()).agent();
    let (result, recorded) = capture(call(mode, &*agent)).await;
    let error = result.unwrap_err();
    assert!(error.rejected_usage().is_none(), "{mode}: {error_type}");
    assert_private(&format!("{error} {error:?}"));
    assert_error_signals(&recorded, level, error_type);
    let mut durations = recorded.measurements(DURATION);
    let (duration, attrs) = durations.next().expect("failed HTTP attempt duration");
    assert!(duration.is_finite() && duration >= 0.0);
    assert!(
        durations.next().is_none(),
        "one duration per attempted call"
    );
    for (key, value) in [
        ("gen_ai.operation.name", "chat"),
        ("gen_ai.provider.name", "openai"),
        ("gen_ai.request.model", MODEL),
        ("error.type", error_type),
    ] {
        let mut values = attrs.iter().filter(|attr| attr.key.as_str() == key);
        assert_eq!(
            values.next().map(|attr| attr.value.as_str()).as_deref(),
            Some(value),
            "{key}"
        );
        assert!(values.next().is_none(), "duplicate {key}");
    }
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    error
}

fn assert_error_signals(recorded: &Capture, level: &str, error_type: &str) {
    let span = recorded.chat_span(MODEL);
    let span_error = span
        .split_ascii_whitespace()
        .find_map(|word| word.strip_prefix("error.type="))
        .map(|value| value.trim_end_matches(['}', ':']).trim_matches('"'));
    assert_eq!(span_error, Some(error_type), "{span}");
    let text = recorded.logs();
    assert_private(text);
    assert!(
        text.lines()
            .any(|line| line.split_whitespace().next() == Some(level)),
        "{text}"
    );
}
