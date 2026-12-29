#![cfg(feature = "anthropic")]

#[allow(dead_code)]
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
mod support;

use std::{fmt::Write, sync::Mutex, time::Duration};

use serde_json::{Value, json};
use simulacra_provider::{ProviderError, ResolvedModel};
use simulacra_types::{
    FinishReason, ProviderResponse, ProviderStreamEvent, ProviderStreamSink, ToolCallMessage,
    ToolDefinition,
};
use support::{CannedResponse, FakeHttpClient, fresh_budget, user_message};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

#[path = "anthropic_stream/integrity.rs"]
mod integrity;

const REQUESTED_MODEL: &str = "claude-sonnet-5";
const SERVED_MODEL: &str = "claude-s089-served-fixture";
const KEY: &str = "s089-fixture-key";
const PROMPT: &str = "s089-private-prompt";
const TEXT: &str = "s089-private-text";
const ARGUMENT: &str = "s089-private-argument";
const TOOL_ID: &str = "toolu_s089";
const TOOL: &str = "lookup";
const RESPONSE_ID: &str = "msg_s089_stream";
const RAW_ERROR_FIELD: &str = "s089-private-event-field";
const ARGUMENT_DELTAS: [&str; 2] = [r#"{"query":""#, r#"s089-private-argument"}"#];
const PRIVATE_MARKERS: [&str; 5] = [KEY, PROMPT, TEXT, ARGUMENT, RAW_ERROR_FIELD];

#[derive(Default)]
struct Events(Mutex<Vec<ProviderStreamEvent>>);

impl ProviderStreamSink for Events {
    fn emit(&self, event: ProviderStreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

type StreamOutcome = (
    Result<ProviderResponse, ProviderError>,
    Vec<ProviderStreamEvent>,
    native_telemetry::Capture,
);

async fn stream(frames: Vec<Value>) -> StreamOutcome {
    stream_response(CannedResponse::sse(sse_bytes(frames))).await
}

fn sse_bytes(frames: Vec<Value>) -> Vec<u8> {
    let mut sse = String::new();
    for frame in frames {
        let event = frame["type"].as_str().unwrap();
        write!(sse, "event: {event}\ndata: {frame}\n\n").unwrap();
    }
    sse.into_bytes()
}

async fn stream_response(response: CannedResponse) -> StreamOutcome {
    let upstream = FakeHttpClient::responding(move |request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        if body["stream"] == json!(true) {
            response.clone()
        } else {
            CannedResponse::json(400, json!({"error":{"message":"streaming required"}}))
        }
    });
    let (result, events, recorded) = chat_stream(&upstream.base_url()).await;
    let requests = upstream.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "one upstream request per call");
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["stream"], json!(true));
    (result, events, recorded)
}

fn bound_model(base_url: &str) -> ResolvedModel {
    native_telemetry::install();
    ResolvedModel::anthropic(REQUESTED_MODEL, KEY)
        .unwrap()
        .with_base_url(base_url)
        .unwrap()
}

async fn chat_stream(base_url: &str) -> StreamOutcome {
    let model = bound_model(base_url);
    let agent = model.agent();
    let events = Events::default();
    let tools = [ToolDefinition {
        name: TOOL.into(),
        description: "Look up a record".into(),
        input_schema: json!({"type":"object","properties":{"query":{"type":"string"}}}),
    }];
    let (result, recorded) = native_telemetry::capture(async {
        agent
            .as_streaming()
            .expect("bound agent supports streaming")
            .chat_stream(
                &[user_message(PROMPT)],
                &tools,
                &mut fresh_budget(),
                &events,
            )
            .await
    })
    .await;

    (result, events.0.into_inner().unwrap(), recorded)
}

fn message_start(model: Option<&str>) -> Value {
    let mut message = json!({
        "id":RESPONSE_ID, "type":"message", "role":"assistant", "content":[],
        "stop_reason":null, "stop_sequence":null, "usage":{"input_tokens":11,"output_tokens":1}
    });
    if let Some(model) = model {
        message["model"] = json!(model);
    }
    json!({"type":"message_start","message":message})
}

fn message_delta(reason: Option<&str>, output_tokens: u64) -> Value {
    json!({
        "type":"message_delta", "delta":{"stop_reason":reason,"stop_sequence":null},
        "usage":{"output_tokens":output_tokens}
    })
}

fn message_stop() -> Value {
    json!({"type":"message_stop"})
}

fn partial_text(model: Option<&str>) -> Vec<Value> {
    vec![
        message_start(model),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":TEXT}}),
    ]
}

fn text_turn(model: Option<&str>) -> Vec<Value> {
    let mut frames = partial_text(model);
    frames.extend([
        json!({"type":"content_block_stop","index":0}),
        message_delta(Some("end_turn"), 7),
        message_stop(),
    ]);
    frames
}

