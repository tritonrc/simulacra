use super::*;

#[tokio::test]
async fn stop_denial_count_increments_and_resets_after_an_allowed_stop() {
    let hook = ScriptedStopHook::new(
        STOP_HOOK,
        [deny_stop(), deny_stop(), continue_stop(), continue_stop()],
    );
    let mut fixture = stop_loop(
        default_config(),
        vec![
            text_response("First draft"),
            text_response("Second draft"),
            text_response("Final draft"),
            text_response("Next answer"),
        ],
        std::slice::from_ref(&hook),
    );

    let output = fixture.agent.run("Write a draft.").await.unwrap();
    assert_eq!(output.exit_reason, ExitReason::Complete);
    let mut messages = output.messages;
    messages.push(user_message("One more question."));
    let turn = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(matches!(turn, TurnResult::Complete { .. }));
    let counts: Vec<_> = hook
        .contexts()
        .into_iter()
        .map(|context| context["denials"].as_u64())
        .collect();
    assert_eq!(
        counts,
        [Some(0), Some(1), Some(2), Some(0)],
        "the stop denial count should reset only after the chain allows a stop"
    );
}

#[tokio::test]
async fn tool_call_turn_preserves_the_stop_denial_count() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop(), continue_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![
            text_response("First attempt"),
            tool_call_response("echo", json!({"text": "source"})),
            text_response("Second attempt"),
        ],
        std::slice::from_ref(&hook),
    );

    let output = fixture.agent.run("Answer with sources.").await.unwrap();
    assert_eq!(output.exit_reason, ExitReason::Complete);
    let counts: Vec<_> = hook
        .contexts()
        .into_iter()
        .map(|context| context["denials"].as_u64())
        .collect();
    assert_eq!(
        counts,
        [Some(0), Some(1)],
        "a tool call between stops should preserve the outstanding denial"
    );
    assert!(
        output
            .messages
            .iter()
            .any(|message| message.role == Role::Tool)
    );
}

#[tokio::test]
async fn denying_every_stop_ends_at_the_maximum_number_of_turns() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop(), deny_stop(), deny_stop()]);
    let config = AgentLoopConfig {
        max_turns: 3,
        ..default_config()
    };
    let mut fixture = stop_loop(
        config,
        vec![text_response("An incomplete answer"); 3],
        &[hook],
    );

    let output = fixture
        .agent
        .run("Give me a complete answer.")
        .await
        .unwrap();
    assert_eq!(
        output.exit_reason,
        ExitReason::MaxTurns,
        "three denied stops should reach max_turns"
    );
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn stop_hook_kill_ends_the_run_with_the_hook_name_and_reason() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [Ok(Verdict::Kill(KILL_REASON.into()))]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("Disallowed reply")],
        &[hook],
    );

    let output = fixture.agent.run("Give me a reply.").await.unwrap();
    assert_eq!(
        output.exit_reason,
        ExitReason::PolicyKill {
            hook: STOP_HOOK.into(),
            reason: KILL_REASON.into()
        },
        "a stop hook kill should end the run as a policy kill"
    );
}

#[tokio::test]
async fn a_timed_out_stop_hook_allows_the_turn_to_complete() {
    let hook = ScriptedStopHook::new(TIMEOUT_HOOK, [timeout_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("Final reply")],
        std::slice::from_ref(&hook),
    );
    let mut messages = vec![user_message("Give me a reply.")];

    let turn = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(
        matches!(&turn, TurnResult::Complete { message, .. } if message.content == "Final reply"),
        "a stop hook timeout should let the reply complete, got {turn:?}"
    );
    assert_eq!(
        hook.contexts().len(),
        1,
        "the timing-out stop hook should run"
    );
}

