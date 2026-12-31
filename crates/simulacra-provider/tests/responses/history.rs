use super::*;

#[path = "../support/hydrated_text.rs"]
mod hydrated_text;
use hydrated_text::{HydratedText, use_legacy_text_positions};

fn is_message(item: &Value, role: &str, expected: &str) -> bool {
    let kind = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    item["role"] == role
        && item.get("type").is_none_or(|kind| kind == "message")
        && is_text(&item["content"], kind, expected)
}

fn is_text(content: &Value, kind: &str, expected: &str) -> bool {
    if let Some(text) = content.as_str() {
        return text == expected;
    }
    content.as_array().is_some_and(|parts| {
        let text: Option<String> = parts
            .iter()
            .map(|part| {
                if part["type"] == kind {
                    part["text"].as_str()
                } else {
                    None
                }
            })
            .collect();
        text.as_deref() == Some(expected)
    })
}

fn encrypted_reasoning() -> Value {
    json!({"type":"reasoning","id":"rs_orphan","encrypted_content":RAW,"summary":[]})
}

fn second_reasoning() -> Value {
    json!({"type":"reasoning","id":"rs_b","encrypted_content":"opaque-b","summary":[]})
}

async fn reply_to(payload: Value) -> ProviderResponse {
    let server = FakeHttpClient::new(CannedResponse::json(200, payload));
    chat(&*model_at(&server.base_url()).agent()).await.unwrap()
}

async fn send_follow_up(history: &[Message]) -> Value {
    let server = FakeHttpClient::new(CannedResponse::json(
        200,
        response(json!([text_item("done")])),
    ));
    model_at(&server.base_url())
        .agent()
        .chat(history, &[lookup()], &mut fresh_budget())
        .await
        .unwrap();
    body(&server.first_request())
}

async fn follow_up(assistant: Message) {
    assert!(assistant.tool_calls.is_empty());
    let history = [user_message("inspect"), assistant, user_message("continue")];
    let sent = send_follow_up(&history).await;
    let input = sent["input"].as_array().unwrap();
    assert!(is_message(input.last().unwrap(), "user", "continue"));
    assert!(
        input
            .iter()
            .all(|item| !matches!(item["type"].as_str(), Some("reasoning" | "function_call"))),
        "orphaned reasoning or discarded call was replayed: {input:?}"
    );
}

const FIRST_SEGMENT: &str = "first ";
const SECOND_SEGMENT: &str = "second";
const REPLACEMENT: &str = "new response";

#[tokio::test]
async fn hydrated_history_preserves_original_items_and_phases() {
    assert_hydrated_history(HydratedText::Unchanged, 2).await;
}

#[tokio::test]
async fn equal_length_replacement_drops_stale_text_metadata() {
    assert_eq!(
        REPLACEMENT.len(),
        FIRST_SEGMENT.len() + SECOND_SEGMENT.len()
    );
    assert_hydrated_history(HydratedText::Edited(REPLACEMENT), 2).await;
}

#[tokio::test]
async fn equal_length_second_segment_edit_drops_metadata_for_both_segments() {
    let replacement = "edited";
    assert_eq!(replacement.len(), SECOND_SEGMENT.len());
    let text = format!("{FIRST_SEGMENT}{replacement}");
    assert_hydrated_history(HydratedText::Edited(&text), 2).await;
}

#[tokio::test]
async fn hydrated_byte_count_only_markers_drop_unverifiable_text_metadata() {
    assert_hydrated_history(HydratedText::LegacyMarkers, 2).await;
}

#[tokio::test]
async fn removing_the_first_segment_drops_stale_text_metadata() {
    assert_hydrated_history(HydratedText::Edited(SECOND_SEGMENT), 2).await;
}

#[tokio::test]
async fn truncation_marker_drops_stale_text_metadata() {
    assert_hydrated_history(HydratedText::Edited("\n[…truncated — 12 chars total]"), 2).await;
}

