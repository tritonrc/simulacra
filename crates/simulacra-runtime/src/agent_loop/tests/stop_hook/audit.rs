use super::*;

#[tokio::test]
async fn stop_denial_is_journaled_after_the_reply_with_the_hook_name_and_reason() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("Needs revision")],
        &[hook],
    );
    let mut messages = vec![user_message("Give me a complete answer.")];
    fixture.agent.run_single_turn(&mut messages).await.unwrap();

    let entries = fixture.journal.read_all(&fixture.agent_id).unwrap();
    let reply_index = entries
        .iter()
        .position(|entry| {
            matches!(&entry.entry, JournalEntryKind::LlmResponse {
                assistant_message: Some(reply), ..
            } if reply.content == "Needs revision")
        })
        .expect("the denied reply should be journaled");
    let denials: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match &entry.entry {
            JournalEntryKind::HookDenial {
                hook_name,
                operation,
                reason,
            } => Some((
                index,
                hook_name.as_str(),
                operation.as_str(),
                reason.as_str(),
            )),
            _ => None,
        })
        .collect();
    assert!(
        matches!(denials.as_slice(), [(index, STOP_HOOK, "stop", DENIAL_REASON)] if *index > reply_index),
        "expected one attributed stop denial after the LLM response, got {denials:?}"
    );
}

#[tokio::test]
async fn stop_kill_is_journaled_with_the_hook_name_and_reason() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [Ok(Verdict::Kill(KILL_REASON.into()))]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("Disallowed reply")],
        &[hook],
    );
    fixture.agent.run("Give me a reply.").await.unwrap();

    let entries = fixture.journal.read_all(&fixture.agent_id).unwrap();
    let kills: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            JournalEntryKind::HookKill {
                hook_name,
                operation,
                reason,
            } => Some((hook_name.as_str(), operation.as_str(), reason.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        kills,
        [(STOP_HOOK, "stop", KILL_REASON)],
        "expected one attributed stop kill"
    );
}
