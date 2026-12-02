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

fn replay_stops(
    entries: Vec<JournalEntry>,
    verdicts: impl IntoIterator<Item = Result<Verdict, HookError>>,
) -> (StopFixture, Arc<ScriptedStopHook>) {
    let hook = ScriptedStopHook::new(STOP_HOOK, verdicts);
    let mut replay = stop_loop(default_config(), vec![], std::slice::from_ref(&hook));
    replay.agent.replay = Some(JournalReplayIterator::new(entries));
    (replay, hook)
}

fn stop_denial_was_recorded(entries: &[JournalEntry]) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.entry,
            JournalEntryKind::HookDenial { hook_name, operation, reason }
                if hook_name == STOP_HOOK && operation == "stop" && reason == DENIAL_REASON
        )
    })
}

fn assert_stop_replay_diverged<T>(result: Result<T, RuntimeError>) {
    let Err(error) = result else {
        panic!("expected stop replay divergence, but replay succeeded");
    };
    assert!(
        matches!(&error, RuntimeError::Journal(_))
            && error.to_string().contains("replay divergence"),
        "expected stop replay divergence, got {error}"
    );
}

#[tokio::test]
async fn replay_reproduces_a_denied_stop_without_calling_the_provider() {
    let (output, entries) = record_denied_then_allowed_stop().await;
    let recorded_denial = stop_denial_was_recorded(&entries);
    let (mut replay, hook) = replay_stops(entries, [deny_stop(), continue_stop()]);

    let replayed = replay.agent.run(TASK).await.unwrap();

    assert!(recorded_denial, "live run did not record the stop denial");
    assert_eq!(replayed.exit_reason, ExitReason::Complete);
    assert_eq!(replayed.exit_reason, output.exit_reason);
    assert_eq!(json!(replayed.messages), json!(output.messages));
    assert_eq!(json!(replayed.token_usage), json!(output.token_usage));
    assert_eq!(replayed.used_turns, output.used_turns);
    assert_eq!(replayed.used_cost, output.used_cost);
    assert!(replay.requests.lock().unwrap().is_empty());
    assert!(replay.agent.replay.as_ref().unwrap().at_frontier());
    assert_eq!(
        hook.contexts(),
        [
            stop_context(&replay.agent_id.0, FIRST_REPLY, "end_turn", 0),
            stop_context(&replay.agent_id.0, FINAL_REPLY, "end_turn", 1),
        ]
    );
}

#[tokio::test]
async fn replay_diverges_when_the_hook_allows_a_recorded_denial() {
    let (_, entries) = record_denied_then_allowed_stop().await;
    let recorded_denial = stop_denial_was_recorded(&entries);
    let (mut replay, _) = replay_stops(entries, [continue_stop()]);

    assert_stop_replay_diverged(replay.agent.run(TASK).await);
    assert!(recorded_denial, "live run did not record the stop denial");
    assert!(replay.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replay_diverges_when_the_hook_denies_an_allowed_stop_before_later_entries() {
    let next_task = "Check it again";
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop(), continue_stop()]);
    let mut live = stop_loop(
        default_config(),
        vec![text_response(FIRST_REPLY), text_response(FINAL_REPLY)],
        &[hook],
    );
    let mut messages = vec![user_message(TASK)];
    assert!(matches!(
        live.agent.run_single_turn(&mut messages).await.unwrap(),
        TurnResult::Complete { .. }
    ));
    messages.push(user_message(next_task));
    assert!(matches!(
        live.agent.run_single_turn(&mut messages).await.unwrap(),
        TurnResult::Complete { .. }
    ));

    let entries = live.journal.read_all(&live.agent_id).unwrap();
    let (mut replay, _) = replay_stops(entries, [deny_stop()]);
    let mut messages = vec![user_message(TASK)];

    assert_stop_replay_diverged(replay.agent.run_single_turn(&mut messages).await);
    assert!(replay.requests.lock().unwrap().is_empty());
}
