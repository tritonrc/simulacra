#![cfg(feature = "anthropic")]

#[allow(dead_code)]
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
mod support;

use serde_json::{Value, json};
use simulacra_provider::ResolvedModel;
use simulacra_types::{FinishReason, ProviderResponse};
use support::{CannedResponse, FakeHttpClient, NullStreamSink, fresh_budget, user_message};

const MODEL: &str = "claude-sonnet-5";
const API_KEY: &str = "s098-test-key";
const PRIVATE_STOP: &str = "s098-private-customer-reference";
const PRIVATE_ARGUMENT: &str = "s098-private-tool-argument";

fn messages_reply(stop_reason: Option<&str>, output_tokens: u64) -> Value {
    json!({
        "id": "msg_s098", "type": "message", "role": "assistant", "model": MODEL,
        "content": [], "stop_reason": stop_reason, "stop_sequence": null,
        "usage": {"input_tokens": 11, "output_tokens": output_tokens}
    })
}

fn messages_stream(stop_reason: &str, content_frames: &[Value]) -> CannedResponse {
    let start = json!({"type": "message_start", "message": messages_reply(None, 1)});
    let end = [
        json!({
            "type": "message_delta", "delta": {"stop_reason": stop_reason},
            "usage": {"output_tokens": 7}
        }),
        json!({"type": "message_stop"}),
    ];
    let body: String = std::iter::once(&start)
        .chain(content_frames)
        .chain(&end)
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    CannedResponse::sse(body.into_bytes())
}

async fn observe_messages(
    streaming: bool,
    canned: CannedResponse,
) -> (ProviderResponse, native_telemetry::Capture) {
    // Provider instruments bind to the global OTel meter on first use. This
    // integration binary has its own meter, with capture scoped to each call.
    native_telemetry::install_meter();
    let _guard = tracing::subscriber::set_default(native_telemetry::subscriber());
    let _additional_dispatch = tracing::Dispatch::new(tracing_subscriber::registry());
    let upstream = FakeHttpClient::new(canned);
    let provider = ResolvedModel::anthropic(MODEL, API_KEY)
        .unwrap()
        .with_base_url(&upstream.base_url())
        .unwrap()
        .agent();
    let (result, recorded) = native_telemetry::capture(async {
        let messages = [user_message("Continue the turn")];
        let mut budget = fresh_budget();
        if streaming {
            provider
                .as_streaming()
                .expect("Messages streaming provider")
                .chat_stream(&messages, &[], &mut budget, &NullStreamSink)
                .await
        } else {
            provider.chat(&messages, &[], &mut budget).await
        }
    })
    .await;

    let reply = result.expect("stop reason must survive a successful Messages reply");
    assert_eq!(reply.token_usage.input_tokens, 11);
    assert_eq!(reply.token_usage.output_tokens, 7);
    assert_eq!(reply.token_usage.cache_read_input_tokens, 0);
    assert_eq!(reply.token_usage.cache_write_input_tokens, 0);
    assert_eq!(upstream.requests.lock().unwrap().len(), 1);
    let request: Value = serde_json::from_slice(&upstream.first_request().body).unwrap();
    assert_eq!(request["stream"] == true, streaming);

    let logs = recorded.logs();
    let chat_name = format!("chat {MODEL}");
    let chat_span_count = logs
        .lines()
        .filter(|line| line.contains(": close") && line.contains(&chat_name))
        .count();
    assert_eq!(chat_span_count, 1, "{logs}");
    (reply, recorded)
}

async fn assert_messages_stop_telemetry(streaming: bool) {
    for (raw, expected_label) in [
        ("pause_turn", "pause_turn"),
        (
            "model_context_window_exceeded",
            "model_context_window_exceeded",
        ),
        (PRIVATE_STOP, "other"),
    ] {
        let canned = if streaming {
            messages_stream(raw, &[])
        } else {
            CannedResponse::json(200, messages_reply(Some(raw), 7))
        };
        let (reply, recorded) = observe_messages(streaming, canned).await;
        assert_eq!(reply.finish_reason, FinishReason::Other(raw.into()));
        assert!(
            !recorded.logs().contains(PRIVATE_STOP),
            "private stop reason in Messages telemetry"
        );
        recorded.assert_usage("anthropic", MODEL, [11, 7, 0], expected_label);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn buffered_messages_bound_stop_reasons_in_chat_spans() {
    assert_messages_stop_telemetry(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn streaming_messages_bound_stop_reasons_in_chat_spans() {
    assert_messages_stop_telemetry(true).await;
}

async fn assert_tool_drop_warning(
    streaming: bool,
    canned: CannedResponse,
    raw: &str,
    expected_label: &str,
) {
    let (reply, recorded) = observe_messages(streaming, canned).await;
    assert_eq!(reply.finish_reason, FinishReason::Other(raw.into()));
    assert!(
        reply.message.tool_calls.is_empty(),
        "the caller must receive no executable tool calls"
    );

    let logs = recorded.logs();
    let mut warnings = logs.lines().filter(|line| {
        line.split_ascii_whitespace().next() == Some("WARN")
            && line.contains("drop")
            && line.contains("tool call")
    });
    let warning = warnings.next().expect("expected a tool-drop warning");
    assert!(warnings.next().is_none(), "expected one tool-drop warning");
    assert!(
        warning
            .split_ascii_whitespace()
            .any(|field| { field.starts_with("tool_names=") && field.contains("lookup") })
    );
    let label = warning
        .split_ascii_whitespace()
        .find_map(|field| field.strip_prefix("finish_reason="));
    assert_eq!(
        label.map(|value| value.trim_matches('"')),
        Some(expected_label)
    );
    for secret in [PRIVATE_STOP, PRIVATE_ARGUMENT, API_KEY] {
        assert!(!logs.contains(secret), "private data in Messages telemetry");
    }
    recorded.assert_usage("anthropic", MODEL, [11, 7, 0], expected_label);
}

#[tokio::test(flavor = "current_thread")]
async fn buffered_messages_warn_with_safe_finish_reason_when_dropping_complete_tool_call() {
    for (raw, label) in [(PRIVATE_STOP, "other"), ("pause_turn", "pause_turn")] {
        let mut reply = messages_reply(Some(raw), 7);
        reply["content"] = json!([{
            "type": "tool_use", "id": "toolu_complete", "name": "lookup",
            "input": {"reference": PRIVATE_ARGUMENT}
        }]);
        assert_tool_drop_warning(false, CannedResponse::json(200, reply), raw, label).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn streaming_messages_warn_with_safe_finish_reason_when_dropping_incomplete_tool_call() {
    let content_frames = [
        json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_incomplete", "name": "lookup", "input": {}}
        }),
        json!({
            "type": "content_block_delta", "index": 0,
            "delta": {
                "type": "input_json_delta",
                "partial_json": format!(r#"{{"reference":"{PRIVATE_ARGUMENT}"#)
            }
        }),
        // The message ends before any content_block_stop for this tool.
    ];
    for (raw, label) in [(PRIVATE_STOP, "other"), ("pause_turn", "pause_turn")] {
        assert_tool_drop_warning(true, messages_stream(raw, &content_frames), raw, label).await;
    }
}
