use super::*;

const PRIVATE_STOP: &str = "s098-private-runtime-stop";
const PRIVATE_ARGUMENT: &str = "s098-private-runtime-argument";

#[tokio::test(flavor = "current_thread")]
async fn dropped_tool_call_warns_with_a_safe_reason_and_journals_the_original() {
    for (original, label) in [
        (FinishReason::Other(PRIVATE_STOP.into()), "other"),
        (FinishReason::MaxTokens, "max_tokens"),
        (FinishReason::Other("pause_turn".into()), "pause_turn"),
    ] {
        assert_dropped_call(original, label).await;
    }
}

async fn assert_dropped_call(original: FinishReason, label: &str) {
    let mut reply = tool_call_response("echo", serde_json::json!({"value": PRIVATE_ARGUMENT}));
    reply.finish_reason = original.clone();

    let journal = Arc::new(InMemoryJournalStorage::new());
    let mut tools = ToolRegistry::new();
    tools.register(Box::new(EchoTool)).unwrap();
    let mut agent = build_loop(
        FakeProvider::new(vec![reply]),
        tools,
        Box::new(PassthroughContext),
        journal.clone(),
        default_budget(),
    );
    let mut messages = vec![Message {
        role: Role::User,
        content: "Try the echo tool".into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }];

    let (outcome, events) = capture_events(agent.run_single_turn(&mut messages)).await;
    let TurnResult::Complete {
        message,
        finish_reason,
    } = outcome.unwrap()
    else {
        panic!("the turn should complete without dispatching the proposed call");
    };
    assert_eq!(finish_reason, original);
    assert!(message.tool_calls.is_empty());
    assert!(messages.last().unwrap().tool_calls.is_empty());

    let entries = journal.read_all(&default_config().agent_id).unwrap();
    let mut replies = entries.iter().filter_map(|entry| match &entry.entry {
        JournalEntryKind::LlmResponse {
            finish_reason,
            assistant_message,
            ..
        } => Some((finish_reason, assistant_message)),
        _ => None,
    });
    let (reason, assistant_message) = replies.next().expect("one journaled LLM response");
    let expected = match &original {
        FinishReason::Other(raw) => format!("Other({raw:?})"),
        typed => format!("{typed:?}"),
    };
    assert_eq!(reason, &expected);
    assert!(assistant_message.as_ref().unwrap().tool_calls.is_empty());
    assert!(replies.next().is_none());
    assert!(!entries.iter().any(|entry| matches!(
        &entry.entry,
        JournalEntryKind::ToolCall { .. } | JournalEntryKind::ToolResult { .. }
    )));

    let warnings: Vec<_> = events
        .iter()
        .filter(|event| {
            event.level == "WARN"
                && event.fields.get("message").is_some_and(|message| {
                    message.contains("drop") && message.contains("tool call")
                })
        })
        .collect();
    let [warning] = warnings.as_slice() else {
        panic!("expected one tool-drop warning, got {warnings:?}");
    };
    assert!(warning.fields["tool_names"].contains("echo"));
    assert_eq!(
        warning
            .fields
            .get("finish_reason")
            .map(|reason| reason.trim_matches('"')),
        Some(label)
    );
    assert!(
        events
            .iter()
            .flat_map(|event| event.fields.values())
            .all(|value| !value.contains(PRIVATE_STOP) && !value.contains(PRIVATE_ARGUMENT)),
        "private stop reason or tool argument in runtime logs"
    );
}
