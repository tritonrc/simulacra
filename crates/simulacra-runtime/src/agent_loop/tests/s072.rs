use super::*;
use otel_span_tests::capture_events;
use serde_json::{Value, json};
use simulacra_hooks::{HookError, HookModule, Operation, Phase, Verdict, js::JsHookModule};

#[derive(Default)]
struct ToolHooks(Mutex<Vec<(Phase, Value)>>);

impl HookModule for ToolHooks {
    fn name(&self) -> &str {
        "observe-tools"
    }

    fn invoke(&self, phase: Phase, _: Operation, raw: &str) -> Result<Verdict, HookError> {
        let ctx: Value = serde_json::from_str(raw).unwrap();
        self.0
            .lock()
            .unwrap()
            .push((phase, ctx["arguments"].clone()));
        Ok(Verdict::continue_unchanged())
    }
}

pub(super) struct Fixture {
    pub(super) agent: AgentLoop,
    pub(super) requests: Arc<Mutex<Vec<Vec<Message>>>>,
    writes: Arc<Mutex<Vec<Value>>>,
    hooks: Arc<ToolHooks>,
}

impl Fixture {
    fn entries(&self) -> Vec<JournalEntry> {
        self.agent
            .journal
            .read_all(&self.agent.config.agent_id)
            .unwrap()
    }
}

pub(super) fn fixture(
    replies: Vec<ProviderResponse>,
    policies: &[(&str, &str)],
    streaming: bool,
) -> Fixture {
    let mut pipeline = HookPipeline::new();
    for &(name, body) in policies {
        let js = format!(
            r#"function invoke(phase, op, raw) {{
            const ctx = JSON.parse(raw);
            {body}
            return {{continue: JSON.stringify(ctx)}};
        }}"#
        );
        pipeline.add(
            Operation::Llm,
            Arc::new(JsHookModule::from_source(name, js, 5000)),
        );
    }
    let hooks = Arc::new(ToolHooks::default());
    pipeline.add(Operation::ToolCall, hooks.clone());
    let pipeline = Arc::new(pipeline);
    let writes = Arc::default();
    let mut tools = ToolRegistry::new();
    if !policies.is_empty() {
        tools.set_pipeline(pipeline.clone());
    }
    for name in ["write", "mcp_call"] {
        let tool = CapturingMetaTool {
            name,
            calls: Arc::clone(&writes),
        };
        tools.register(Box::new(tool)).unwrap();
    }
    tools
        .register(Box::new(ParallelEchoTool { name: "echo" }))
        .unwrap();
    let requests = Arc::default();
    let scripted = CapturingSequencedProvider {
        responses: Mutex::new(replies),
        calls: Arc::clone(&requests),
    };
    let provider: Box<dyn Provider> = if streaming {
        Box::new(s071::Stream {
            scripted,
            cancel: None,
        })
    } else {
        Box::new(scripted)
    };
    let agent = AgentLoop::new(
        default_config(),
        provider,
        tools,
        Box::new(PassthroughContext),
        Arc::new(InMemoryJournalStorage::new()),
        default_budget(),
        None,
        (!policies.is_empty()).then_some(pipeline),
    );
    Fixture {
        agent,
        requests,
        writes,
        hooks,
    }
}

fn call(id: &str, name: &str) -> ToolCallMessage {
    ToolCallMessage {
        id: id.into(),
        name: name.into(),
        arguments: json!({"target": id}),
    }
}

