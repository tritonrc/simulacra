//! A loop whose cancellation token is signalled starts no further tool call.
//!
//! The runtime is single-threaded so a spawned call runs only when the
//! dispatcher yields. Tools that wait for runtime cancellation are awaited
//! rather than aborted, which makes a call that was spawned visible as an
//! invocation.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use simulacra_runtime::{
    AgentHitlRuntime, AgentHitlSenders, CancellationToken, ToolApprovalResponse, TurnResult,
};
use simulacra_types::Role;
use tokio::sync::{Barrier, Notify};

#[path = "support/cancel_rig.rs"]
mod rig;
use rig::{
    Behavior, ProbeTool, SignalAt, assert_cancelled, assert_parallel, assert_serial, conversation,
    invocations, processed, seen, step, token,
};

async fn next_event(events: &mut tokio::sync::mpsc::UnboundedReceiver<String>, wanted: &str) {
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("the event must arrive")
            .expect("the activity channel stays open");
        if event == wanted {
            return;
        }
    }
}

#[tokio::test]
async fn serial_batch_cancelled_in_flight_starts_no_later_call() {
    let entered = Arc::new(Notify::new());
    let first = ProbeTool::new("tool_a").behavior(Behavior::Pending(entered.clone()));
    let second = ProbeTool::new("tool_b").waits();
    let second_runs = invocations(&second);
    let cancel = token();
    let rig = rig::rig(
        vec![first, second],
        &["tool_a", "tool_b"],
        Some(cancel.clone()),
        SignalAt::Never,
    );

    let mut agent = rig.agent;
    let turn = tokio::spawn(async move {
        let mut messages = conversation();
        let result = step(&mut agent, &mut messages).await;
        let next = step(&mut agent, &mut messages).await;
        (result, next)
    });
    entered.notified().await;
    cancel.signal();
    let (result, next) = turn.await.unwrap();

    assert_cancelled(&processed(result), &rig.journal, &["call-1", "call-2"]);
    assert_eq!(seen(&second_runs), 0, "the second tool must not start");
    assert_eq!(rig.hooks.before_count("tool_b"), 0, "nor its before-hook");
    assert_serial(&rig.log, &["call-1", "call-2"]);
    assert!(matches!(next, TurnResult::Cancelled));
}

#[tokio::test]
async fn parallel_batch_signalled_before_dispatch_invokes_no_tool() {
    let tools = vec![
        ProbeTool::new("tool_a").parallel().waits(),
        ProbeTool::new("tool_b").parallel().waits(),
    ];
    let runs: Vec<_> = tools.iter().map(invocations).collect();
    let mut rig = rig::rig(
        tools,
        &["tool_a", "tool_b"],
        Some(token()),
        SignalAt::AfterLlm,
    );

    let mut messages = conversation();
    let result = step(&mut rig.agent, &mut messages).await;
    let next = step(&mut rig.agent, &mut messages).await;

    assert_cancelled(&processed(result), &rig.journal, &["call-1", "call-2"]);
    assert_eq!(runs.iter().map(rig::seen).collect::<Vec<_>>(), [0, 0]);
    assert_eq!(rig.hooks.before_count("tool_a"), 0);
    assert_eq!(rig.hooks.before_count("tool_b"), 0);
    assert_parallel(&rig.log, 2);
    assert!(matches!(next, TurnResult::Cancelled));
}

#[tokio::test]
async fn parallel_batch_signalled_from_first_before_hook_keeps_later_calls_out() {
    let entered = Arc::new(Notify::new());
    let tools = vec![
        ProbeTool::new("tool_a")
            .parallel()
            .behavior(Behavior::Pending(entered)),
        ProbeTool::new("tool_b").parallel().waits(),
        ProbeTool::new("tool_c").parallel().waits(),
    ];
    let later: Vec<_> = tools[1..].iter().map(invocations).collect();
    let mut rig = rig::rig(
        tools,
        &["tool_a", "tool_b", "tool_c"],
        Some(token()),
        SignalAt::BeforeTool("tool_a"),
    );

    let mut messages = conversation();
    let result = step(&mut rig.agent, &mut messages).await;
    let next = step(&mut rig.agent, &mut messages).await;

    assert_eq!(
        rig.hooks.before_count("tool_a"),
        1,
        "the first call was admitted"
    );
    assert_eq!(later.iter().map(rig::seen).collect::<Vec<_>>(), [0, 0]);
    assert_eq!(rig.hooks.before_count("tool_b"), 0);
    assert_eq!(rig.hooks.before_count("tool_c"), 0);
    assert_cancelled(
        &processed(result),
        &rig.journal,
        &["call-1", "call-2", "call-3"],
    );
    assert_parallel(&rig.log, 3);
    assert!(matches!(next, TurnResult::Cancelled));
}

type Runs = Vec<Arc<AtomicUsize>>;

fn approval_rig(signal_at: SignalAt) -> (rig::Rig, Runs, AgentHitlSenders, CancellationToken) {
    let tools = vec![ProbeTool::new("tool_a"), ProbeTool::new("tool_b")];
    let runs = tools.iter().map(invocations).collect();
    let cancel = token();
    let mut rig = rig::rig(
        tools,
        &["tool_a", "tool_b"],
        Some(cancel.clone()),
        signal_at,
    );
    let (senders, hitl) = AgentHitlRuntime::channel_pair(true);
    rig.agent.set_hitl_runtime(hitl);
    (rig, runs, senders, cancel)
}