fn open_tool_block() -> Vec<Value> {
    let mut frames = vec![
        message_start(Some(SERVED_MODEL)),
        json!({"type":"content_block_start","index":0,
            "content_block":{"type":"tool_use","id":TOOL_ID,"name":TOOL,"input":{}}}),
    ];
    frames.extend(ARGUMENT_DELTAS.map(|chunk| {
        json!({"type":"content_block_delta","index":0,
            "delta":{"type":"input_json_delta","partial_json":chunk}})
    }));
    frames
}

fn tool_turn() -> Vec<Value> {
    let mut frames = open_tool_block();
    frames.extend([
        json!({"type":"content_block_stop","index":0}),
        message_delta(Some("tool_use"), 4),
    ]);
    frames
}

fn text_delta() -> ProviderStreamEvent {
    ProviderStreamEvent::TextDelta { text: TEXT.into() }
}

fn assert_text_reply(reply: &ProviderResponse) {
    assert_eq!(reply.message.content, TEXT);
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
}

fn tool_deltas() -> [ProviderStreamEvent; 3] {
    ["", ARGUMENT_DELTAS[0], ARGUMENT_DELTAS[1]].map(|chunk| ProviderStreamEvent::ToolCallDelta {
        index: 0,
        tool_call_id: Some(TOOL_ID.into()),
        name: Some(TOOL.into()),
        arguments_delta: chunk.into(),
    })
}

async fn rejected_stream(
    frames: Vec<Value>,
    case: &str,
) -> (ProviderError, Vec<ProviderStreamEvent>) {
    let (result, events, recorded) = stream(frames).await;
    (assert_rejected_stream(result, &recorded, case), events)
}

fn assert_rejected_stream(
    result: Result<ProviderResponse, ProviderError>,
    recorded: &native_telemetry::Capture,
    case: &str,
) -> ProviderError {
    let error = result.map(|_| ()).expect_err(case);
    assert_stream_failure(&error, recorded, case, &[]);
    error
}