#[tokio::test]
async fn final_hint_ends_one_request_only() {
    let hint = format!(" secret{}\n", "é".repeat(508));
    assert_eq!(hint.len(), 1024);
    let draft = r#"if (phase === 'before') {
        if (Object.keys(ctx).sort().join() !== 'message_count,model') throw Error();
        ctx.request_hint = 'draft'; ctx.model = 'other'; ctx.messages = [];
    }"#;
    let revise = r#"if (phase === 'before' && ctx.request_hint === 'draft') {
        if (ctx.message_count === 3) ctx.request_hint = ' secret' + 'é'.repeat(508) + '\n';
        else if (ctx.message_count === 4) delete ctx.request_hint;
        else ctx.request_hint = '  \t';
    } else if (phase === 'after') {
        if (ctx.request_complete !== true || ctx.request_model !== 'test-model') throw Error();
        if (raw.includes('private') || raw.includes('secreté')) throw Error();
    }"#;
    let policies = [("draft", draft), ("revise", revise)];
    for streaming in [false, true] {
        let mut f = fixture(vec![text_response("done"); 3], &policies, streaming);
        let mut history = conversation("private task");
        let template = history[0].clone();
        let system = |text: &str| Message {
            content: text.into(),
            ..template.clone()
        };
        history.insert(1, system("second"));
        for turn in 0..3 {
            let mut expected = history.clone();
            if turn == 0 {
                expected.push(Message::request_hint(&hint));
            }
            let (result, logs) = capture_events(f.agent.run_single_turn(&mut history)).await;
            result.unwrap();
            let requests = f.requests.lock().unwrap();
            assert_eq!(
                requests[turn].len(),
                expected.len(),
                "turn {turn}, streaming {streaming}"
            );
            assert_eq!(requests[turn], expected);
            assert!(!format!("{logs:?}{history:?}{:?}", f.entries()).contains("secreté"));
        }
    }
}

#[tokio::test]
async fn hint_does_not_mask_compaction_or_count_as_history() {
    let mut f = fixture(
        vec![tool_call_response_under_max_tokens("write", json!({}))],
        &[(
            "review",
            r#"if (phase === 'before') {
            if (ctx.message_count !== 2) throw Error();
            ctx.request_hint = 'go';
        } else if (ctx.request_complete !== false || ctx.tool_calls.length) throw Error();"#,
        )],
        false,
    );
    f.agent.context_strategy = Box::new(TruncatingContext { keep_recent: 1 });
    let mut history = conversation("old");
    history.push(Message {
        content: "new".into(),
        ..history[1].clone()
    });
    f.agent.run_single_turn(&mut history).await.unwrap();
    assert!(
        matches!(&f.entries()[1].entry, JournalEntryKind::LlmRequest { message_count: 2, model } if model == "test-model")
    );
    let requests = f.requests.lock().unwrap();
    assert_eq!(
        requests[0]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        [history[0].content.as_str(), "new", "go"]
    );
}

