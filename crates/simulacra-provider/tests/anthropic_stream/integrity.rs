use super::*;

const SECOND_ID: &str = "s091-private-second-tool-id";
const EXTENSION_DELTAS: &[&str] = &[r#"{"extension":"#, "", "true}"];

fn complete_tool_turn() -> Vec<Value> {
    let mut frames = tool_turn();
    frames.push(message_stop());
    frames
}

fn two_tools() -> Vec<Value> {
    let mut frames = complete_tool_turn();
    let mut start = frames[1].clone();
    start["index"] = json!(1);
    start["content_block"]["id"] = json!(SECOND_ID);
    frames.splice(
        5..5,
        [start, json!({"type":"content_block_stop","index":1})],
    );
    frames
}

fn argument_delta(index: u64, fragment: &str) -> Value {
    json!({
        "type":"content_block_delta","index":index,
        "delta":{"type":"input_json_delta","partial_json":fragment}
    })
}

fn set_field(object: &mut Value, field: &str, value: Option<Value>) {
    let object = object.as_object_mut().unwrap();
    if let Some(value) = value {
        object.insert(field.into(), value);
    } else {
        object.remove(field);
    }
}

async fn rejects(frames: Vec<Value>, case: &str) {
    let (result, _, recorded) = stream(frames).await;
    assert_integrity_failure(result, &recorded, case, None);
}

fn assert_integrity_failure(
    result: Result<ProviderResponse, ProviderError>,
    recorded: &native_telemetry::Capture,
    case: &str,
    broken_json_len: Option<usize>,
) {
    let error = result.map(|_| ()).expect_err(case);
    match (&error, broken_json_len) {
        (ProviderError::Other(detail), None) => {
            assert!(
                detail.chars().count() <= 512,
                "{case}: unbounded provider error"
            );
        }
        (ProviderError::MalformedToolInput { tool_name, raw_len }, Some(expected)) => {
            assert_eq!(tool_name, TOOL, "{case}");
            assert_eq!(*raw_len, expected, "{case}");
        }
        _ => panic!("{case}: unexpected error type: {error:?}"),
    }
    assert!(!error.is_retryable(), "{case}");
    assert_stream_failure(&error, recorded, case, &[SECOND_ID]);
}

async fn rejects_invalid_block_types(
    frames: Vec<Value>,
    start: usize,
    expected_events: &[ProviderStreamEvent],
) {
    for (case, kind) in [
        ("missing block type", None),
        ("null block type", Some(Value::Null)),
        ("empty block type", Some(json!(""))),
        ("whitespace-only block type", Some(json!(" \t\n"))),
        ("non-string block type", Some(json!(17))),
    ] {
        let mut frames = frames.clone();
        set_field(&mut frames[start]["content_block"], "type", kind);
        let (result, events, recorded) = stream(frames).await;
        assert_eq!(
            events.as_slice(),
            expected_events,
            "{case}: unexpected stream events"
        );
        assert_integrity_failure(result, &recorded, case, None);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_text_blocks_with_invalid_types() {
    let mut frames = text_turn(Some(SERVED_MODEL));
    frames.remove(2);
    rejects_invalid_block_types(frames, 1, &[]).await;
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_tool_shaped_blocks_with_invalid_types() {
    let mut frames = complete_tool_turn();
    frames.drain(2..4); // The start and stop suffice for an empty tool input.
    frames[3] = message_delta(Some("end_turn"), 4);
    rejects_invalid_block_types(frames, 1, &[]).await;
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_invalid_block_types_after_a_completed_tool() {
    rejects_invalid_block_types(two_tools(), 5, &tool_deltas()).await;
}

fn extension_block(index: u64, kind: &str, fragments: &[&str]) -> Vec<Value> {
    let block = if kind == "server_tool_use" {
        json!({"type":kind,"id":"srvtoolu_s091","name":TOOL,"input":{}})
    } else {
        json!({"type":kind,"data":"fixture"})
    };
    let mut frames =
        vec![json!({"type":"content_block_start","index":index,"content_block":block})];
    frames.extend(
        fragments
            .iter()
            .map(|fragment| argument_delta(index, fragment)),
    );
    frames.push(json!({"type":"content_block_stop","index":index}));
    frames
}

#[tokio::test(flavor = "current_thread")]
async fn accepts_a_typed_extension_alongside_a_completed_tool() {
    for (kind, position, local_index, extension_index, fragments) in [
        ("future_extension", 5, 0, 1, &[][..]),
        ("server_tool_use", 1, 1, 0, EXTENSION_DELTAS),
        ("server_tool_use", 3, 0, 1, EXTENSION_DELTAS),
        ("future_extension", 3, 0, 1, EXTENSION_DELTAS),
    ] {
        let case = format!("{kind} inserted at frame {position}");
        let mut frames = complete_tool_turn();
        for frame in &mut frames[1..5] {
            frame["index"] = json!(local_index);
        }
        frames.splice(
            position..position,
            extension_block(extension_index, kind, fragments),
        );
        let (result, events, _) = stream(frames).await;
        let reply = result.expect(&case);
        let expected_events = tool_deltas().map(|mut event| {
            if let ProviderStreamEvent::ToolCallDelta { index, .. } = &mut event {
                *index = local_index;
            }
            event
        });
        assert_eq!(events, expected_events, "{case}");
        assert_eq!(reply.finish_reason, FinishReason::ToolUse, "{case}");
        assert!(reply.message.content.is_empty(), "{case}");
        assert!(reply.message.provider_content.is_empty(), "{case}");
        assert_eq!(
            reply.message.tool_calls,
            [ToolCallMessage {
                id: TOOL_ID.into(),
                name: TOOL.into(),
                arguments: json!({"query":ARGUMENT}),
            }],
            "{case}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn server_tool_arguments_are_invisible_in_an_end_turn_without_local_tools() {
    let mut frames = vec![message_start(Some(SERVED_MODEL))];
    frames.extend(extension_block(0, "server_tool_use", EXTENSION_DELTAS));
    frames.extend([message_delta(Some("end_turn"), 4), message_stop()]);
    let (result, events, _) = stream(frames).await;
    let reply = result.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert!(reply.message.content.is_empty());
    assert!(reply.message.provider_content.is_empty());
    assert!(reply.message.tool_calls.is_empty());
    assert!(events.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_tool_use_requires_a_completed_local_tool() {
    for (case, blocks) in [
        ("empty tool turn", vec![]),
        (
            "extension-only tool turn",
            extension_block(0, "future_extension", &[]),
        ),
        (
            "server-only tool turn",
            extension_block(0, "server_tool_use", &[]),
        ),
    ] {
        let mut frames = vec![message_start(Some(SERVED_MODEL))];
        frames.extend(blocks);
        frames.extend([message_delta(Some("tool_use"), 4), message_stop()]);
        let (result, events, recorded) = stream(frames).await;
        assert!(events.is_empty(), "{case}: unexpected stream events");
        assert_integrity_failure(result, &recorded, case, None);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_tool_use_rejects_an_open_tool_after_a_completed_tool() {
    let mut frames = two_tools();
    frames.remove(6); // Omit only the second tool's content_block_stop.
    rejects(frames, "completed tool followed by an open tool").await;
}

#[tokio::test(flavor = "current_thread")]
async fn tool_indices_must_be_explicit_unsigned_and_match() {
    for (position, event) in [(1, "start"), (2, "argument delta"), (4, "stop")] {
        for (shape, index) in [
            ("missing", None),
            ("negative", Some(json!(-1))),
            ("string", Some(json!("0"))),
        ] {
            let mut frames = complete_tool_turn();
            set_field(&mut frames[position], "index", index);
            rejects(frames, &format!("{shape} index on tool {event}")).await;
        }
    }
    let mut frames = complete_tool_turn();
    frames[4]["index"] = json!(1);
    rejects(frames, "stop at the wrong index").await;

    let mut frames = complete_tool_turn();
    frames.insert(5, frames[4].clone());
    rejects(frames, "duplicate tool stop").await;
}

#[tokio::test(flavor = "current_thread")]
async fn text_indices_must_be_explicit() {
    for (position, event) in [(1, "start"), (2, "delta"), (3, "stop")] {
        let mut frames = text_turn(Some(SERVED_MODEL));
        set_field(&mut frames[position], "index", None);
        rejects(frames, &format!("missing index on text {event}")).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_argument_deltas_without_an_eligible_open_block() {
    for (position, index, case) in [
        (2, 1, "unknown index while a tool is active"),
        (1, 0, "before tool start"),
        (5, 0, "after tool stop"),
    ] {
        let mut frames = complete_tool_turn();
        frames.insert(position, argument_delta(index, ARGUMENT_DELTAS[0]));
        rejects(frames, case).await;
    }
    let mut frames = complete_tool_turn();
    frames.insert(
        2,
        json!({"type":"content_block_delta","index":0,"delta":{"type":"future_delta"}}),
    );
    rejects(frames, "unknown delta addressed to an active local tool").await;

    let mut text = text_turn(Some(SERVED_MODEL));
    text.insert(3, argument_delta(0, ARGUMENT_DELTAS[0]));
    rejects(text, "argument delta addressed to an active text block").await;

    for block in [
        json!({"type":"thinking","thinking":"","signature":"fixture-signature"}),
        json!({"type":"redacted_thinking","data":"encrypted-fixture"}),
    ] {
        let kind = block["type"].as_str().unwrap();
        let mut frames = complete_tool_turn();
        frames.splice(
            2..2,
            [
                json!({"type":"content_block_start","index":1,"content_block":block}),
                argument_delta(1, ARGUMENT_DELTAS[0]),
                json!({"type":"content_block_stop","index":1}),
            ],
        );
        rejects(
            frames,
            &format!("argument delta addressed to active {kind}"),
        )
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_argument_deltas_at_invalid_extension_indices() {
    let fragment = ARGUMENT_DELTAS.concat();
    for kind in ["server_tool_use", "future_extension"] {
        for (case, position, index) in [
            ("missing index", 3, None),
            ("wrong index", 3, Some(json!(2))),
            ("closed index", 4, Some(json!(1))),
        ] {
            let mut delta = argument_delta(1, &fragment);
            set_field(&mut delta, "index", index);
            let mut frames = complete_tool_turn();
            frames.splice(2..2, extension_block(1, kind, &[]));
            frames.insert(position, delta);
            rejects(frames, &format!("{kind}: {case}")).await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_missing_or_non_string_argument_fragments() {
    let local = complete_tool_turn();
    for (kind, index, position, mut base) in [
        ("tool_use", 0, 2, local.clone()),
        ("server_tool_use", 1, 3, local.clone()),
        ("future_extension", 1, 3, local),
    ] {
        if index == 1 {
            base.splice(2..2, extension_block(index, kind, &[]));
        }
        for (shape, fragment) in [
            ("missing", None),
            ("null", Some(Value::Null)),
            ("object", Some(json!({"query":ARGUMENT}))),
        ] {
            let mut delta = argument_delta(index, "");
            set_field(&mut delta["delta"], "partial_json", fragment);
            let mut frames = base.clone();
            frames.insert(position, delta);
            rejects(frames, &format!("{kind}: {shape} partial_json")).await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_reused_tool_indices_and_duplicate_call_ids() {
    let mut frames = two_tools();
    frames[5]["index"] = json!(0);
    frames[6]["index"] = json!(0);
    rejects(frames, "second tool reuses a closed tool index").await;

    let mut frames = complete_tool_turn();
    let mut replacement = frames[1].clone();
    replacement["content_block"]["id"] = json!(SECOND_ID);
    frames.insert(2, replacement);
    rejects(frames, "second tool replaces the active tool index").await;

    let text_start = partial_text(Some(SERVED_MODEL))[1].clone();
    let mut frames = complete_tool_turn();
    frames.splice(
        1..1,
        [
            text_start.clone(),
            json!({"type":"content_block_stop","index":0}),
        ],
    );
    rejects(frames, "tool start reuses a closed text index").await;

    for block in [
        text_start["content_block"].clone(),
        json!({"type":"thinking","thinking":"","signature":""}),
        json!({"type":"redacted_thinking","data":"encrypted-fixture"}),
    ] {
        let kind = block["type"].as_str().unwrap();
        for (position, order) in [(1, "before tool start"), (2, "after tool start")] {
            let mut frames = complete_tool_turn();
            frames.insert(
                position,
                json!({"type":"content_block_start","index":0,"content_block":block}),
            );
            rejects(frames, &format!("{kind} at the same index {order}")).await;
        }
    }

    let mut frames = two_tools();
    frames[5]["content_block"]["id"] = json!(TOOL_ID);
    rejects(frames, "same call ID on distinct block indices").await;
}

#[tokio::test(flavor = "current_thread")]
async fn tool_id_and_name_must_be_nonblank_strings() {
    for field in ["id", "name"] {
        for (shape, value) in [
            ("missing", None),
            ("empty", Some(json!(""))),
            ("whitespace", Some(json!(" \t\n"))),
            ("number", Some(json!(17))),
        ] {
            let mut frames = complete_tool_turn();
            set_field(&mut frames[1]["content_block"], field, value);
            rejects(frames, &format!("{shape} tool {field}")).await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_unsupported_initial_inputs_and_non_object_arguments() {
    for (case, input) in [
        ("nonempty initial object", json!({"query":ARGUMENT})),
        ("initial array", json!([])),
        ("initial string", json!(ARGUMENT)),
        ("initial null", Value::Null),
    ] {
        let mut frames = two_tools();
        frames[5]["content_block"]["input"] = input;
        rejects(frames, case).await;
    }
    let mut frames = complete_tool_turn();
    frames[1]["content_block"]["input"] = json!({"initial":ARGUMENT});
    rejects(
        frames,
        "nonempty initial object followed by valid fragments",
    )
    .await;

    let mut frames = two_tools();
    set_field(&mut frames[5]["content_block"], "input", None);
    rejects(frames.clone(), "missing initial input without fragments").await;
    frames.insert(6, argument_delta(1, ""));
    rejects(frames, "missing initial input with only an empty fragment").await;

    for non_object in [Value::Null, json!([]), json!(17), json!(ARGUMENT)] {
        let mut frames = two_tools();
        frames.insert(6, argument_delta(1, &non_object.to_string()));
        rejects(
            frames,
            "assembled non-object arguments after a complete tool",
        )
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn preserves_explicit_empty_and_fragmented_arguments_for_distinct_tools() {
    for omit_fragmented_start_input in [false, true] {
        let mut frames = two_tools();
        if omit_fragmented_start_input {
            set_field(&mut frames[1]["content_block"], "input", None);
            frames.insert(6, argument_delta(1, ""));
        }
        frames.insert(2, argument_delta(0, ""));
        let (result, _, recorded) = stream(frames).await;
        let reply = result.unwrap();
        assert_eq!(reply.finish_reason, FinishReason::ToolUse);
        assert_eq!(
            reply.message.tool_calls,
            [
                ToolCallMessage {
                    id: TOOL_ID.into(),
                    name: TOOL.into(),
                    arguments: json!({"query":ARGUMENT})
                },
                ToolCallMessage {
                    id: SECOND_ID.into(),
                    name: TOOL.into(),
                    arguments: json!({})
                },
            ]
        );
        assert_eq!(reply.provider_response_id.as_deref(), Some(RESPONSE_ID));
        assert!(
            recorded
                .chat_span(REQUESTED_MODEL)
                .contains(&format!(r#"gen_ai.response.id="{RESPONSE_ID}""#))
        );
        for marker in PRIVATE_MARKERS.into_iter().chain([TOOL_ID, SECOND_ID]) {
            assert!(
                !recorded.logs().contains(marker),
                "private tool data in telemetry"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn requires_both_input_and_output_usage_before_returning_tools() {
    for field in ["input_tokens", "output_tokens"] {
        let mut frames = complete_tool_turn();
        set_field(&mut frames[0]["message"]["usage"], field, None);
        set_field(&mut frames[5]["usage"], field, None);
        rejects(frames, &format!("no {field} in the stream")).await;
    }
    let mut frames = complete_tool_turn();
    set_field(&mut frames[0]["message"], "usage", None);
    set_field(&mut frames[5], "usage", None);
    rejects(frames, "no usage objects in the stream").await;
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_output_reported_only_at_message_start() {
    let mut frames = complete_tool_turn();
    frames[5]["usage"] = json!({"cache_read_input_tokens":2});
    rejects(frames, "no explicit output count in message_delta").await;
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_invalid_usage_even_when_other_snapshots_supply_counts() {
    for (field, invalid) in [
        ("input_tokens", json!(-1)),
        ("input_tokens", Value::Null),
        ("output_tokens", Value::Null),
        ("output_tokens", json!("4")),
        ("cache_read_input_tokens", json!(1.5)),
        ("cache_creation_input_tokens", json!(-1)),
    ] {
        let mut frames = complete_tool_turn();
        // A valid later snapshot must not erase an earlier invalid report.
        frames[0]["message"]["usage"][field] = invalid;
        frames[5]["usage"] = json!({
            "input_tokens":11,"output_tokens":4,"cache_read_input_tokens":2,
            "cache_creation_input_tokens":3
        });
        rejects(frames, &format!("invalid initial {field}")).await;
    }
    let mut frames = complete_tool_turn();
    frames[5]["usage"]["output_tokens"] = json!(-1);
    rejects(frames, "negative output update after valid initial output").await;

    let mut frames = complete_tool_turn();
    frames[0]["message"]["usage"] = Value::Null;
    frames[5]["usage"]["input_tokens"] = json!(11);
    rejects(frames, "null initial usage with valid delta counts").await;

    let mut frames = complete_tool_turn();
    frames.insert(6, message_delta(None, 4));
    frames[6]["usage"]["output_tokens"] = Value::Null;
    rejects(frames.clone(), "null output after a valid output update").await;
    frames[6]["usage"] = Value::Null;
    rejects(frames, "null usage after valid counts").await;

    let mut frames = complete_tool_turn();
    frames[5]["usage"]["output_tokens"] = json!("oversized-count");
    let body = String::from_utf8(sse_bytes(frames))
        .unwrap()
        .replace(r#""oversized-count""#, "18446744073709551616");
    let (result, _, recorded) = stream_response(CannedResponse::sse(body.into_bytes())).await;
    assert_integrity_failure(result, &recorded, "output count exceeds u64", None);
}

#[tokio::test(flavor = "current_thread")]
async fn saturates_usage_overflow_in_normalized_input_and_in_total() {
    for (case, input, cached, output) in [
        ("logical input overflow", u64::MAX, 1, 0),
        ("combined input and output overflow", u64::MAX, 0, 1),
    ] {
        let mut frames = complete_tool_turn();
        frames[0]["message"]["usage"] =
            json!({"input_tokens":input,"cache_creation_input_tokens":cached});
        frames[5]["usage"]["output_tokens"] = json!(output);
        let (result, _, _) = stream(frames).await;
        let usage = result.expect(case).token_usage;
        assert_eq!(usage.input_tokens, u64::MAX, "{case}");
        assert_eq!(usage.output_tokens, output, "{case}");
        assert_eq!(usage.cache_write_input_tokens, cached, "{case}");
        assert_eq!(usage.total(), u64::MAX, "{case}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn accepts_explicit_zero_usage_and_retains_counts_on_null_updates() {
    // Regression control for sparse cumulative usage.
    for (start_input, delta_input, read, write, expected_input) in [
        (None, json!(0), 0_u64, 0, 0),
        (Some(json!(11)), Value::Null, 2, 3, 11),
    ] {
        let mut frames = text_turn(Some(SERVED_MODEL));
        frames[0]["message"]["usage"] = json!({
            "output_tokens":1,"cache_read_input_tokens":read,"cache_creation_input_tokens":write
        });
        set_field(
            &mut frames[0]["message"]["usage"],
            "input_tokens",
            start_input,
        );
        frames[4]["usage"] = json!({
            "input_tokens":delta_input,"output_tokens":0,
            "cache_read_input_tokens":null,"cache_creation_input_tokens":null
        });
        let (result, events, _) = stream(frames).await;
        let reply = result.unwrap();
        assert_text_reply(&reply);
        assert_eq!(events, [text_delta()]);
        assert_eq!(
            reply.token_usage.input_tokens,
            expected_input + read + write
        );
        assert_eq!(reply.token_usage.output_tokens, 0);
        assert_eq!(reply.token_usage.cache_read_input_tokens, read);
        assert_eq!(reply.token_usage.cache_write_input_tokens, write);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn preserves_typed_broken_argument_failure_after_a_complete_tool() {
    let mut frames = two_tools();
    let broken = format!(r#"{{"query":"{ARGUMENT}"#);
    frames.insert(6, argument_delta(1, &broken));
    let (result, events, recorded) = stream(frames).await;
    assert!(events.starts_with(&tool_deltas()));
    assert_integrity_failure(result, &recorded, "broken tool JSON", Some(broken.len()));
}

fn whitespace_tool_turn(initial_input: Option<Value>) -> Vec<Value> {
    let mut frames = two_tools();
    set_field(&mut frames[5]["content_block"], "input", initial_input);
    frames.splice(
        6..6,
        [" \t", "\n "].map(|fragment| argument_delta(1, fragment)),
    );
    frames
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_whitespace_only_streamed_arguments() {
    for (case, initial_input) in [
        ("whitespace after an empty initial object", Some(json!({}))),
        ("whitespace without initial input", None),
    ] {
        let (result, _, recorded) = stream(whitespace_tool_turn(initial_input)).await;
        assert_integrity_failure(result, &recorded, case, Some(4));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn buffered_chat_preserves_whitespace_only_sse_arguments_as_empty_object() {
    let frames = whitespace_tool_turn(Some(json!({})));
    let upstream = FakeHttpClient::new(CannedResponse::sse(sse_bytes(frames)));
    let model = bound_model(&upstream.base_url());
    let reply = model
        .agent()
        .chat(&[user_message(PROMPT)], &[], &mut fresh_budget())
        .await
        .unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.message.tool_calls.len(), 2);
    assert_eq!(
        reply.message.tool_calls[1],
        ToolCallMessage {
            id: SECOND_ID.into(),
            name: TOOL.into(),
            arguments: json!({}),
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_event_json_is_private_and_cannot_complete_a_partial_turn() {
    let mut frames = complete_tool_turn();
    let terminal = frames.split_off(5);
    let mut body = sse_bytes(frames);
    let malformed = format!(
        "event: content_block_delta\ndata: {{\"{RAW_ERROR_FIELD}\":\"{KEY}{}\n\n",
        "x".repeat(2048)
    );
    body.extend_from_slice(malformed.as_bytes());
    body.extend(sse_bytes(terminal));
    let (result, events, recorded) = stream_response(CannedResponse::sse(body)).await;
    assert_eq!(events, tool_deltas());
    assert_integrity_failure(result, &recorded, "malformed SSE JSON", None);
}