#[tokio::test]
async fn a_stop_hook_can_deny_after_an_earlier_stop_hook_times_out() {
    let slow = ScriptedStopHook::new(TIMEOUT_HOOK, [timeout_stop()]);
    let deny = ScriptedStopHook::new(STOP_HOOK, [deny_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("Needs revision")],
        &[slow.clone(), deny.clone()],
    );
    let mut messages = vec![user_message("Give me a complete answer.")];

    let turn = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(
        matches!(&turn, TurnResult::StopDenied { reason, .. } if reason == DENIAL_REASON),
        "the later stop hook should deny with its own reason, got {turn:?}"
    );
    assert_eq!(slow.contexts().len(), 1);
    assert_eq!(deny.contexts(), slow.contexts());
}

#[tokio::test]
async fn stop_hook_skips_a_turn_that_exhausts_its_budget_before_the_call() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("First reply")],
        std::slice::from_ref(&hook),
    );
    fixture.agent.budget.max_turns = 1;
    let mut messages = vec![user_message("Give me a reply.")];

    let completed = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(matches!(completed, TurnResult::Complete { .. }));
    let contexts_before_exhaustion = hook.contexts();
    messages.push(user_message("One more question."));
    let exhausted = fixture.agent.run_single_turn(&mut messages).await.unwrap();

    assert!(matches!(exhausted, TurnResult::BudgetExhausted));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert_eq!(hook.contexts(), contexts_before_exhaustion);
    assert_eq!(
        contexts_before_exhaustion.len(),
        1,
        "only the successful turn should reach the stop chain"
    );
}

#[tokio::test]
async fn stop_hook_skips_a_turn_cancelled_before_the_provider_call() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![text_response("First reply")],
        std::slice::from_ref(&hook),
    );
    let token = crate::CancellationToken::new(std::time::Duration::ZERO);
    fixture.agent.set_cancellation_token(token.clone());
    let mut messages = vec![user_message("Give me a reply.")];

    let completed = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(matches!(completed, TurnResult::Complete { .. }));
    let contexts_before_cancellation = hook.contexts();
    messages.push(user_message("One more question."));
    token.signal();
    let cancelled = fixture.agent.run_single_turn(&mut messages).await.unwrap();

    assert!(matches!(cancelled, TurnResult::Cancelled));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert_eq!(hook.contexts(), contexts_before_cancellation);
    assert_eq!(
        contexts_before_cancellation.len(),
        1,
        "only the uncancelled turn should reach the stop chain"
    );
}

#[tokio::test]
async fn stop_hook_skips_a_cancelled_turn_with_a_delivered_reply() {
    let reply = "Final reply";
    let token = crate::CancellationToken::new(std::time::Duration::ZERO);

    for (cancellation, expected_exit) in [
        (None, ExitReason::Complete),
        (Some(token), ExitReason::Cancelled),
    ] {
        let mut provider = StreamingFakeProvider::new(text_response(reply), vec![reply]);
        provider.cancel_after_chunks = cancellation.clone();

        let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
        let after_contexts = Arc::new(Mutex::new(Vec::new()));
        let mut pipeline = HookPipeline::new();
        pipeline.add(Operation::Stop, hook.clone());
        pipeline.add(
            Operation::Llm,
            Arc::new(RecordingLlmAfterHook {
                after_contexts: after_contexts.clone(),
            }),
        );
        let config = default_config();
        let agent_id = config.agent_id.clone();
        let mut agent = AgentLoop::new(
            config,
            Box::new(provider),
            ToolRegistry::new(),
            Box::new(PassthroughContext),
            Arc::new(InMemoryJournalStorage::new()),
            default_budget(),
            None,
            Some(Arc::new(pipeline)),
        );
        let expected_contexts = if let Some(token) = cancellation {
            agent.set_cancellation_token(token);
            vec![]
        } else {
            vec![stop_context(&agent_id.0, reply, "end_turn", 0)]
        };

        let output = agent.run("Give me a reply.").await.unwrap();

        assert_eq!(output.exit_reason, expected_exit);
        let after_contexts = after_contexts.lock().unwrap();
        assert_eq!(after_contexts.len(), 1);
        assert_eq!(after_contexts[0]["content"], reply);
        assert_eq!(hook.contexts(), expected_contexts);
    }
}
