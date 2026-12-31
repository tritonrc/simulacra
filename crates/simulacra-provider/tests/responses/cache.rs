use super::*;
use native_telemetry::{Capture, capture};
use simulacra_types::TokenUsage;
use telemetry::{MODES, call};

fn counts(usage: &TokenUsage) -> [u64; 4] {
    [
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_input_tokens,
        usage.cache_write_input_tokens,
    ]
}

fn mixed_reply() -> Value {
    let mut reply = response(json!([function("fc_a", "call_a", r#"{"id":1}"#)]));
    reply["usage"] = json!({
        "input_tokens":1286, "output_tokens":7, "total_tokens":1293,
        "input_tokens_details":{"cached_tokens":1122, "cache_write_tokens":161},
        "output_tokens_details":{"reasoning_tokens":5}
    });
    reply
}

fn cache_free_body(request: &support::CapturedRequest) -> Value {
    let sent = body(request);
    assert!(!sent.to_string().to_ascii_lowercase().contains("cache"));
    sent
}

async fn observed(mode: &str, reply: Value) -> (Result<ProviderResponse, ProviderError>, Capture) {
    let canned = if mode == "streamed" {
        let mut early = response(json!([]));
        early["status"] = json!("in_progress");
        let mut frames =
            stream::event("response.created", 0, json!({"response":early})).into_bytes();
        let kind = format!("response.{}", reply["status"].as_str().unwrap());
        frames.extend(stream::terminal(&kind, reply));
        CannedResponse::sse(frames)
    } else {
        CannedResponse::json(200, reply)
    };
    let server = FakeHttpClient::new(canned);
    let agent = model_at(&server.base_url()).agent();
    let result = capture(call(mode, &*agent)).await;
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "{mode}");
    cache_free_body(&requests[0]);
    result
}

#[tokio::test]
async fn a_cold_write_and_later_read_of_the_same_prefix_are_input_subsets() {
    let warm = std::cell::Cell::new(false);
    let server = FakeHttpClient::responding(move |_| {
        let mut reply = response(json!([text_item("ok")]));
        reply["usage"]["input_tokens"] = json!(1122);
        reply["usage"]["total_tokens"] = json!(1131);
        reply["usage"]["input_tokens_details"] = if warm.replace(true) {
            json!({"cached_tokens":1122, "cache_write_tokens":null})
        } else {
            json!({"cache_write_tokens":1122, "cache_write_tokens_details":{"text_tokens":1122}})
        };
        CannedResponse::json(200, reply)
    });
    let agent = model_at(&server.base_url()).agent();
    let messages = [user_message(&"prefix ".repeat(1122))];
    for (read, write) in [(0, 1122), (1122, 0)] {
        let mut budget = fresh_budget();
        let reply = agent.chat(&messages, &[], &mut budget).await.unwrap();
        assert_eq!(counts(&reply.token_usage), [1122, 9, read, write]);
        assert_eq!(reply.token_usage.total(), 1131);
    }
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(cache_free_body(&requests[0]), cache_free_body(&requests[1]));
}

#[tokio::test]
async fn mixed_cache_usage_and_metrics_follow_the_authoritative_reply() {
    for (mode, incomplete) in [
        ("buffered", false),
        ("forced", false),
        ("streamed", false),
        ("streamed", true),
    ] {
        let mut payload = mixed_reply();
        if incomplete {
            payload["status"] = json!("incomplete");
            payload["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let (reply, recorded) = observed(mode, payload).await;
        let reply = reply.unwrap();
        assert_eq!(counts(&reply.token_usage), [1286, 7, 1122, 161], "{mode}");
        assert_eq!(reply.token_usage.total(), 1293);
        assert_eq!(reply.message.tool_calls.len(), usize::from(!incomplete));
        for (name, expected) in [
            ("simulacra.context.cache.read_tokens", 1122.0),
            ("simulacra.context.cache.write_tokens", 161.0),
            ("simulacra.context.cache.hit_ratio", 1122.0 / 1286.0),
        ] {
            let mut samples = recorded.measurements(name);
            let (value, attrs) = samples.next().expect(name);
            assert_eq!(value, expected, "{mode} {name}");
            assert!(samples.next().is_none(), "{mode} {name}");
            assert_eq!(attrs.len(), 2);
            for (key, value) in [
                ("gen_ai.provider.name", "openai"),
                ("gen_ai.request.model", MODEL),
            ] {
                assert!(
                    attrs
                        .iter()
                        .any(|a| a.key.as_str() == key && a.value.as_str() == value)
                );
            }
        }
    }
}

#[tokio::test]
async fn optional_counters_default_independently_and_allow_exact_input() {
    for (details, read, write) in [
        (None, 0, 0),
        (Some(Value::Null), 0, 0),
        (Some(json!({})), 0, 0),
        (
            Some(json!({"cached_tokens":null, "cache_write_tokens":7})),
            0,
            7,
        ),
        (
            Some(json!({"cached_tokens":1, "cache_write_tokens":u64::MAX - 1})),
            1,
            u64::MAX - 1,
        ),
    ] {
        let mut payload = response(json!([text_item("ok")]));
        payload["usage"] = json!({"input_tokens":u64::MAX, "output_tokens":0});
        if let Some(details) = details {
            payload["usage"]["input_tokens_details"] = details;
        }
        let (result, _) = observed("buffered", payload).await;
        assert_eq!(
            counts(&result.unwrap().token_usage),
            [u64::MAX, 0, read, write]
        );
    }
}

#[tokio::test]
async fn invalid_cache_details_cannot_release_a_tool_or_rejected_usage() {
    for (input, details) in [
        (24, json!([RAW])),
        (24, json!(RAW)),
        (24, json!({"cache_write_tokens":-1})),
        (24, json!({"cache_write_tokens":0.5})),
        (24, json!({"cache_write_tokens":"3"})),
        (24, json!({"cache_write_tokens":true})),
        (24, json!({"cached_tokens":false})),
        (24, json!({"cache_write_tokens":25})),
        (24, json!({"cached_tokens":6, "cache_write_tokens":19})),
        (
            u64::MAX,
            json!({"cached_tokens":u64::MAX, "cache_write_tokens":1}),
        ),
    ] {
        for (mode, name) in [
            ("buffered", "lookup"),
            ("forced", RAW),
            ("streamed", "lookup"),
        ] {
            let mut payload = mixed_reply();
            payload["output"][0]["name"] = json!(name);
            payload["output"][0]["call_id"] = json!(RAW);
            payload["usage"] = json!({
                "input_tokens":input, "output_tokens":0, "input_tokens_details":details
            });
            let (result, recorded) = observed(mode, payload).await;
            let error = result.expect_err("invalid usage cannot authorize a tool");
            assert!(error.rejected_usage().is_none(), "{mode} {details}");
            assert!(matches!(&error, ProviderError::Other(message)
                if message == "invalid provider response; check endpoint and model compatibility"));
            assert_private(&format!("{error} {error:?} {}", recorded.logs()));
            assert!(
                recorded
                    .measurements("gen_ai.client.token.usage")
                    .next()
                    .is_none()
            );
        }
    }
}

#[tokio::test]
async fn unoffered_tools_preserve_verified_cache_writes() {
    for mode in MODES {
        let mut payload = mixed_reply();
        payload["output"][0]["name"] = json!(RAW);
        let (result, recorded) = observed(mode, payload).await;
        let error = result.unwrap_err();
        assert!(matches!(error, ProviderError::UnofferedTool { .. }));
        assert_eq!(
            counts(error.rejected_usage().unwrap()),
            [1286, 7, 1122, 161],
            "{mode}"
        );
        assert_private(&format!("{error} {error:?} {}", recorded.logs()));
    }
}
