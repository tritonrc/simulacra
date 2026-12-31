use super::*;
use simulacra_types::{ProviderStreamEvent, ProviderStreamSink};
use std::sync::Mutex;

fn event(kind: &str, fields: Value) -> Value {
    let mut fields = fields;
    fields["event_type"] = json!(kind);
    fields
}

fn sse(events: &[Value]) -> Vec<u8> {
    events
        .iter()
        .flat_map(|event| {
            let kind = event["event_type"].as_str().unwrap();
            format!("event: {kind}\ndata: {event}\n\n").into_bytes()
        })
        .collect()
}

fn streamed(events: &[Value]) -> CannedResponse {
    let mut body = sse(events);
    body.extend_from_slice(b"event: done\ndata: [DONE]\n\n");
    CannedResponse::sse(body)
}

fn start(index: u64, step: Value) -> Value {
    event("step.start", json!({"index":index,"step":step}))
}

fn delta(index: u64, delta: Value) -> Value {
    event("step.delta", json!({"index":index,"delta":delta}))
}

fn stop(index: u64, usage: Value) -> Value {
    event("step.stop", json!({"index":index,"usage":usage}))
}

fn terminal(interaction: Value) -> Value {
    event("interaction.completed", json!({"interaction":interaction}))
}

pub(super) fn canned_turn(mut interaction: Value) -> CannedResponse {
    let steps = interaction
        .as_object_mut()
        .unwrap()
        .remove("steps")
        .unwrap();
    let mut events = Vec::new();
    for (index, step) in (0..).zip(steps.as_array().unwrap()) {
        if step["type"] == "model_output" {
            events.push(start(index, json!({"type":"model_output"})));
            events.push(delta(index, step["content"][0].clone()));
        } else {
            events.push(start(index, step.clone()));
        }
        events.push(event("step.stop", json!({"index":index})));
    }
    events.push(terminal(interaction));
    streamed(&events)
}

#[derive(Default)]
struct Events(Mutex<Vec<ProviderStreamEvent>>);