#[tokio::test]
async fn approval_is_not_requested_once_the_token_is_signalled() {
    let (mut rig, runs, _senders, _cancel) = approval_rig(SignalAt::AfterLlm);

    let mut messages = conversation();
    let result = step(&mut rig.agent, &mut messages).await;
    let next = step(&mut rig.agent, &mut messages).await;

    assert_eq!(
        rig.log.count_prefix("approval:"),
        0,
        "{:?}",
        rig.log.entries()
    );
    assert_cancelled(&processed(result), &rig.journal, &["call-1", "call-2"]);
    assert_eq!(runs.iter().map(rig::seen).collect::<Vec<_>>(), [0, 0]);
    assert!(matches!(next, TurnResult::Cancelled));
}

#[tokio::test]
async fn signal_while_waiting_for_approval_answers_cancelled_and_asks_no_more() {
    let (mut rig, runs, _senders, cancel) = approval_rig(SignalAt::Never);

    let mut agent = rig.agent;
    let turn = tokio::spawn(async move {
        let mut messages = conversation();
        let result = step(&mut agent, &mut messages).await;
        let next = step(&mut agent, &mut messages).await;
        (result, next)
    });
    next_event(&mut rig.events, "approval:call-1").await;
    cancel.signal();
    let (result, next) = turn.await.unwrap();

    assert_cancelled(&processed(result), &rig.journal, &["call-1", "call-2"]);
    assert_eq!(
        rig.log.count_prefix("approval:"),
        1,
        "{:?}",
        rig.log.entries()
    );
    assert_eq!(runs.iter().map(rig::seen).collect::<Vec<_>>(), [0, 0]);
    assert!(matches!(next, TurnResult::Cancelled));
}

#[tokio::test]
async fn genuine_denial_is_still_a_denial() {
    let (mut rig, runs, senders, _cancel) = approval_rig(SignalAt::Never);

    let mut agent = rig.agent;
    let turn = tokio::spawn(async move {
        let mut messages = conversation();
        let result = step(&mut agent, &mut messages).await;
        let next = step(&mut agent, &mut messages).await;
        (result, next)
    });
    next_event(&mut rig.events, "approval:call-1").await;
    for (id, approved, reason) in [("call-1", false, Some("not today")), ("call-2", true, None)] {
        if id == "call-2" {
            next_event(&mut rig.events, "approval:call-2").await;
        }
        senders
            .approval_tx
            .send(ToolApprovalResponse {
                tool_call_id: id.into(),
                approved,
                reason: reason.map(Into::into),
            })
            .await
            .unwrap();
    }
    let (result, next) = turn.await.unwrap();

    let results = processed(result);
    assert_eq!(results[0].content, "ERROR: approval denied: not today");
    assert!(
        !results[1].content.starts_with("ERROR"),
        "{}",
        results[1].content
    );
    assert_eq!(runs.iter().map(rig::seen).collect::<Vec<_>>(), [0, 1]);
    assert!(matches!(next, TurnResult::Complete { .. }));
}

async fn assert_normal_continuation(mut rig: rig::Rig, runs: Runs, names: &[&str]) {
    let mut messages = conversation();
    let results = processed(step(&mut rig.agent, &mut messages).await);

    assert_eq!(
        runs.iter().map(rig::seen).collect::<Vec<_>>(),
        vec![1; names.len()]
    );
    for name in names {
        assert_eq!(rig.hooks.before_count(name), 1);
    }
    assert_eq!(results.len(), names.len());
    for (i, (message, name)) in results.iter().zip(names).enumerate() {
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id, Some(format!("call-{}", i + 1)));
        assert!(!message.content.starts_with("ERROR"), "{}", message.content);
        assert!(message.content.contains(name), "{}", message.content);
    }
    assert!(matches!(
        step(&mut rig.agent, &mut messages).await,
        TurnResult::Complete { .. }
    ));
}

async fn control_serial(with_token: bool) {
    let tools = vec![ProbeTool::new("tool_a"), ProbeTool::new("tool_b")];
    let runs = tools.iter().map(invocations).collect();
    let rig = rig::rig(
        tools,
        &["tool_a", "tool_b"],
        with_token.then(token),
        SignalAt::Never,
    );
    assert_normal_continuation(rig, runs, &["tool_a", "tool_b"]).await;
}

async fn control_parallel(with_token: bool) {
    let barrier = Arc::new(Barrier::new(2));
    let tools: Vec<ProbeTool> = ["tool_a", "tool_b"]
        .map(|name| {
            ProbeTool::new(name)
                .parallel()
                .behavior(Behavior::Barrier(barrier.clone()))
        })
        .into();
    let runs: Runs = tools.iter().map(invocations).collect();
    let mut rig = rig::rig(
        tools,
        &["tool_a", "tool_b"],
        with_token.then(token),
        SignalAt::Never,
    );
    // The barrier only releases when both calls are in flight together.
    let mut messages = conversation();
    let results = processed(step(&mut rig.agent, &mut messages).await);
    assert_parallel(&rig.log, 2);
    assert_eq!(results.len(), 2);
    assert_eq!(runs.iter().map(rig::seen).collect::<Vec<_>>(), [1, 1]);
    assert!(matches!(
        step(&mut rig.agent, &mut messages).await,
        TurnResult::Complete { .. }
    ));
}

#[tokio::test]
async fn serial_batch_without_a_token_runs_every_tool_once() {
    control_serial(false).await;
}

#[tokio::test]
async fn serial_batch_with_an_unsignalled_token_runs_every_tool_once() {
    control_serial(true).await;
}

#[tokio::test]
async fn parallel_batch_without_a_token_runs_every_tool_once() {
    control_parallel(false).await;
}

#[tokio::test]
async fn parallel_batch_with_an_unsignalled_token_runs_every_tool_once() {
    control_parallel(true).await;
}
