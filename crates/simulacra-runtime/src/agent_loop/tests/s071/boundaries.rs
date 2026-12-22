use super::*;
use simulacra_hooks::{HookError, Phase, Verdict};

#[tokio::test]
async fn replay_is_uncertified_then_live_request_is_complete() {
    check_replay(true).await;
}

#[tokio::test]
async fn changed_live_observation_after_replay_is_incomplete() {
    check_replay(false).await;
}

async fn check_replay(complete: bool) {
    let mut flags = Vec::new();
    // End at the recorded reply itself, then at the recorded tool result.
    for end in [3, 5] {
        let recorded = tool_call_response("echo", json!({"msg":"cached replay"}));
        let mut prefix = s059_two_turn_replay_entries(recorded, text_response("unused"));
        prefix.truncate(end);
        let run = Scenario {
            replay: Some(prefix),
            strategy: Box::new(live::Edit(
                4,
                if complete {
                    |_| {}
                } else {
                    |m| m[3].content = r#"{"msg":"edited replay"}"#.into()
                },
            )),
            responses: vec![text_response("live")],
            ..Scenario::default()
        }
        .run()
        .await;
        assert_eq!(run.output.exit_reason, ExitReason::Complete);
        assert_eq!(run.requests.len(), 1);
        let mut expected = run.output.messages[..4].to_vec();
        assert_eq!(expected[3].content, r#"{"msg":"cached replay"}"#);
        if !complete {
            expected[3].content = r#"{"msg":"edited replay"}"#.into();
        }
        assert_eq!(json!(run.requests[0]), json!(expected));
        assert_eq!(run.after.len(), 2);
        assert_eq!(run.after[0]["tool_calls"][0]["name"], "echo");
        assert_eq!(run.after[1]["content"], "live");
        flags.push(run.flags());
    }
    assert_eq!(json!(flags), json!([[false, complete], [false, complete]]));
}

#[tokio::test]
async fn discarded_stream_reply_still_certifies_its_request() {
    check_discarded(TASK).await;
}

#[tokio::test]
async fn discarded_stream_reply_reports_a_changed_request() {
    check_discarded("inspect renamed.txt").await;
}

async fn check_discarded(sent: &str) {
    assert_eq!(sent.len(), TASK.len());
    let mut scenario = Scenario {
        streaming: true,
        cancellation: Some(crate::CancellationToken::new(
            std::time::Duration::from_secs(1),
        )),
        responses: vec![text_response("discarded")],
        ..Scenario::default()
    };
    if sent != TASK {
        scenario.strategy = Box::new(live::Edit(2, |m| {
            m[1].content = "inspect renamed.txt".into()
        }));
    }
    let run = scenario.run().await;
    assert_eq!(run.output.exit_reason, ExitReason::Cancelled);
    assert_eq!(run.output.messages.len(), 2);
    assert_eq!(run.requests.len(), 1);
    assert_eq!(run.output.messages[1].content, TASK);
    let mut expected = run.output.messages.clone();
    expected[1].content = sent.into();
    assert_eq!(json!(run.requests[0]), json!(expected));
    assert_eq!(run.after.len(), 1);
    assert_eq!(run.after[0]["content"], "discarded");
    assert_eq!(json!(run.flags()), json!([sent == TASK]));
}

struct Guard;

impl HookModule for Guard {
    fn name(&self) -> &str {
        "require-history"
    }

    fn invoke(&self, phase: Phase, op: Operation, raw: &str) -> Result<Verdict, HookError> {
        assert_eq!(op, Operation::Llm);
        if phase == Phase::After {
            let ctx: Value = serde_json::from_str(raw).unwrap();
            if ctx["request_complete"] == false && ctx["tool_calls"][0]["name"] == "publish" {
                return Ok(Verdict::Kill("missing context".into()));
            }
        }
        Ok(Verdict::continue_unchanged())
    }
}

#[tokio::test]
async fn incomplete_request_kill_is_attributed_and_prevents_execution() {
    let calls = Arc::default();
    let mut scenario = Scenario::default();
    scenario
        .tools
        .register(Box::new(CapturingMetaTool {
            name: "publish",
            calls: Arc::clone(&calls),
        }))
        .unwrap();
    scenario.responses = vec![
        lookup(),
        hitl_response("act-2", "publish", json!({"id":7})),
        text_response("unexpected"),
    ];
    scenario.policy = Some(Arc::new(Guard));
    scenario.strategy = Box::new(live::Edit(4, |m| {
        m[3].content = r#"{"query":"bravo"}"#.into()
    }));
    let run = scenario.run().await;
    assert_eq!(run.requests[1][3].content, r#"{"query":"bravo"}"#);
    assert!(
        calls.lock().unwrap().is_empty(),
        "publish executed despite lost context"
    );
    assert_eq!(run.after.len(), 2);
    assert_eq!(
        run.after[1]["tool_calls"],
        json!([{"id":"act-2","name":"publish","arguments":{"id":7}}])
    );
    assert_eq!(
        run.output.exit_reason,
        ExitReason::PolicyKill {
            hook: Guard.name().into(),
            reason: "missing context".into(),
        }
    );
    let kills: Vec<_> = run
        .entries
        .iter()
        .filter_map(|e| match &e.entry {
            JournalEntryKind::HookKill {
                hook_name,
                operation,
                reason,
            } => Some((hook_name.as_str(), operation.as_str(), reason.as_str())),
            JournalEntryKind::ToolCall { tool_name, .. } if tool_name == "publish" => {
                panic!("publish dispatched")
            }
            _ => None,
        })
        .collect();
    assert_eq!(kills, [(Guard.name(), "llm", "missing context")]);
    assert_eq!(json!(run.flags()), json!([true, false]));
}