#[tokio::test]
async fn reverse_order_denials_survive_rewrites_and_leave_an_independent_write() {
    let batch = multi_tool_call_response(vec![
        call("a", "write"),
        call("A", "write"),
        call("b", "write"),
        call("c", "write"),
    ]);
    let inner = r#"if (phase === 'after' && ctx.tool_calls.length) {
        if (ctx.tool_calls.map(c => c.id).join() !== 'a,A,b,c') throw Error();
        ctx.reviewed = true;
        for (let i = 0; i < 130; i++) ctx.extra = [ctx.extra];
        ctx.deny_tool_calls = [{id:'a',reason:' first ',hook_name:'spoof'}, {id:'c',reason:'retained'}];
        ctx.tool_calls[1].arguments.target = 'redirect';
    }"#;
    let outer = r#"if (phase === 'after' && ctx.reviewed) {
        ctx.deny_tool_calls = [{id:'a',reason:'replacement'}, {id:'b',reason:'second'}];
        ctx.tool_calls = []; ctx.content = 'edited'; ctx.usage.input_tokens = 0;
    }"#;
    let policies = [("outer", outer), ("inner", inner)];
    let mut f = fixture(vec![batch.clone(), text_response("done")], &policies, false);
    let output = f.agent.run("write").await.unwrap();
    let allowed = json!({"target":"A"});
    assert_eq!(
        f.writes.lock().unwrap().as_slice(),
        std::slice::from_ref(&allowed)
    );
    assert_eq!(
        *f.hooks.0.lock().unwrap(),
        [(Phase::Before, allowed.clone()), (Phase::After, allowed)]
    );
    let requests = f.requests.lock().unwrap();
    assert_eq!(requests[1][2], batch.message);
    let replies: Vec<_> = requests[1][3..]
        .iter()
        .map(|m| {
            assert_eq!(m.role, Role::Tool);
            (m.tool_call_id.as_deref().unwrap(), m.content.as_str())
        })
        .collect();
    assert_eq!(
        replies,
        [
            ("a", "ERROR: execution failed:  first "),
            ("A", r#"{"ok":true}"#),
            ("b", "ERROR: execution failed: second"),
            ("c", "ERROR: execution failed: retained"),
        ]
    );
    let entries = f.entries();
    let denials: Vec<_> = entries
        .iter()
        .filter_map(|e| match &e.entry {
            JournalEntryKind::HookDenial {
                hook_name,
                operation,
                reason,
            } => Some((hook_name.as_str(), operation.as_str(), reason.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        denials,
        [
            ("inner", "tool_call", " first "),
            ("outer", "tool_call", "second"),
            ("inner", "tool_call", "retained"),
        ]
    );
    assert_eq!((output.used_turns, output.token_usage.total()), (2, 45));
}

#[tokio::test]
async fn invalid_hint_stops_before_provider_without_disclosing_input() {
    for value in [
        json!({"bad":"PRIVATE"}),
        json!(format!("PRIVATE{}", "é".repeat(509))),
    ] {
        let body = format!(
            r#"if (phase === 'before') {{
            for (let i = 0; i < 130; i++) ctx.extra = [ctx.extra];
            ctx.request_hint = {value};
        }}"#
        );
        let mut f = fixture(
            vec![text_response("unexpected")],
            &[("invalid", &body)],
            false,
        );
        let (result, logs) = capture_events(f.agent.run("check")).await;
        assert!(f.requests.lock().unwrap().is_empty());
        assert!(matches!(result, Err(RuntimeError::HookError(_))));
        assert!(!format!("{result:?}{logs:?}").contains("PRIVATE"));
    }
}

#[tokio::test]
async fn validate_every_denial_before_parallel_dispatch_but_keep_the_reply() {
    let too_long = format!("PRIVATE{}", "é".repeat(509));
    for (other, value) in [
        ("2", json!("PRIVATE")),
        ("2", json!([{"id":1,"reason":"PRIVATE"}])),
        ("2", json!([{"id":"1","reason":"  \t"}])),
        ("2", json!([{"id":"1","reason":too_long}])),
        (
            "2",
            json!([{"id":"1","reason":"ok"},{"id":"PRIVATE","reason":"unknown"}]),
        ),
        (
            "2",
            json!([{"id":"1","reason":"ok"},{"id":"1","reason":["PRIVATE"]}]),
        ),
        ("1", json!([{"id":"1","reason":"PRIVATE"}])), // ambiguous ID
    ] {
        let batch = multi_tool_call_response(vec![call("1", "echo"), call(other, "echo")]);
        let body = format!("if (phase === 'after') ctx.deny_tool_calls = {value};");
        let mut f = fixture(vec![batch.clone()], &[("invalid", &body)], false);
        let (result, logs) =
            capture_events(f.agent.run_single_turn(&mut conversation("check"))).await;
        assert!(
            f.hooks.0.lock().unwrap().is_empty(),
            "tool hooks ran before validation"
        );
        assert!(matches!(result, Err(RuntimeError::HookError(_))));
        assert!(!format!("{result:?}{logs:?}").contains("PRIVATE"));
        assert_eq!(
            (f.agent.budget.used_turns, f.agent.budget.used_tokens),
            (1, 30)
        );
        let entries = f.entries();
        assert_eq!(entries.len(), 3);
        assert!(matches!(&entries[2].entry,
            JournalEntryKind::LlmResponse { assistant_message: Some(m), token_usage, .. }
            if m == &batch.message && token_usage.total() == 30));
    }
}

#[tokio::test]
async fn all_denied_skips_approval_redacts_activity_and_allows_a_retry() {
    let first = hitl_response(
        "blocked",
        "mcp_call",
        json!({"arguments":{"body":"PRIVATE"}}),
    );
    let retry = hitl_response("retry", "write", json!({"target":"fixed"}));
    let mut f = fixture(
        vec![first, retry, text_response("done")],
        &[(
            "check",
            r#"if (phase === 'after' && ctx.tool_calls[0]?.id === 'blocked')
            ctx.deny_tool_calls = [{id:'blocked',reason:'PRIVATE!' + 'é'.repeat(508)}];"#,
        )],
        false,
    );
    // Only the retry has approval. Close the channel to fail fast on any extra prompt.
    let (senders, hitl) = AgentHitlRuntime::channel_pair(true);
    f.agent.set_hitl_runtime(hitl);
    senders
        .approval_tx
        .try_send(ToolApprovalResponse {
            tool_call_id: "retry".into(),
            approved: true,
            reason: None,
        })
        .unwrap();
    drop(senders);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    f.agent.sink = Arc::new(crate::ChannelActivitySink::new(tx));
    let result = f.agent.run("write").await;
    let mut approvals = Vec::new();
    while let Ok(event) = events.try_recv() {
        assert!(!format!("{event:?}").contains("PRIVATE"));
        if let ActivityEvent::ToolApprovalRequired { tool_call_id, .. } = event {
            approvals.push(tool_call_id);
        }
    }
    assert_eq!(approvals, ["retry"]);
    assert_eq!(result.unwrap().exit_reason, ExitReason::Complete);
    assert_eq!(*f.writes.lock().unwrap(), [json!({"target":"fixed"})]);
    let error = format!("execution failed: PRIVATE!{}", "é".repeat(508));
    assert_eq!(
        f.requests.lock().unwrap()[1][3].content,
        format!("ERROR: {error}")
    );
    let entries = f.entries();
    assert!(matches!(&entries[3].entry,
        JournalEntryKind::ToolCall { tool_call_id: Some(id), tool_name, .. }
        if id == "blocked" && tool_name == "mcp_call"));
    assert!(
        matches!(&entries[4].entry, JournalEntryKind::HookDenial { hook_name, operation, reason }
        if hook_name == "check" && operation == "tool_call" && error == format!("execution failed: {reason}"))
    );
    assert!(
        matches!(&entries[5].entry, JournalEntryKind::ToolResult { tool_call_id: Some(id), is_error: true, content, .. }
        if id == "blocked" && content == &error)
    );

    // A crash after the denial but before its ToolResult cannot reopen the call.
    let mut replay = fixture(vec![text_response("done")], &[], false);
    replay.agent.set_replay_journal(entries[..5].to_vec());
    let output = replay.agent.run("write").await.unwrap();
    assert!(replay.writes.lock().unwrap().is_empty());
    assert_eq!(output.messages[3].content, format!("ERROR: {error}"));
    assert_eq!(json!(replay.entries()[4].entry), json!(entries[4].entry));
}

#[tokio::test]
async fn replay_uses_recorded_results_until_the_first_unrecorded_sibling() {
    let batch = multi_tool_call_response(vec![call("a", "write"), call("b", "write")]);
    let old = [(
        "old",
        r#"if (phase === 'after' && ctx.tool_calls.length)
        ctx.deny_tool_calls = [{id:'a',reason:'old'}];"#,
    )];
    let new = [(
        "new",
        r#"if (phase === 'before' && ctx.message_count === 2) ctx.request_hint = 'private';
        if (phase === 'after' && ctx.tool_calls.length) {
            if (ctx.request_complete !== false) throw Error();
            ctx.deny_tool_calls = [{id:'b',reason:'new'}];
        }"#,
    )];
    let mut live = fixture(vec![batch, text_response("done")], &old, false);
    let original = live.agent.run("write").await.unwrap();
    let mut record = live.entries();
    for policies in [&[][..], &new[..]] {
        let mut f = fixture(vec![], policies, false);
        f.agent.set_replay_journal(record.clone());
        let replay = f.agent.run("write").await.unwrap();
        assert_eq!(replay.messages, original.messages);
        assert_eq!(replay.messages[3].content, "ERROR: execution failed: old");
        assert_eq!(json!(f.entries()[4].entry), json!(record[4].entry));
        assert!(f.writes.lock().unwrap().is_empty());
        assert!(f.requests.lock().unwrap().is_empty());
        assert!(!f.agent.has_replay_entry());
    }

    let first_result = record
        .iter()
        .position(|e| matches!(e.entry, JournalEntryKind::ToolResult { .. }))
        .unwrap();
    record.truncate(first_result + 1);
    let mut f = fixture(vec![text_response("done")], &new, false);
    f.agent.set_replay_journal(record);
    f.agent.run("write").await.unwrap();
    assert!(f.writes.lock().unwrap().is_empty());
    let requests = f.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0][..4], original.messages[..4]);
    assert_eq!(requests[0][4].content, "ERROR: execution failed: new");
}

