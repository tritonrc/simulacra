use super::*;
use crate::agent_loop::tests::otel_span_tests::capture_events;

#[tokio::test]
async fn denied_stop_logs_one_info_event_with_the_agent_hook_and_reason() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop()]);
    let mut fixture = stop_loop(default_config(), vec![text_response("Answer")], &[hook]);
    let mut messages = vec![user_message("Check the answer")];
    let (result, events) = capture_events(fixture.agent.run_single_turn(&mut messages)).await;
    result.unwrap();

    let denial_events: Vec<_> = events
        .iter()
        .filter(|event| {
            event
                .fields
                .get("message")
                .is_some_and(|message| message == "hook denied stop")
        })
        .collect();
    assert_eq!(
        denial_events.len(),
        1,
        "expected one 'hook denied stop' event"
    );
    let event = denial_events[0];
    assert_eq!(event.level, "INFO");
    assert_eq!(
        event.fields.get("simulacra.agent.id").map(String::as_str),
        Some(fixture.agent_id.0.as_str())
    );
    assert_eq!(
        event.fields.get("simulacra.hook.name").map(String::as_str),
        Some(STOP_HOOK)
    );
    assert_eq!(
        event.fields.get("reason").map(String::as_str),
        Some(DENIAL_REASON)
    );
}