#[tokio::test]
async fn removing_all_text_preserves_only_call_metadata() {
    assert_hydrated_history(HydratedText::Edited(""), 2).await;
}

#[tokio::test]
async fn removed_call_does_not_donate_reasoning_to_replacement_text() {
    assert_hydrated_history(HydratedText::Edited(REPLACEMENT), 1).await;
}

async fn assert_hydrated_history(text: HydratedText<'_>, call_count: usize) {
    let reasoning = ["rs_first", "rs_second", "rs_a", "rs_b"].map(|id| {
        json!({"type":"reasoning","id":id,"encrypted_content":format!("opaque-{id}"),"summary":[]})
    });
    let mut first = text_item(FIRST_SEGMENT);
    first["phase"] = json!("commentary");
    let mut second = text_item(SECOND_SEGMENT);
    second["id"] = json!("msg_second");
    second["phase"] = json!("final_answer");
    let calls = [
        function("fc_a", "call_a", r#"{"id":1}"#),
        function("fc_b", "call_b", r#"{"id":2,"limit":3}"#),
    ];
    let output = json!([
        reasoning[0],
        first,
        reasoning[2],
        calls[0],
        reasoning[3],
        calls[1],
        reasoning[1],
        second
    ]);
    let reply = reply_to(response(output)).await;
    for block in &reply.message.provider_content {
        if block.value["type"] != "reasoning" {
            let stored = block.value.to_string();
            assert!(
                !stored.contains(FIRST_SEGMENT) && !stored.contains(SECOND_SEGMENT),
                "visible text copied into provider metadata: {stored}"
            );
        }
    }
    let mut assistant: Message =
        serde_json::from_slice(&serde_json::to_vec(&reply.message).unwrap()).unwrap();
    let original = format!("{FIRST_SEGMENT}{SECOND_SEGMENT}");
    assert_eq!(assistant.content, original);
    assert_eq!(assistant.tool_calls.len(), calls.len());

    let fallback_text = match text {
        HydratedText::Unchanged => None,
        HydratedText::Edited(text) => {
            assistant.content = text.into();
            Some(text)
        }
        HydratedText::LegacyMarkers => {
            use_legacy_text_positions(&mut assistant, 2);
            Some(original.as_str())
        }
    };
    assistant.tool_calls.truncate(call_count);
    let results =
        [("call_a", "first result"), ("call_b", "second result")].map(|(id, text)| Message {
            role: Role::Tool,
            tool_call_id: Some(id.into()),
            ..user_message(text)
        });
    let mut history = vec![user_message("inspect"), assistant];
    history.extend_from_slice(&results[..call_count]);
    let sent = send_follow_up(&history).await;
    let [user, rest @ ..] = sent["input"].as_array().unwrap().as_slice() else {
        panic!("missing history: {sent}");
    };
    assert!(is_message(user, "user", "inspect"), "{user}");
    assert!(rest.len() >= call_count, "missing tool results: {rest:?}");
    let (steps, outputs) = rest.split_at(rest.len() - call_count);
    let tools = if let Some(text) = fallback_text {
        let (messages, tools): (Vec<_>, Vec<_>) =
            steps.iter().partition(|item| item["role"] == "assistant");
        assert_eq!(messages.len(), usize::from(!text.is_empty()), "{rest:?}");
        if let [message] = messages.as_slice() {
            assert!(is_message(message, "assistant", text), "{message}");
            assert!(message["phase"].is_null(), "{message}");
        }
        tools
    } else {
        let [before_first, first, tools @ .., before_second, second] = steps else {
            panic!("missing original text segments: {steps:?}");
        };
        assert_eq!(before_first, &reasoning[0]);
        assert!(is_message(first, "assistant", FIRST_SEGMENT));
        assert_eq!(first["phase"], "commentary");
        assert_eq!(before_second, &reasoning[1]);
        assert!(is_message(second, "assistant", SECOND_SEGMENT));
        assert_eq!(second["phase"], "final_answer");
        tools.iter().collect()
    };
    assert_eq!(tools.len(), 2 * call_count, "{rest:?}");
    for (i, result) in outputs.iter().enumerate() {
        let call = tools[2 * i + 1];
        assert!(
            steps
                .windows(2)
                .any(|pair| pair[0] == reasoning[2 + i] && &pair[1] == call),
            "{rest:?}"
        );
        for field in ["type", "call_id", "name"] {
            assert_eq!(call[field], calls[i][field], "{field}");
        }
        let arguments = [call, &calls[i]].map(|item| {
            serde_json::from_str::<Value>(item["arguments"].as_str().unwrap()).unwrap()
        });
        assert_eq!(arguments[0], arguments[1]);
        assert_eq!(result["type"], "function_call_output");
        assert_eq!(result["call_id"], calls[i]["call_id"]);
        assert!(is_text(
            &result["output"],
            "input_text",
            &results[i].content
        ));
    }
}

async fn replayed_text(
    case: &str,
    assistant: Message,
    expected_reasoning: Option<&Value>,
) -> Value {
    assert_eq!(assistant.content, "checking", "{case}");
    assert!(assistant.tool_calls.is_empty(), "{case}");
    let history = [user_message("inspect"), assistant, user_message("continue")];
    let sent = send_follow_up(&history).await;
    let input = sent["input"].as_array().unwrap();
    let (user, assistant, next) = match (input.as_slice(), expected_reasoning) {
        ([user, assistant, next], None) => (user, assistant, next),
        ([user, reasoning, assistant, next], Some(expected)) => {
            assert_eq!(reasoning, expected, "{case}");
            (user, assistant, next)
        }
        _ => panic!("{case}: unexpected history {input:?}"),
    };
    assert!(is_message(user, "user", "inspect"), "{case}");
    assert!(is_message(assistant, "assistant", "checking"), "{case}");
    assert!(is_message(next, "user", "continue"), "{case}");
    assistant.clone()
}

#[tokio::test]
async fn max_tokens_replays_commentary_and_only_its_reasoning() {
    let mut commentary = text_item("checking");
    commentary["phase"] = json!("commentary");
    let mut partial = function("fc_a", "call_a", r#"{"id":"#);
    partial["status"] = json!("incomplete");
    let first = encrypted_reasoning();
    for (case, output, expected_reasoning) in [
        (
            "partial before commentary",
            json!([first, partial, commentary]),
            None,
        ),
        (
            "partial after commentary",
            json!([first, commentary, second_reasoning(), partial]),
            Some(&first),
        ),
    ] {
        let mut payload = response(output);
        payload["status"] = json!("incomplete");
        payload["incomplete_details"] = json!({"reason":"max_output_tokens"});
        let reply = reply_to(payload).await;
        assert_eq!(reply.finish_reason, FinishReason::MaxTokens, "{case}");
        let assistant = replayed_text(case, reply.message, expected_reasoning).await;
        assert_eq!(assistant["phase"], "commentary", "{case}");
    }
}

#[tokio::test]
async fn refusal_drops_reasoning_for_discarded_items_but_keeps_reasoning_for_text() {
    let refusal_part = json!({"type":"refusal","refusal":"Cannot do that"});
    let mut refusal = text_item("");
    refusal["content"] = json!([refusal_part]);
    let text = text_item("checking");
    let mut refusal_first = text.clone();
    refusal_first["content"] = json!([refusal_part, text["content"][0]]);
    let mut text_first = text.clone();
    text_first["content"] = json!([text["content"][0], refusal_part]);
    let call = function("fc_a", "call_a", r#"{"id":1}"#);
    let first = encrypted_reasoning();
    let later = second_reasoning();
    for (case, output, expected_reasoning) in [
        (
            "refusal before text in one message",
            json!([first, refusal_first]),
            None,
        ),
        (
            "text before refusal in one message",
            json!([first, text_first]),
            Some(&first),
        ),
        (
            "refusal before call",
            json!([refusal, first, call, text]),
            None,
        ),
        (
            "refusal after call",
            json!([first, call, refusal, text]),
            None,
        ),
        (
            "reasoning after refusal",
            json!([first, refusal, later, text]),
            Some(&later),
        ),
    ] {
        let reply = reply_to(response(output)).await;
        assert_eq!(reply.finish_reason, FinishReason::Refusal, "{case}");
        replayed_text(case, reply.message, expected_reasoning).await;
    }
}

#[tokio::test]
async fn editing_out_the_only_call_drops_orphaned_reasoning_before_follow_up() {
    let call = function("fc_a", "call_a", r#"{"id":1}"#);
    let mut reply = reply_to(response(json!([encrypted_reasoning(), call]))).await;
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.message.tool_calls.len(), 1);
    reply.message.tool_calls.clear();
    follow_up(reply.message).await;
}

#[tokio::test]
async fn removing_the_first_call_drops_only_its_reasoning() {
    let reasoning = [encrypted_reasoning(), second_reasoning()];
    let calls = [
        function("fc_a", "call_a", r#"{"id":1}"#),
        function("fc_b", "call_b", r#"{"id":2}"#),
    ];
    let output = json!([reasoning[0], calls[0], reasoning[1], calls[1]]);
    let reply = reply_to(response(output)).await;
    let results = ["call_a", "call_b"].map(|id| Message {
        role: Role::Tool,
        tool_call_id: Some(id.into()),
        ..user_message("result")
    });

    let mut edited = reply.message.clone();
    edited.tool_calls.retain(|call| call.id != "call_a");
    for (start, assistant) in [reply.message, edited].into_iter().enumerate() {
        let mut history = vec![user_message("inspect"), assistant];
        history.extend_from_slice(&results[start..]);
        let sent = send_follow_up(&history).await;
        let input = sent["input"].as_array().unwrap();
        let count = calls.len() - start;
        assert_eq!(input.len(), 1 + 3 * count, "{input:?}");
        assert!(is_message(&input[0], "user", "inspect"));
        let (steps, outputs) = input[1..].split_at(2 * count);
        for (offset, index) in (start..calls.len()).enumerate() {
            assert_eq!(steps[2 * offset], reasoning[index]);
            let call = &steps[2 * offset + 1];
            assert_eq!(call["type"], "function_call");
            assert_eq!(call["call_id"], calls[index]["call_id"]);
            let result = &outputs[offset];
            assert_eq!(result["type"], "function_call_output");
            assert_eq!(result["call_id"], calls[index]["call_id"]);
            assert!(is_text(&result["output"], "input_text", "result"));
        }
    }
}

#[tokio::test]
async fn surviving_call_does_not_inherit_removed_calls_reasoning() {
    let output = json!([
        encrypted_reasoning(),
        function("fc_a", "call_a", r#"{"id":1}"#),
        function("fc_b", "call_b", r#"{"id":2}"#),
    ]);
    let mut assistant = reply_to(response(output)).await.message;
    assert_eq!(assistant.tool_calls.len(), 2);
    assistant.tool_calls.retain(|call| call.id != "call_a");
    let result = Message {
        role: Role::Tool,
        tool_call_id: Some("call_b".into()),
        ..user_message("second-result")
    };

    let sent = send_follow_up(&[user_message("inspect"), assistant, result]).await;
    let input = sent["input"].as_array().unwrap();
    let [user, call, result] = input.as_slice() else {
        panic!("expected only the user message, surviving call and result: {input:?}");
    };
    assert!(is_message(user, "user", "inspect"));
    assert_eq!(call["type"], "function_call");
    assert_eq!(call["call_id"], "call_b");
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], "call_b");
    assert!(is_text(&result["output"], "input_text", "second-result"));
}

async fn assert_empty_completion(output: Value) {
    let reply = reply_to(response(output)).await;
    assert_eq!(reply.finish_reason, FinishReason::EndTurn);
    assert_usage(&reply);
    assert!(reply.message.content.is_empty());
    follow_up(reply.message).await;
}

#[tokio::test]
async fn completed_empty_output_or_text_ends_turn_and_preserves_usage() {
    assert_empty_completion(json!([encrypted_reasoning(), text_item("")])).await;
    assert_empty_completion(json!([])).await;
    let mut message = text_item("");
    message["content"] = json!([]);
    assert_empty_completion(json!([message])).await;
}

#[tokio::test]
async fn empty_message_content_does_not_absorb_a_calls_reasoning() {
    let reasoning = encrypted_reasoning();
    let mut no_parts = text_item("");
    no_parts["content"] = json!([]);
    let call = function("fc_a", "call_a", r#"{"id":1}"#);
    let result = Message {
        role: Role::Tool,
        tool_call_id: Some("call_a".into()),
        ..user_message("result")
    };
    for empty in [text_item(""), no_parts] {
        let reply = reply_to(response(json!([reasoning, empty, call]))).await;
        assert_eq!(reply.finish_reason, FinishReason::ToolUse);
        assert!(reply.message.content.is_empty());
        assert_eq!(reply.message.tool_calls.len(), 1);
        assert_eq!(reply.message.tool_calls[0].id, "call_a");
        let sent = send_follow_up(&[user_message("inspect"), reply.message, result.clone()]).await;
        let input = sent["input"].as_array().unwrap();
        let [_, replayed, call, result] = input.as_slice() else {
            panic!("expected reasoning immediately before the call: {input:?}");
        };
        assert_eq!(replayed, &reasoning);
        assert_eq!(call["type"], "function_call");
        assert_eq!(call["call_id"], "call_a");
        assert_eq!(result["type"], "function_call_output");
        assert_eq!(result["call_id"], "call_a");
    }
}

#[tokio::test]
async fn completed_reasoning_only_ends_turn_and_preserves_usage() {
    assert_empty_completion(json!([encrypted_reasoning()])).await;
}

async fn send_tool_image(source: Value) -> (Value, native_telemetry::Capture) {
    let call = function("fc_a", "call_a", r#"{"id":1}"#);
    let server = FakeHttpClient::new(CannedResponse::json(200, response(json!([call]))));
    let agent = model_at(&server.base_url()).agent();
    let assistant = chat(&*agent).await.unwrap().message;
    let result = Message {
        role: Role::Tool,
        tool_call_id: Some("call_a".into()),
        provider_content: vec![ProviderContentBlock {
            provider: "anthropic".into(),
            value: json!({"type":"image","source":source}),
        }],
        ..user_message("image-result")
    };
    let history = [user_message("inspect"), assistant, result];
    let (reply, recorded) =
        native_telemetry::capture(agent.chat(&history, &[lookup()], &mut fresh_budget())).await;
    reply.unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    (body(&requests[1]), recorded)
}

fn tool_image_content(sent: &Value) -> [&Value; 2] {
    let [_, _, result, rest @ ..] = sent["input"].as_array().unwrap().as_slice() else {
        panic!("missing tool result");
    };
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], "call_a");
    let carried = rest
        .first()
        .map_or(&Value::Null, |message| &message["content"]);
    [&result["output"], carried]
}

#[tokio::test]
async fn tool_result_image_url_passes_through_as_an_input_image() {
    const URL: &str = "https://example.test/image.png?size=small";
    let (sent, _) = send_tool_image(json!({"type":"url","url":URL})).await;
    let parts = tool_image_content(&sent);
    assert!(
        parts
            .into_iter()
            .filter_map(Value::as_array)
            .flatten()
            .any(|part| { part["type"] == "input_image" && part["image_url"] == URL })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tool_result_provider_file_gets_an_unavailable_notice_and_safe_warning() {
    const FILE: &str = "file_private_s076";
    const SOURCE: &str = "private_s076_source_data";
    let (sent, recorded) =
        send_tool_image(json!({"type":"file","file_id":FILE,"data":SOURCE})).await;
    let logs = recorded.logs();
    assert!(
        logs.lines().any(|line| {
            line.split_whitespace().next() == Some("WARN") && line.contains("image")
        })
    );
    let wire = sent.to_string();
    for secret in [FILE, SOURCE] {
        assert!(!wire.contains(secret), "source data leaked to request");
        assert!(!logs.contains(secret), "source data leaked to logs");
    }
    assert!(!wire.contains("input_image"));
    assert!(
        tool_image_content(&sent)
            .iter()
            .any(|content| content.to_string().contains("unavailable")),
        "missing tool image notice"
    );
}

#[tokio::test]
async fn ordered_history_and_optional_schema_survive_native_forcing() {
    let output = json!([function("fc_a", "call_a", r#"{"id":1}"#)]);
    let server = FakeHttpClient::new(CannedResponse::json(200, response(output)));
    let agent = model_at(&server.base_url()).agent();
    let messages = [
        Message {
            role: Role::System,
            ..user_message("system-rule")
        },
        user_message("first-question"),
        Message::request_hint("obsolete-hint"),
        Message {
            role: Role::Assistant,
            ..user_message("earlier-answer")
        },
        user_message("next-question"),
        Message::request_hint("active-hint"),
    ];
    let tools = [lookup()];
    let mut budget = fresh_budget();
    budget.used_tokens = budget.max_tokens - 31;
    agent.chat(&messages, &tools, &mut budget).await.unwrap();
    let reply = agent
        .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
        .await
        .unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    let requests = server.requests.lock().unwrap();
    let ordinary = body(&requests[0]);
    let forced = body(&requests[1]);
    assert!(
        ordinary
            .get("tool_choice")
            .is_none_or(|choice| choice == "auto")
    );
    assert_eq!(
        forced["tool_choice"],
        json!({"type":"function","name":"lookup"})
    );
    for sent in [ordinary, forced] {
        assert_eq!(sent["max_output_tokens"], 31);
        let definitions = sent["tools"].as_array().unwrap();
        assert_eq!(definitions.len(), 1);
        let tool = &definitions[0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], "lookup");
        assert_eq!(tool["description"], tools[0].description);
        assert_eq!(tool["strict"], false);
        assert_eq!(tool["parameters"], tools[0].input_schema);
        let input = sent["input"].to_string();
        let instructions = sent["instructions"].to_string();
        assert!(input.contains("system-rule") || instructions.contains("system-rule"));
        assert!(input.contains("active-hint") || instructions.contains("active-hint"));
        assert!(!sent.to_string().contains("obsolete-hint"));
        let mut remaining = sent["input"].as_array().unwrap().iter();
        for (role, text) in [
            ("user", "first-question"),
            ("assistant", "earlier-answer"),
            ("user", "next-question"),
        ] {
            assert!(remaining.any(|item| is_message(item, role, text)), "{sent}");
        }
    }
}

#[tokio::test]
async fn continuation_pairs_by_call_id_and_keeps_private_order_without_resurrecting_calls() {
    let reasoning = json!({
        "type":"reasoning", "id":"rs_a", "encrypted_content":"opaque-s076",
        "summary":[{"type":"summary_text","text":"Fixture summary"}]
    });
    let calls = [
        function("fc_a", "call_a", r#"{"id":1}"#),
        function("fc_b", "call_b", r#"{"id":2}"#),
    ];
    let output = json!([reasoning, text_item("checking"), calls[0], calls[1]]);
    let server = FakeHttpClient::new(CannedResponse::json(200, response(output)));
    let agent = model_at(&server.base_url()).agent();
    let reply = chat(&*agent).await.unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.message.content, "checking");
    assert_eq!(reply.message.tool_calls.len(), 2);
    for (call, (id, arg)) in reply
        .message
        .tool_calls
        .iter()
        .zip([("call_a", 1), ("call_b", 2)])
    {
        assert_eq!(call.id, id);
        assert_eq!(call.name, "lookup");
        assert_eq!(call.arguments, json!({"id":arg}));
    }

    let mut assistant = reply.message;
    let tool = |id: &str, text: &str, provider_content| Message {
        tool_call_id: Some(id.into()),
        provider_content,
        ..Message {
            role: Role::Tool,
            ..user_message(text)
        }
    };
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
    let image = ProviderContentBlock {
        provider: "anthropic".into(),
        value: json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}}),
    };
    let first = tool("call_a", "first-result", vec![image]);
    let second = tool("call_b", "second-result", vec![]);
    assistant.provider_content.push(ProviderContentBlock {
        provider: "anthropic".into(),
        value: json!({"type":"reasoning","encrypted_content":"foreign-private"}),
    });
    for (keep_private, call_count) in [(true, 2), (true, 1), (false, 2)] {
        let mut assistant = assistant.clone();
        assistant.tool_calls.truncate(call_count);
        if !keep_private {
            assistant.provider_content.clear();
        }
        let mut history = vec![user_message("inspect"), assistant, first.clone()];
        if call_count == 2 {
            history.push(second.clone());
        }
        agent
            .chat(&history, &[lookup()], &mut fresh_budget())
            .await
            .unwrap();
        let requests = server.requests.lock().unwrap();
        let sent = body(requests.last().unwrap());
        let input = sent["input"].as_array().unwrap();
        let [user, rest @ ..] = input.as_slice() else {
            panic!("missing conversation history");
        };
        assert!(is_message(user, "user", "inspect"), "{user}");
        let rest = if keep_private {
            assert_eq!(rest.first(), Some(&reasoning));
            &rest[1..]
        } else {
            rest
        };
        let [assistant, rest @ ..] = rest else {
            panic!("missing assistant history");
        };
        assert!(
            is_message(assistant, "assistant", "checking"),
            "{assistant}"
        );
        let (replayed_calls, results) = rest.split_at(call_count);
        for (call, expected) in replayed_calls.iter().zip(&calls) {
            for field in ["type", "call_id", "name"] {
                assert_eq!(call[field], expected[field], "{field}: {call}");
            }
            let parse_arguments = |item: &Value| -> Value {
                serde_json::from_str(item["arguments"].as_str().unwrap()).unwrap()
            };
            assert_eq!(parse_arguments(call), parse_arguments(expected));
            if keep_private {
                for field in ["id", "status"] {
                    assert!(
                        call.get(field)
                            .is_none_or(|value| value == &expected[field]),
                        "{call}"
                    );
                }
            }
        }
        let [first, remaining @ ..] = results else {
            panic!("missing first result");
        };
        assert_eq!(first["type"], "function_call_output");
        assert_eq!(first["call_id"], "call_a");

        let (images, text): (Vec<_>, Vec<_>) = first["output"]
            .as_array()
            .into_iter()
            .flatten()
            .partition(|part| part["type"] == "input_image");
        let (image, remaining) = if let [image] = images.as_slice() {
            assert!(
                is_text(&json!(text), "input_text", "first-result"),
                "{first}"
            );
            (*image, remaining)
        } else {
            assert!(
                is_text(&first["output"], "input_text", "first-result"),
                "{first}"
            );
            let [message, remaining @ ..] = remaining else {
                panic!("missing tool image");
            };
            assert_eq!(message["role"], "user");
            assert!(message.get("type").is_none_or(|kind| kind == "message"));
            let [image] = message["content"].as_array().unwrap().as_slice() else {
                panic!("expected one image: {message}");
            };
            (image, remaining)
        };
        assert_eq!(image["type"], "input_image");
        assert_eq!(image["image_url"], format!("data:image/png;base64,{PNG}"));

        assert_eq!(remaining.len(), call_count - 1);
        if let [second] = remaining {
            assert_eq!(second["type"], "function_call_output");
            assert_eq!(second["call_id"], "call_b");
            assert!(
                is_text(&second["output"], "input_text", "second-result"),
                "{second}"
            );
        }
    }
}