#[tokio::test]
async fn replay_parallel_results_win_over_new_denial_without_dispatch() {
    let batch = multi_tool_call_response(vec![call("a", "echo"), call("b", "echo")]);
    let mut live = fixture(vec![batch, text_response("done")], &[], false);
    let original = live.agent.run("echo").await.unwrap();
    let record = live.entries();
    let order: Vec<_> = record
        .iter()
        .filter_map(|entry| match &entry.entry {
            JournalEntryKind::ToolCall {
                tool_call_id: Some(id),
                ..
            } => Some(("call", id.as_str())),
            JournalEntryKind::ToolResult {
                tool_call_id: Some(id),
                is_error: false,
                ..
            } => Some(("result", id.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            ("call", "a"),
            ("call", "b"),
            ("result", "a"),
            ("result", "b")
        ]
    );

    let policy = r#"if (phase === 'after' && ctx.tool_calls.length)
        ctx.deny_tool_calls = [{id:'a',reason:'new'}];"#;
    let mut replay = fixture(vec![], &[("new", policy)], false);
    replay.agent.set_replay_journal(record);
    let output = replay.agent.run("echo").await.unwrap();
    assert_eq!(output.messages, original.messages);
    assert!(replay.hooks.0.lock().unwrap().is_empty());
    assert!(replay.requests.lock().unwrap().is_empty());
    assert!(!replay.agent.has_replay_entry());
}

#[tokio::test]
async fn replay_skips_nested_mcp_search_audit_before_a_denied_sibling() {
    let mut search = call("search", "mcp_search");
    search.arguments = json!({"query":"issues"});
    let batch = multi_tool_call_response(vec![search, call("save", "write")]);
    let policy = r#"if (phase === 'after' && ctx.tool_calls.length)
        ctx.deny_tool_calls = [{id:'save', reason:'review'}];"#;
    let mut live = fixture(
        vec![batch, text_response("done")],
        &[("guard", policy)],
        false,
    );
    let catalog = simulacra_mcp::McpCatalog::with_journal(
        vec![],
        live.agent.journal.clone(),
        live.agent.config.agent_id.clone(),
    )
    .unwrap();
    Arc::get_mut(&mut live.agent.tools)
        .unwrap()
        .register(Box::new(simulacra_mcp::McpSearchTool::new(catalog)))
        .unwrap();
    let original = live.agent.run("search").await.unwrap();
    let record = live.entries();
    assert!(
        matches!(&record[4].entry, JournalEntryKind::ToolCall { tool_call_id: None, tool_name, .. }
        if tool_name == "mcp_search")
    );
    assert_eq!(original.messages[3].content, "[]");
    assert_eq!(
        original.messages[4].content,
        "ERROR: execution failed: review"
    );

    let mut replay = fixture(vec![], &[], false);
    replay.agent.set_replay_journal(record);
    let output = replay.agent.run("search").await.unwrap();
    assert_eq!(output.messages, original.messages);
    assert!(replay.writes.lock().unwrap().is_empty());
    assert!(!replay.agent.has_replay_entry());
}