impl ProviderStreamSink for Events {
    fn emit(&self, event: ProviderStreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[tokio::test]
async fn indexed_sse_reassembles_parallel_calls_with_or_without_terminal_steps() {
    let signature = "c3RyZWFtZWQ=";
    let thought = json!({"type":"thought","signature":signature});
    let output = text_step("model_output", "Hello!");
    let a = call("a", "lookup", json!({"q":"one"}));
    let b = call("b", "other", json!({"q":"two"}));
    let final_steps = vec![thought, output, a.clone(), b];
    for include_steps in [false, true] {
        let mut final_interaction = interaction("requires_action", final_steps.clone());
        if !include_steps {
            final_interaction.as_object_mut().unwrap().remove("steps");
            final_interaction.as_object_mut().unwrap().remove("usage");
        }
        let last_stop = if include_steps {
            json!({"total_input_tokens":20,"total_cached_tokens":7,"total_output_tokens":3,"total_thought_tokens":2})
        } else {
            usage()
        };
        let fake = FakeHttpClient::new(streamed(&[
            event(
                "interaction.created",
                json!({"interaction":{"id":"v1_fixture","status":"in_progress","object":"interaction","model":RESPONSE_MODEL}}),
            ),
            event(
                "interaction.status_update",
                json!({"interaction_id":"v1_fixture","status":"in_progress"}),
            ),
            start(0, json!({"type":"thought"})),
            delta(0, json!({"type":"thought_signature","signature":signature})),
            stop(0, json!({"total_input_tokens":20,"total_thought_tokens":1})),
            start(1, json!({"type":"model_output"})),
            delta(1, json!({"type":"text","text":"Hello"})),
            delta(1, json!({"type":"text","text":"!"})),
            stop(1, json!({"total_input_tokens":20,"total_output_tokens":2})),
            start(2, a.clone()),
            stop(2, json!({"total_input_tokens":20,"total_output_tokens":3})),
            start(3, call("b", "other", json!({}))),
            delta(3, json!({"type":"arguments_delta","arguments":"{\"q\":"})),
            delta(3, json!({"type":"arguments_delta","arguments":"\"two\"}"})),
            stop(3, last_stop),
            terminal(final_interaction),
        ]));
        let sink = Events::default();
        let agent = resolved(&fake.base_url()).agent();
        let request = user_message("Greet and look up both");
        let messages = [request];
        let tools = [tool("lookup"), tool("other")];
        let reply = agent
            .as_streaming()
            .unwrap()
            .chat_stream(&messages, &tools, &mut fresh_budget(), &sink)
            .await
            .unwrap();
        assert_eq!(wire(&fake, 0)["stream"], true);
        history::assert_calls(&reply);
        assert_usage(&reply);
        assert_eq!(reply.message.content, "Hello!");

        let mut visible = String::new();
        let mut tools = std::collections::BTreeMap::new();
        for event in sink.0.into_inner().unwrap() {
            match event {
                ProviderStreamEvent::TextDelta { text } => visible.push_str(&text),
                ProviderStreamEvent::ToolCallDelta {
                    index,
                    tool_call_id,
                    name,
                    arguments_delta,
                } => {
                    let state = tools.entry(index).or_insert((None, None, String::new()));
                    state.0 = tool_call_id.or(state.0.take());
                    state.1 = name.or(state.1.take());
                    state.2.push_str(&arguments_delta);
                }
                other => assert!(!format!("{other:?}").contains(signature)),
            }
        }
        assert_eq!(visible, "Hello!");
        assert_eq!(tools.len(), 2);
        for (state, expected) in tools.values().zip(&reply.message.tool_calls) {
            assert_eq!(state.0.as_deref(), Some(expected.id.as_str()));
            assert_eq!(state.1.as_deref(), Some(expected.name.as_str()));
            assert_eq!(
                serde_json::from_str::<Value>(&state.2).unwrap(),
                expected.arguments
            );
        }
        let follow_up = text_upstream();
        let [request] = messages;
        let history = [
            request,
            reply.message,
            history::result("a", "one"),
            history::result("b", "two"),
        ];
        resolved(&follow_up.base_url())
            .agent()
            .chat(&history, &[], &mut fresh_budget())
            .await
            .unwrap();
        history::assert_replayed_turn(&wire(&follow_up, 0), &final_steps);
    }
}

#[tokio::test]
async fn terminal_steps_recover_partial_arguments_for_tool_use() {
    let arguments = json!({"q":"one"});
    let events = [
        start(0, call("a", "lookup", json!({}))),
        delta(0, json!({"type":"arguments_delta","arguments":"{\"q\":"})),
        terminal(interaction(
            "requires_action",
            vec![call("a", "lookup", arguments.clone())],
        )),
    ];
    let reply = reconcile(&events, &Events::default()).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    let [call] = reply.message.tool_calls.as_slice() else {
        panic!("expected one recovered call");
    };
    assert_eq!(call.id, "a");
    assert_eq!(call.name, "lookup");
    assert_eq!(call.arguments, arguments);
}

#[tokio::test]
async fn terminal_function_call_requires_arguments_even_with_complete_deltas() {
    let call_without_arguments = json!({"type":"function_call","id":"a","name":"lookup"});
    let mut final_interaction =
        interaction("requires_action", vec![call_without_arguments.clone()]);
    let steps = final_interaction
        .as_object_mut()
        .unwrap()
        .remove("steps")
        .unwrap();
    let mut events = [
        start(0, call_without_arguments),
        delta(0, json!({"type":"arguments_delta","arguments":"{\"q\":"})),
        delta(0, json!({"type":"arguments_delta","arguments":"\"one\"}"})),
        stop(0, usage()),
        terminal(final_interaction.clone()),
    ];
    let reply = reconcile(&events, &Events::default()).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    let [call] = reply.message.tool_calls.as_slice() else {
        panic!("expected one call assembled from deltas");
    };
    assert_eq!(call.arguments, json!({"q":"one"}));

    final_interaction["steps"] = steps;
    events[4] = terminal(final_interaction);
    let result = reconcile(&events, &Events::default()).await;
    assert!(
        matches!(&result, Err(ProviderError::Other(message)) if message.starts_with("invalid provider response")),
        "expected malformed response, got {result:?}"
    );
}

#[tokio::test]
async fn conflicting_streamed_calls_are_rejected() {
    let a = call("a", "lookup", json!({"q":"one"}));
    let tools = [tool("lookup")];
    for (case, canned) in [
        (
            "terminal call id differs",
            streamed(&[
                start(0, call("a", "lookup", json!({}))),
                delta(0, json!({"type":"arguments_delta","arguments":"{\"q\":"})),
                terminal(interaction(
                    "requires_action",
                    vec![call("b", "lookup", json!({"q":"one"}))],
                )),
            ]),
        ),
        (
            "terminal arguments differ",
            streamed(&[
                start(0, a.clone()),
                stop(0, usage()),
                terminal(interaction(
                    "requires_action",
                    vec![call("a", "lookup", json!({"q":"two"}))],
                )),
            ]),
        ),
        (
            "partial arguments differ by a byte",
            streamed(&[
                start(0, call("a", "lookup", json!({}))),
                delta(0, json!({"type":"arguments_delta","arguments":"{\"q\": "})),
                terminal(interaction("requires_action", vec![a.clone()])),
            ]),
        ),
        (
            "duplicate id at another index",
            canned_turn(interaction("requires_action", vec![a.clone(), a])),
        ),
    ] {
        let fake = FakeHttpClient::new(canned);
        let agent = resolved(&fake.base_url()).agent();
        assert!(
            chat_stream_with_tools(&*agent, &tools, &mut fresh_budget())
                .await
                .is_err(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn eof_in_band_error_and_malformed_streamed_arguments_cannot_succeed() {
    let valid = call("a", "lookup", json!({"q":"one"}));
    let tools = [tool("lookup")];
    let error = event(
        "error",
        json!({"error":{"code":"urn:fixture:opaque-fault","message":KEY}}),
    );
    let terminal =
        terminal(json!({"id":"v1_fixture","model":RESPONSE_MODEL,"status":"requires_action"}));
    let control = [start(0, valid.clone()), stop(0, usage()), terminal.clone()];
    let fake = FakeHttpClient::new(streamed(&control));
    let agent = resolved(&fake.base_url()).agent();
    let reply = chat_stream_with_tools(&*agent, &tools, &mut fresh_budget())
        .await
        .unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.message.tool_calls.len(), 1);
    assert_eq!(reply.message.tool_calls[0].arguments, json!({"q":"one"}));
    for canned in [
        CannedResponse::sse(sse(&[start(0, valid.clone()), stop(0, usage())])),
        streamed(&[start(0, valid.clone()), stop(0, usage())]),
        streamed(&[start(0, valid), stop(0, usage()), error, terminal.clone()]),
        streamed(&[
            start(0, call("a", "lookup", json!({}))),
            delta(
                0,
                json!({"type":"arguments_delta","arguments":"{\"secret-argument\":"}),
            ),
            stop(0, usage()),
            terminal.clone(),
        ]),
        streamed(&[
            start(0, json!({"type":"function_call","id":"a","name":"lookup"})),
            delta(0, json!({"type":"arguments_delta","arguments":""})),
            stop(0, usage()),
            terminal,
        ]),
    ] {
        let fake = FakeHttpClient::new(canned);
        let agent = resolved(&fake.base_url()).agent();
        let error = chat_stream_with_tools(&*agent, &tools, &mut fresh_budget())
            .await
            .unwrap_err();
        assert!(error.rejected_usage().is_none());
        let rendered = format!("{error:?}");
        assert!(!rendered.contains(KEY) && !rendered.contains("secret-argument"));
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }
}

async fn reconcile(events: &[Value], sink: &Events) -> Result<ProviderResponse, ProviderError> {
    let fake = FakeHttpClient::new(streamed(events));
    let mut lookup = tool("lookup");
    lookup.input_schema = json!({"type":"object"});
    let result = resolved(&fake.base_url())
        .agent()
        .as_streaming()
        .unwrap()
        .chat_stream(&[user_message("hi")], &[lookup], &mut fresh_budget(), sink)
        .await;
    assert_eq!(wire(&fake, 0)["stream"], true);
    result
}

#[tokio::test]
async fn lifecycle_event_error_rejects_later_success_with_typed_diagnostic() {
    let mut events = [
        event(
            "interaction.created",
            json!({"interaction":{"id":"v1_fixture","status":"in_progress","model":RESPONSE_MODEL}}),
        ),
        event(
            "interaction.status_update",
            json!({"interaction_id":"v1_fixture","status":"in_progress"}),
        ),
        start(0, json!({"type":"model_output"})),
        delta(0, json!({"type":"text","text":"Hello"})),
        stop(0, usage()),
        terminal(interaction(
            "completed",
            vec![text_step("model_output", "Hello")],
        )),
    ];
    for event in &mut events[..3] {
        event["error"] = Value::Null;
    }
    let reply = reconcile(&events, &Events::default()).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert_eq!(reply.message.content, "Hello");

    for (index, event) in events[..3].iter().enumerate() {
        let kind = event["event_type"].as_str().unwrap();
        let mut events = events.clone();
        events[index]["error"] = json!({"code":"urn:fixture:UNAVAILABLE","message":KEY});
        let sink = Events::default();
        let error = reconcile(&events, &sink).await.expect_err(kind);
        assert!(
            matches!(&error, ProviderError::ServerError(_)),
            "{kind}: {error:?}"
        );
        assert!(error.is_retryable(), "{kind}");
        assert!(!error.to_string().contains(KEY), "{kind}");
        assert!(!format!("{error:?}").contains(KEY), "{kind}");
        assert!(sink.0.into_inner().unwrap().is_empty(), "{kind}");
    }
}

#[tokio::test]
async fn annotation_updates_usage_without_visible_text_and_null_keeps_totals() {
    let mut final_interaction = interaction("completed", vec![text_step("model_output", "Hello!")]);
    final_interaction.as_object_mut().unwrap().remove("usage");
    let events = [
        start(0, json!({"type":"model_output"})),
        event(
            "step.delta",
            json!({
                "index":0,"delta":{"type":"text","text":"Hello"},
                "metadata":{"total_usage":{"total_input_tokens":20,"total_output_tokens":1}}
            }),
        ),
        event(
            "step.delta",
            json!({
                "index":0,
                "delta":{
                    "type":"text_annotation_delta",
                    "annotation":{"type":"url_citation","url":"https://example.com","start_index":0,"end_index":5}
                },
                "metadata":{"total_usage":usage()}
            }),
        ),
        event(
            "step.delta",
            json!({
                "index":0,"delta":{"type":"text","text":"!"},
                "metadata":{"total_usage":null}
            }),
        ),
        stop(0, Value::Null),
        terminal(final_interaction),
    ];
    let sink = Events::default();
    let reply = reconcile(&events, &sink).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert_eq!(reply.message.content, "Hello!");
    assert_usage(&reply);
    assert_eq!(
        sink.0.into_inner().unwrap(),
        [
            ProviderStreamEvent::TextDelta {
                text: "Hello".into()
            },
            ProviderStreamEvent::TextDelta { text: "!".into() },
        ]
    );
}

const PARTIAL_ARGUMENTS: &str = "{\"q\":";

fn cutoff_prefix(call_index: u64) -> Vec<Value> {
    vec![
        start(0, json!({"type":"model_output"})),
        delta(0, json!({"type":"text","text":"Hel"})),
        stop(0, json!({"total_input_tokens":20,"total_output_tokens":1})),
        start(call_index, call("a", "lookup", json!({}))),
        delta(
            call_index,
            json!({"type":"arguments_delta","arguments":PARTIAL_ARGUMENTS}),
        ),
    ]
}

#[tokio::test]
async fn terminal_snapshots_reject_other_step_omissions() {
    let output = text_step("model_output", "Hello");
    let mut stopped_call = cutoff_prefix(1);
    stopped_call.extend([
        delta(1, json!({"type":"arguments_delta","arguments":"\"one\"}"})),
        stop(1, usage()),
    ]);
    for (case, mut events, status, steps) in [
        (
            "completed drops call",
            cutoff_prefix(1),
            "completed",
            vec![output.clone()],
        ),
        (
            "incomplete drops text",
            cutoff_prefix(1),
            "incomplete",
            vec![],
        ),
        (
            "incomplete drops call after an index gap",
            cutoff_prefix(2),
            "incomplete",
            vec![output.clone()],
        ),
        (
            "incomplete drops stopped call",
            stopped_call,
            "incomplete",
            vec![output],
        ),
        (
            "requires_action has empty steps after a stopped call",
            vec![
                start(0, call("a", "lookup", json!({"q":"one"}))),
                stop(0, usage()),
            ],
            "requires_action",
            vec![],
        ),
    ] {
        events.push(terminal(interaction(status, steps)));
        assert!(
            reconcile(&events, &Events::default()).await.is_err(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn incomplete_stream_preserves_text_with_an_interrupted_call() {
    let output = text_step("model_output", "Hello");
    for (case, final_interaction, expected_text) in [
        (
            "call omitted",
            interaction("incomplete", vec![output.clone()]),
            vec!["Hel", "lo"],
        ),
        (
            "call included",
            interaction(
                "incomplete",
                vec![output, call("a", "lookup", json!({"q":"one"}))],
            ),
            vec!["Hel", "lo"],
        ),
        ("no steps field", incomplete_without_steps(), vec!["Hel"]),
    ] {
        let mut events = cutoff_prefix(1);
        events.push(terminal(final_interaction));
        let sink = Events::default();
        let reply = reconcile(&events, &sink)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert_eq!(reply.finish_reason, FinishReason::MaxTokens);
        assert_eq!(reply.message.content, expected_text.concat());
        assert!(reply.message.tool_calls.is_empty());
        assert_usage(&reply);

        let mut text = Vec::new();
        let mut call_deltas = Vec::new();
        for event in sink.0.into_inner().unwrap() {
            match event {
                ProviderStreamEvent::TextDelta { text: part } => text.push(part),
                ProviderStreamEvent::ToolCallDelta {
                    index,
                    tool_call_id,
                    name,
                    arguments_delta,
                } => call_deltas.push((index, tool_call_id, name, arguments_delta)),
                _ => {}
            }
        }
        assert_eq!(text, expected_text);
        assert_eq!(
            call_deltas,
            [
                (
                    1,
                    Some("a".to_owned()),
                    Some("lookup".to_owned()),
                    String::new()
                ),
                (1, None, None, PARTIAL_ARGUMENTS.to_owned()),
            ]
        );
    }
}

#[tokio::test]
async fn incomplete_stream_preserves_text_with_two_omitted_interrupted_calls() {
    let mut events = cutoff_prefix(1);
    events.extend([
        start(2, call("b", "lookup", json!({}))),
        delta(
            2,
            json!({"type":"arguments_delta","arguments":PARTIAL_ARGUMENTS}),
        ),
        terminal(interaction(
            "incomplete",
            vec![text_step("model_output", "Hello")],
        )),
    ]);
    let reply = reconcile(&events, &Events::default()).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::MaxTokens);
    assert_eq!(reply.message.content, "Hello");
    assert!(reply.message.tool_calls.is_empty());
    assert_usage(&reply);
}

fn incomplete_without_steps() -> Value {
    let mut final_interaction = interaction("incomplete", vec![]);
    final_interaction.as_object_mut().unwrap().remove("steps");
    final_interaction
}

#[tokio::test]
async fn incomplete_stream_without_steps_rejects_an_index_gap() {
    let mut events = cutoff_prefix(2);
    events.push(terminal(incomplete_without_steps()));
    let result = reconcile(&events, &Events::default()).await;
    assert!(
        matches!(&result, Err(ProviderError::Other(message)) if message.starts_with("invalid provider response")),
        "expected malformed response, got {result:?}"
    );
}

#[tokio::test]
async fn incomplete_stream_emits_terminal_only_text_once() {
    let events = [terminal(interaction(
        "incomplete",
        vec![text_step("model_output", "Hello")],
    ))];
    let sink = Events::default();
    let reply = reconcile(&events, &sink).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::MaxTokens);
    assert_eq!(reply.message.content, "Hello");
    assert!(reply.message.tool_calls.is_empty());
    assert_eq!(
        sink.0.into_inner().unwrap(),
        [ProviderStreamEvent::TextDelta {
            text: "Hello".into()
        }]
    );
}

#[tokio::test]
async fn incomplete_stream_rejects_conflicting_terminal_steps() {
    for (case, index, conflicting_step) in [
        ("divergent text", 0, text_step("model_output", "Goodbye")),
        ("mismatched kind", 1, text_step("model_output", "More")),
        (
            "changed call id",
            1,
            call("b", "lookup", json!({"q":"one"})),
        ),
    ] {
        let mut steps = vec![
            text_step("model_output", "Hello"),
            call("a", "lookup", json!({"q":"one"})),
        ];
        steps[index] = conflicting_step;
        let mut events = cutoff_prefix(1);
        events.push(terminal(interaction("incomplete", steps)));
        let result = reconcile(&events, &Events::default()).await;
        assert!(
            matches!(&result, Err(ProviderError::Other(message)) if message.starts_with("invalid provider response")),
            "{case}: expected malformed response, got {result:?}"
        );
    }
}

#[tokio::test]
async fn terminal_reconciliation_errors_return_no_dispatchable_reply() {
    let valid = call("a", "lookup", json!({"q":"one"}));
    let text = delta(1, json!({"type":"text","text":"Hello"}));
    let thought = json!({"type":"thought","signature":"Yg=="});
    let signature = delta(1, json!({"type":"thought_signature","signature":"YQ=="}));
    let divergent = text_step("model_output", "Help");
    let output = "model_output";
    for (case, mismatch) in [
        ("divergent text", Some((output, &text, &divergent))),
        ("mismatched kind", Some((output, &text, &thought))),
        (
            "conflicting signature",
            Some(("thought", &signature, &thought)),
        ),
        ("omitted trailing call with a valid retained call", None),
    ] {
        let mut events = vec![start(0, valid.clone()), stop(0, usage())];
        let steps = if let Some((kind, fragment, step)) = mismatch {
            events.extend([
                start(1, json!({"type":kind})),
                fragment.clone(),
                stop(1, usage()),
            ]);
            vec![valid.clone(), step.clone()]
        } else {
            events.push(start(1, call("b", "lookup", json!({"q":"two"}))));
            vec![valid.clone()]
        };
        events.push(terminal(interaction("requires_action", steps)));
        assert!(
            reconcile(&events, &Events::default()).await.is_err(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn terminal_output_emits_only_missing_text_and_correlated_call_deltas() {
    for (prefix, expected_text) in [("", vec!["Hello!"]), ("Hello", vec!["Hello", "!"])] {
        let mut events = Vec::new();
        if !prefix.is_empty() {
            events.extend([
                start(0, json!({"type":"model_output"})),
                delta(0, json!({"type":"text","text":prefix})),
                stop(0, usage()),
            ]);
        }
        let arguments = json!({"q":"one"});
        events.push(terminal(interaction(
            "requires_action",
            vec![
                text_step("model_output", "Hello!"),
                call("a", "lookup", arguments.clone()),
            ],
        )));
        let sink = Events::default();
        let reply = reconcile(&events, &sink).await.unwrap();
        assert_eq!(reply.finish_reason, FinishReason::ToolUse);
        assert_eq!(reply.message.content, "Hello!");
        assert_eq!(reply.message.tool_calls.len(), 1);
        let call = &reply.message.tool_calls[0];
        assert_eq!(call.arguments, arguments);
        let (mut text, mut encoded) = (Vec::new(), String::new());
        let (mut id, mut name) = (None, None);
        for event in sink.0.into_inner().unwrap() {
            match event {
                ProviderStreamEvent::TextDelta { text: part } => text.push(part),
                ProviderStreamEvent::ToolCallDelta {
                    index,
                    tool_call_id,
                    name: part_name,
                    arguments_delta,
                } => {
                    assert_eq!(index, 1);
                    id = tool_call_id.or(id);
                    name = part_name.or(name);
                    encoded.push_str(&arguments_delta);
                }
                _ => {}
            }
        }
        assert_eq!(text, expected_text);
        assert_eq!(id.as_deref(), Some(call.id.as_str()));
        assert_eq!(name.as_deref(), Some(call.name.as_str()));
        assert_eq!((call.id.as_str(), call.name.as_str()), ("a", "lookup"));
        assert_eq!(serde_json::from_str::<Value>(&encoded).unwrap(), arguments);
    }
}

#[tokio::test]
async fn terminal_thought_omissions_preserve_streamed_signature_and_summary_on_replay() {
    let signature = "c3RyZWFtZWQ=";
    let summary = json!({"type":"text","text":"private thought summary"});
    let output = text_step("model_output", "Visible answer");
    let bare_thought = json!({"type":"thought"});
    let events = [
        start(0, bare_thought.clone()),
        delta(0, json!({"type":"thought_signature","signature":signature})),
        delta(0, json!({"type":"thought_summary","content":summary})),
        stop(0, usage()),
        terminal(interaction("completed", vec![bare_thought, output])),
    ];
    let reply = reconcile(&events, &Events::default()).await.unwrap();
    assert_eq!(reply.message.content, "Visible answer");
    let follow_up = text_upstream();
    let messages = [user_message("hi"), reply.message, user_message("Continue")];
    let agent = resolved(&follow_up.base_url()).agent();
    agent
        .chat(&messages, &[], &mut fresh_budget())
        .await
        .unwrap();
    let body = wire(&follow_up, 0);
    let thought = history::steps(&body)
        .iter()
        .find(|step| step["type"] == "thought")
        .unwrap();
    assert_eq!(thought["summary"], json!([summary]));
    assert_eq!(thought["signature"], signature);
}

#[tokio::test]
async fn unrelated_notifications_are_ignored_but_unknown_step_payloads_reject_the_call() {
    let mut events = [
        start(0, call("a", "lookup", json!({}))),
        event("interaction.future_notification", json!({})),
        delta(0, json!({"type":"arguments_delta","arguments":""})),
        stop(0, usage()),
        terminal(json!({"id":"v1_fixture","model":RESPONSE_MODEL,"status":"requires_action"})),
    ];
    let reply = reconcile(&events, &Events::default()).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.message.tool_calls.len(), 1);
    assert_eq!(reply.message.tool_calls[0].arguments, json!({}));

    for unknown in [
        event("step.future", json!({"index":0})),
        start(1, json!({"type":"future_step"})),
        delta(0, json!({"type":"future_delta"})),
    ] {
        let context = unknown.to_string();
        events[1] = unknown;
        assert!(
            reconcile(&events, &Events::default()).await.is_err(),
            "{context}"
        );
    }
}

#[tokio::test]
async fn text_is_emitted_before_the_server_sends_the_terminal_event() {
    use std::{io::Write, net::TcpStream, sync::mpsc, time::Duration};
    use tokio::net::TcpListener;

    struct Signal(mpsc::Sender<()>);
    impl ProviderStreamSink for Signal {
        fn emit(&self, event: ProviderStreamEvent) {
            if matches!(event, ProviderStreamEvent::TextDelta { .. }) {
                let _ = self.0.send(());
            }
        }
    }

    let limit = Duration::from_secs(5);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent = resolved(&format!("http://{}", listener.local_addr().unwrap())).agent();
    let (seen, observed) = mpsc::channel();
    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket: TcpStream = socket.into_std().unwrap();
        tokio::task::spawn_blocking(move || {
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(limit)).unwrap();
            socket.set_write_timeout(Some(limit)).unwrap();
            support::read_http_request(&mut socket).unwrap();
            let prefix = sse(&[start(0, json!({"type":"model_output"})), delta(0, json!({"type":"text","text":"hello"}))]);
            let suffix = sse(&[stop(0, usage()), terminal(interaction("completed", vec![text_step("model_output", "hello")]))]);
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", prefix.len() + suffix.len()).unwrap();
            socket.write_all(&prefix).unwrap();
            observed.recv_timeout(limit).expect("text delta before terminal SSE bytes");
            socket.write_all(&suffix).unwrap();
        }).await.unwrap();
    };
    let messages = [user_message("hi")];
    let mut budget = fresh_budget();
    let sink = Signal(seen);
    let client = agent
        .as_streaming()
        .unwrap()
        .chat_stream(&messages, &[], &mut budget, &sink);
    let ((), response) = tokio::time::timeout(limit * 2, async { tokio::join!(server, client) })
        .await
        .unwrap();
    assert_eq!(response.unwrap().message.content, "hello");
}