fn assert_stream_failure(
    error: &ProviderError,
    recorded: &native_telemetry::Capture,
    case: &str,
    extra_private: &[&str],
) {
    let private: Vec<_> = PRIVATE_MARKERS
        .into_iter()
        .chain([RESPONSE_ID, SERVED_MODEL, TOOL_ID])
        .chain(extra_private.iter().copied())
        .collect();
    for detail in [error.to_string(), format!("{error:?}")] {
        assert!(detail.len() <= 1024, "{case}: unbounded error detail");
        assert!(
            private.iter().all(|marker| !detail.contains(*marker)),
            "{case}: private error detail"
        );
    }
    recorded.assert_response_metadata_private(&private, case);
    recorded.chat_span(REQUESTED_MODEL);
    let logs = recorded.logs();
    let mut failure_levels = logs
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|level| matches!(*level, "WARN" | "ERROR"));
    let expected_level = if error.is_retryable() {
        "WARN"
    } else {
        "ERROR"
    };
    assert_eq!(failure_levels.next(), Some(expected_level), "{case}");
    assert!(
        failure_levels.next().is_none(),
        "{case}: repeated failure log"
    );
    for key in [
        "gen_ai.usage.input_tokens",
        "gen_ai.usage.output_tokens",
        "gen_ai.response.finish_reasons",
        "simulacra.tool.calls",
    ] {
        assert!(!logs.contains(key), "{case}: unexpected {key}");
    }
    for metric in [
        "gen_ai.client.token.usage",
        "simulacra.context.cache.read_tokens",
        "simulacra.context.cache.write_tokens",
        "simulacra.context.cache.hit_ratio",
    ] {
        assert_eq!(recorded.measurements(metric).count(), 0, "{case}: {metric}");
    }
    let mut durations = recorded.measurements("gen_ai.client.operation.duration");
    let (duration, attrs) = durations.next().expect("failed attempt duration");
    assert!(duration.is_finite() && duration >= 0.0, "{case}");
    assert!(durations.next().is_none(), "{case}: repeated duration");
    for (key, value) in [
        ("gen_ai.operation.name", "chat"),
        ("gen_ai.provider.name", "anthropic"),
        ("gen_ai.request.model", REQUESTED_MODEL),
    ] {
        assert!(
            attrs
                .iter()
                .any(|attr| attr.key.as_str() == key && attr.value.as_str() == value),
            "{case}: missing duration attribute {key}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_clean_eof_after_partial_text() {
    let (error, events) =
        rejected_stream(partial_text(Some(SERVED_MODEL)), "EOF after partial text").await;
    assert!(matches!(error, ProviderError::Other(_)), "{error:?}");
    assert_eq!(events, [text_delta()]);
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_clean_eof_after_tool_json_and_stop_reason() {
    let (error, events) = rejected_stream(tool_turn(), "EOF after tool JSON and stop reason").await;
    assert!(matches!(error, ProviderError::Other(_)), "{error:?}");
    assert_eq!(events, tool_deltas());
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_incomplete_message_boundaries() {
    let mut open_tool = open_tool_block();
    open_tool.extend([message_delta(Some("tool_use"), 4), message_stop()]);
    for (case, frames) in [
        ("empty SSE", vec![]),
        (
            "missing message_start",
            vec![message_delta(Some("end_turn"), 7), message_stop()],
        ),
        (
            "empty message_start",
            vec![
                json!({"type":"message_start"}),
                message_delta(Some("end_turn"), 7),
                message_stop(),
            ],
        ),
        (
            "missing final stop reason",
            vec![
                message_start(Some(SERVED_MODEL)),
                message_delta(None, 7),
                message_stop(),
            ],
        ),
        (
            "message_stop before message_start",
            vec![
                message_stop(),
                message_start(Some(SERVED_MODEL)),
                message_delta(Some("end_turn"), 7),
            ],
        ),
        (
            "final stop reason after message_stop",
            vec![
                message_start(Some(SERVED_MODEL)),
                message_stop(),
                message_delta(Some("end_turn"), 7),
            ],
        ),
        ("terminal tool_use with an open tool block", open_tool),
    ] {
        let (error, _) = rejected_stream(frames, case).await;
        assert!(
            matches!(error, ProviderError::Other(_)),
            "{case}: {error:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn refusal_and_output_cutoff_drop_incomplete_tool_calls() {
    for (stop_reason, expected) in [
        ("refusal", FinishReason::Refusal),
        ("max_tokens", FinishReason::MaxTokens),
    ] {
        let mut frames = open_tool_block();
        frames.pop(); // The last argument fragment never arrived.
        frames.extend([message_delta(Some(stop_reason), 4), message_stop()]);
        let (result, _, _) = stream(frames).await;
        let reply = result.unwrap();
        assert_eq!(reply.finish_reason, expected);
        assert!(reply.message.tool_calls.is_empty());
    }
}

fn interrupted_sse(frames: Vec<Value>) -> CannedResponse {
    let mut response = CannedResponse::sse(sse_bytes(frames));
    response.headers.push((
        "content-length".into(),
        (response.body.len() + 1).to_string(),
    ));
    response
}

#[tokio::test(flavor = "current_thread")]
async fn completes_at_message_stop_before_transport_interruption() {
    let (result, events, _) = stream_response(interrupted_sse(text_turn(Some(SERVED_MODEL)))).await;
    assert_text_reply(&result.unwrap());
    assert_eq!(events, [text_delta()]);
}

#[tokio::test(flavor = "current_thread")]
async fn completes_at_message_stop_while_http_body_is_open() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let serve = async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut content_length = None;
        loop {
            let mut line = String::new();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut request = vec![0; content_length.unwrap()];
        socket.read_exact(&mut request).await.unwrap();
        let request: Value = serde_json::from_slice(&request).unwrap();
        assert_eq!(request["stream"], json!(true));

        let body = sse_bytes(text_turn(Some(SERVED_MODEL)));
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
            body.len() + 1
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
        socket
    };
    // The join keeps the socket alive with one byte outstanding. A timeout
    // drops both futures and the socket, even if the request stalled in setup.
    let (_socket, (result, events, _)) = timeout(Duration::from_secs(10), async {
        tokio::join!(serve, chat_stream(&base_url))
    })
    .await
    .expect("chat_stream should finish while the HTTP body is still open");
    assert_text_reply(&result.unwrap());
    assert_eq!(events, [text_delta()]);
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_transport_interruption_before_message_stop() {
    let mut frames = text_turn(Some(SERVED_MODEL));
    frames.pop();
    let (result, events, recorded) = stream_response(interrupted_sse(frames)).await;
    let error = assert_rejected_stream(result, &recorded, "interrupted response body");
    assert!(
        matches!(&error, ProviderError::Other(message) if message.starts_with("failed to read response chunk: ")),
        "expected a response body read error, got {error:?}"
    );
    assert_eq!(events, [text_delta()]);
}

#[tokio::test(flavor = "current_thread")]
async fn ignores_delta_after_message_stop_in_same_body_write() {
    let mut frames = text_turn(Some(SERVED_MODEL));
    // The fake writes the entire SSE body at once, including this late delta.
    frames.push(json!({
        "type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"bogus"}
    }));
    let (result, events, _) = stream(frames).await;
    assert_text_reply(&result.unwrap());
    assert_eq!(events, [text_delta()]);
}

fn sse_with_keepalives() -> CannedResponse {
    let mut frames = text_turn(Some(SERVED_MODEL));
    let mut body = sse_bytes(vec![frames.remove(0)]);
    body.extend_from_slice(b"data:\n\ndata: \n\n");
    body.extend(sse_bytes(frames));
    CannedResponse::sse(body)
}

#[tokio::test(flavor = "current_thread")]
async fn ignores_empty_sse_data_in_streamed_chat() {
    let (result, events, _) = stream_response(sse_with_keepalives()).await;
    assert_text_reply(&result.unwrap());
    assert_eq!(events, [text_delta()]);
}

#[tokio::test(flavor = "current_thread")]
async fn ignores_empty_sse_data_in_buffered_chat() {
    let upstream = FakeHttpClient::new(sse_with_keepalives());
    let model = bound_model(&upstream.base_url());
    let reply = model
        .agent()
        .chat(&[user_message(PROMPT)], &[], &mut fresh_budget())
        .await
        .unwrap();
    assert_text_reply(&reply);
}

#[tokio::test(flavor = "current_thread")]
async fn preserves_masked_overload_after_partial_text() {
    let mut frames = partial_text(Some(SERVED_MODEL));
    frames.push(json!({
        "type":"error", "error":{"type":"overloaded_error","message":format!("Overloaded: {KEY}")},
        "diagnostic":RAW_ERROR_FIELD
    }));
    let (error, events) = rejected_stream(frames, "in-stream overload").await;
    assert_eq!(events, [text_delta()]);
    assert!(matches!(error, ProviderError::Overloaded(_)));
    assert!(error.is_retryable());
}

#[tokio::test(flavor = "current_thread")]
async fn completes_fragmented_tool_with_served_model_and_cumulative_usage() {
    let mut frames = tool_turn();
    frames.extend([message_delta(None, 9), message_stop()]);
    let (result, events, recorded) = stream(frames).await;
    let reply = result.unwrap();
    assert_eq!(events, tool_deltas());
    assert_eq!(
        reply.message.tool_calls,
        [ToolCallMessage {
            id: TOOL_ID.into(),
            name: TOOL.into(),
            arguments: json!({"query":ARGUMENT}),
        }]
    );
    assert_eq!(reply.provider_response_id.as_deref(), Some(RESPONSE_ID));
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.token_usage.input_tokens, 11);
    assert_eq!(reply.token_usage.output_tokens, 9);
    assert_eq!(reply.model, SERVED_MODEL);
    recorded.assert_usage("anthropic", REQUESTED_MODEL, [11, 9, 0], "tool_use");
    let requested_label = format!(r#"gen_ai.request.model="{REQUESTED_MODEL}""#);
    for event in ["token usage", "operation duration"] {
        assert!(
            recorded
                .logs()
                .lines()
                .filter_map(|line| line.split_once(event))
                .any(|(_, fields)| fields
                    .split_ascii_whitespace()
                    .any(|field| field == requested_label)),
            "missing {event} event for {REQUESTED_MODEL}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn falls_back_to_requested_model_when_message_start_omits_model() {
    let (result, events, recorded) = stream(text_turn(None)).await;
    let reply = result.unwrap();
    assert_eq!(events, [text_delta()]);
    assert_text_reply(&reply);
    assert_eq!(reply.token_usage.input_tokens, 11);
    assert_eq!(reply.token_usage.output_tokens, 7);
    assert_eq!(reply.model, REQUESTED_MODEL);
    recorded.assert_usage("anthropic", REQUESTED_MODEL, [11, 7, 0], "end_turn");
}

#[tokio::test(flavor = "current_thread")]
async fn retains_latest_supplied_cumulative_usage_across_sparse_deltas() {
    let mut frames = partial_text(Some(SERVED_MODEL));
    frames.extend([
        json!({"type":"content_block_stop","index":0}),
        message_delta(None, 7),
    ]);
    frames.extend(
        [
            (
                None,
                json!({"input_tokens":13,"cache_read_input_tokens":19,"cache_creation_input_tokens":3}),
            ),
            (
                None,
                json!({"input_tokens":17,"cache_read_input_tokens":23,"output_tokens":9}),
            ),
            (Some("end_turn"), json!({"cache_creation_input_tokens":5})),
        ]
        .map(|(reason, usage)| {
            json!({
                "type":"message_delta", "delta":{"stop_reason":reason,"stop_sequence":null},
                "usage":usage
            })
        }),
    );
    frames.push(message_stop());
    let (result, _, _) = stream(frames).await;
    let reply = result.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert_eq!(reply.token_usage.input_tokens, 17 + 23 + 5);
    assert_eq!(reply.token_usage.cache_read_input_tokens, 23);
    assert_eq!(reply.token_usage.cache_write_input_tokens, 5);
    assert_eq!(reply.token_usage.output_tokens, 9);
}
