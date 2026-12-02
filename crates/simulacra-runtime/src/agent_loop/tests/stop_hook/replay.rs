use super::*;

const FIRST_REPLY: &str = "First answer";
const FINAL_REPLY: &str = "Final answer";
const TASK: &str = "Check the answer";

async fn record_denied_then_allowed_stop() -> (AgentLoopOutput, Vec<JournalEntry>) {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop(), continue_stop()]);
    let mut live = stop_loop(
        default_config(),
        vec![text_response(FIRST_REPLY), text_response(FINAL_REPLY)],
        &[hook],
    );
    let output = live.agent.run(TASK).await.unwrap();
    let entries = live.journal.read_all(&live.agent_id).unwrap();
    (output, entries)
}

fn replay_without_hooks(entries: Vec<JournalEntry>) -> StopFixture {
    let config = default_config();
    let agent_id = config.agent_id.clone();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(InMemoryJournalStorage::new());
    let agent = AgentLoop::with_clock_and_replay(
        config,
        Box::new(RecordingProvider {
            provider: FakeProvider::new(vec![]),
            requests: requests.clone(),
        }),
        ToolRegistry::new(),
        Box::new(PassthroughContext),
        journal.clone(),
        default_budget(),
        Box::new(FixedClock(1000)),
        Some(entries),
    );
    StopFixture {
        agent,
        requests,
        journal,
        agent_id,
    }
}

fn assert_same_run(replayed: &AgentLoopOutput, live: &AgentLoopOutput) {
    assert_eq!(replayed.exit_reason, live.exit_reason);
    assert_eq!(replayed.used_turns, live.used_turns);
    assert_eq!(json!(replayed.messages), json!(live.messages));
    assert_eq!(json!(replayed.token_usage), json!(live.token_usage));
}

fn insert_child_completion_before_stop_verdict(entries: &mut Vec<JournalEntry>) {
    let verdict = entries
        .iter()
        .position(|entry| {
            matches!(
                &entry.entry,
                JournalEntryKind::HookDenial { operation, .. }
                    | JournalEntryKind::HookKill { operation, .. } if operation == "stop"
            )
        })
        .unwrap();
    entries.insert(
        verdict,
        JournalEntry {
            entry: JournalEntryKind::SubAgentCompleted {
                child_id: AgentId("settled-child".into()),
                success: true,
            },
            ..entries[verdict].clone()
        },
    );
}

async fn assert_replay_reproduces_denied_stop(child_settled: bool) {
    let (live, mut entries) = record_denied_then_allowed_stop().await;
    if child_settled {
        insert_child_completion_before_stop_verdict(&mut entries);
    }
    let mut replay = replay_without_hooks(entries);

    let replayed = replay.agent.run(TASK).await.unwrap();

    assert_same_run(&replayed, &live);
    assert!(replay.requests.lock().unwrap().is_empty());
    assert!(replay.agent.replay.as_ref().unwrap().at_frontier());
    let entries = replay.journal.read_all(&replay.agent_id).unwrap();
    assert!(entries.iter().any(|entry| matches!(
        &entry.entry,
        JournalEntryKind::HookDenial { hook_name, operation, reason }
            if hook_name == STOP_HOOK && operation == "stop" && reason == DENIAL_REASON
    )));
}

#[tokio::test]
async fn replay_reproduces_a_denied_stop_without_hooks_or_provider_calls() {
    assert_replay_reproduces_denied_stop(false).await;
}

#[tokio::test]
async fn replay_reproduces_a_denied_stop_after_a_child_completion() {
    assert_replay_reproduces_denied_stop(true).await;
}

#[tokio::test]
async fn replay_uses_recorded_stops_without_asking_the_configured_hook() {
    let (live, mut entries) = record_denied_then_allowed_stop().await;
    // A later turn puts the final reply before the frontier as well.
    entries.push(JournalEntry {
        entry: JournalEntryKind::TurnStart,
        ..entries.last().unwrap().clone()
    });
    let hook = ScriptedStopHook::new("allow-final-reply", [continue_stop(), continue_stop()]);
    let mut replay = stop_loop(default_config(), vec![], std::slice::from_ref(&hook));
    replay.agent.replay = Some(JournalReplayIterator::new(entries));

    let result = replay.agent.run(TASK).await;

    assert!(
        hook.contexts().is_empty(),
        "recorded stops should bypass the configured hook, got {:?}",
        hook.contexts()
    );
    assert_same_run(&result.unwrap(), &live);
}

async fn assert_replay_ends_on_recorded_stop_kill(child_settled: bool) {
    let hook = ScriptedStopHook::new(STOP_HOOK, [Ok(Verdict::Kill(KILL_REASON.into()))]);
    let mut live = stop_loop(default_config(), vec![text_response(FIRST_REPLY)], &[hook]);
    live.agent.run(TASK).await.unwrap();
    let mut entries = live.journal.read_all(&live.agent_id).unwrap();
    if child_settled {
        insert_child_completion_before_stop_verdict(&mut entries);
    }
    let mut replay = replay_without_hooks(entries);

    let replayed = replay.agent.run(TASK).await.unwrap();

    assert_eq!(
        replayed.exit_reason,
        ExitReason::PolicyKill {
            hook: STOP_HOOK.into(),
            reason: KILL_REASON.into(),
        }
    );
    assert!(replay.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replay_ends_on_a_recorded_stop_kill_without_hooks_or_provider_calls() {
    assert_replay_ends_on_recorded_stop_kill(false).await;
}

#[tokio::test]
async fn replay_ends_on_a_recorded_stop_kill_after_a_child_completion() {
    assert_replay_ends_on_recorded_stop_kill(true).await;
}

#[tokio::test]
async fn replay_at_the_reply_frontier_asks_the_hook_and_continues_live_after_denial() {
    let (_, mut entries) = record_denied_then_allowed_stop().await;
    let reply = entries
        .iter()
        .position(|entry| matches!(entry.entry, JournalEntryKind::LlmResponse { .. }))
        .unwrap();
    entries.truncate(reply + 1);
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop(), continue_stop()]);
    let mut replay = stop_loop(
        default_config(),
        vec![text_response(FINAL_REPLY)],
        std::slice::from_ref(&hook),
    );
    replay.agent.replay = Some(JournalReplayIterator::new(entries));

    let replayed = replay.agent.run(TASK).await.unwrap();

    assert_eq!(replayed.exit_reason, ExitReason::Complete);
    assert_eq!(
        hook.contexts().first().unwrap(),
        &stop_context(&replay.agent_id.0, FIRST_REPLY, "end_turn", 0)
    );
    let requests = replay.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        json!(requests[0].last().unwrap()),
        json!(user_message(DENIAL_REASON))
    );
}

#[tokio::test]
async fn replay_at_the_denial_frontier_counts_the_recorded_denial_in_the_live_stop() {
    let (_, mut entries) = record_denied_then_allowed_stop().await;
    let denial = entries
        .iter()
        .position(|entry| {
            matches!(&entry.entry,
                JournalEntryKind::HookDenial { operation, .. } if operation == "stop"
            )
        })
        .unwrap();
    entries.truncate(denial + 1);
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut replay = stop_loop(
        default_config(),
        vec![text_response(FINAL_REPLY)],
        std::slice::from_ref(&hook),
    );
    replay.agent.replay = Some(JournalReplayIterator::new(entries));

    let result = replay.agent.run(TASK).await;

    assert_eq!(
        hook.contexts(),
        [stop_context(&replay.agent_id.0, FINAL_REPLY, "end_turn", 1)]
    );
    assert_eq!(result.unwrap().exit_reason, ExitReason::Complete);
}
