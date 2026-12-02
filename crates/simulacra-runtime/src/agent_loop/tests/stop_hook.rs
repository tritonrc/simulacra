use super::*;
use serde_json::{Value, json};
use simulacra_hooks::{HookError, HookModule, Operation, Phase, Verdict};
use std::collections::VecDeque;

#[path = "stop_hook/audit.rs"]
mod audit;
#[path = "stop_hook/continuation.rs"]
mod continuation;
#[path = "stop_hook/observability.rs"]
mod observability;
#[path = "stop_hook/replay.rs"]
mod replay;
#[path = "stop_hook/spawn_kill.rs"]
mod spawn_kill;

const STOP_HOOK: &str = "check-final-reply";
const DENIAL_REASON: &str = "Please finish the summary.\nInclude the sources.";
const KILL_REASON: &str = "The reply violates policy.";
const TIMEOUT_HOOK: &str = "slow-review";

struct ScriptedStopHook {
    name: &'static str,
    verdicts: Mutex<VecDeque<Result<Verdict, HookError>>>,
    contexts: Mutex<Vec<Value>>,
}

impl ScriptedStopHook {
    fn new(
        name: &'static str,
        verdicts: impl IntoIterator<Item = Result<Verdict, HookError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            verdicts: Mutex::new(verdicts.into_iter().collect()),
            contexts: Mutex::new(Vec::new()),
        })
    }

    fn contexts(&self) -> Vec<Value> {
        self.contexts.lock().unwrap().clone()
    }
}

impl HookModule for ScriptedStopHook {
    fn name(&self) -> &str {
        self.name
    }

    fn invoke(
        &self,
        phase: Phase,
        operation: Operation,
        context: &str,
    ) -> Result<Verdict, HookError> {
        assert_eq!(phase, Phase::Before);
        assert_eq!(operation, Operation::Stop);
        self.contexts
            .lock()
            .unwrap()
            .push(serde_json::from_str(context).expect("stop context should be JSON"));
        self.verdicts
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra stop hook call")
    }
}

fn deny_stop() -> Result<Verdict, HookError> {
    Ok(Verdict::Deny(DENIAL_REASON.into()))
}

fn continue_stop() -> Result<Verdict, HookError> {
    Ok(Verdict::continue_unchanged())
}

fn timeout_stop() -> Result<Verdict, HookError> {
    Err(HookError::Timeout {
        hook: TIMEOUT_HOOK.into(),
        timeout_ms: 25,
    })
}

type RecordedRequests = Arc<Mutex<Vec<Vec<Message>>>>;

struct RecordingProvider {
    provider: FakeProvider,
    requests: RecordedRequests,
}

impl Provider for RecordingProvider {
    fn chat<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
    > {
        self.requests.lock().unwrap().push(messages.to_vec());
        self.provider.chat(messages, tools, budget)
    }
}

struct StopFixture {
    agent: AgentLoop,
    requests: RecordedRequests,
    journal: Arc<InMemoryJournalStorage>,
    agent_id: AgentId,
}

fn stop_loop(
    config: AgentLoopConfig,
    replies: Vec<ProviderResponse>,
    hooks: &[Arc<ScriptedStopHook>],
) -> StopFixture {
    let mut pipeline = HookPipeline::new();
    for hook in hooks {
        pipeline.add(Operation::Stop, Arc::clone(hook) as Arc<dyn HookModule>);
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(InMemoryJournalStorage::new());
    let agent_id = config.agent_id.clone();
    let mut tools = ToolRegistry::new();
    tools.register(Box::new(EchoTool)).unwrap();
    let agent = AgentLoop::new(
        config,
        Box::new(RecordingProvider {
            provider: FakeProvider::new(replies),
            requests: Arc::clone(&requests),
        }),
        tools,
        Box::new(PassthroughContext),
        journal.clone(),
        default_budget(),
        None,
        (!hooks.is_empty()).then(|| Arc::new(pipeline)),
    );
    StopFixture {
        agent,
        requests,
        journal,
        agent_id,
    }
}

fn user_message(content: &str) -> Message {
    Message {
        role: Role::User,
        content: content.into(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_content: Vec::new(),
    }
}

fn stop_context(agent_id: &str, content: &str, finish_reason: &str, denials: u64) -> Value {
    json!({
        "agent_id": agent_id,
        "content": content,
        "finish_reason": finish_reason,
        "denials": denials,
    })
}

#[tokio::test]
async fn stop_hook_receives_the_complete_reply_context() {
    let config = AgentLoopConfig {
        agent_id: AgentId("final-reply-agent".into()),
        ..default_config()
    };
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut fixture = stop_loop(
        config,
        vec![text_response("The answer is ready.")],
        std::slice::from_ref(&hook),
    );

    fixture.agent.run("Give me the answer.").await.unwrap();
    assert_eq!(
        hook.contexts(),
        [stop_context(
            "final-reply-agent",
            "The answer is ready.",
            "end_turn",
            0
        )],
        "the kept reply should reach the stop chain once with its full context"
    );
}

#[tokio::test]
async fn stop_hook_receives_the_max_tokens_finish_reason_after_truncated_calls_are_dropped() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut response = tool_call_response_under_max_tokens("echo", json!({"text": "partial"}));
    response.message.content = "Partial reply".into();
    let mut fixture = stop_loop(
        default_config(),
        vec![response],
        std::slice::from_ref(&hook),
    );

    fixture.agent.run("Give me a reply.").await.unwrap();
    assert_eq!(
        hook.contexts(),
        [stop_context(
            &fixture.agent_id.0,
            "Partial reply",
            "max_tokens",
            0
        )],
        "the reply kept after truncation should reach the stop chain"
    );
}

#[tokio::test]
async fn stop_hook_skips_the_tool_call_turn_and_runs_on_the_final_reply() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut fixture = stop_loop(
        default_config(),
        vec![
            tool_call_response("echo", json!({"text": "intermediate"})),
            text_response("The tool is done."),
        ],
        std::slice::from_ref(&hook),
    );
    let mut messages = vec![user_message("Use echo.")];

    let tool_turn = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(
        matches!(tool_turn, TurnResult::ToolCallsProcessed { tool_results, .. }
        if tool_results.len() == 1 && tool_results[0].content.contains("intermediate"))
    );
    assert!(
        hook.contexts().is_empty(),
        "the tool call should skip the stop chain"
    );
    let final_turn = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    assert!(matches!(final_turn, TurnResult::Complete { .. }));
    assert_eq!(
        hook.contexts(),
        [stop_context(
            &fixture.agent_id.0,
            "The tool is done.",
            "end_turn",
            0
        )],
        "only the final reply should reach the stop chain"
    );
}

#[tokio::test]
async fn stop_hooks_that_continue_leave_the_completed_turn_unchanged() {
    let reply = text_response("Original reply");
    let changed = stop_context("different-agent", "Rewritten reply", "max_tokens", 9);
    let modifier = ScriptedStopHook::new(
        "rewrite-context",
        [Ok(Verdict::Continue(Some(changed.to_string())))],
    );
    let observer = ScriptedStopHook::new(STOP_HOOK, [continue_stop()]);
    let mut baseline = stop_loop(default_config(), vec![reply.clone()], &[]);
    let mut hooked = stop_loop(
        default_config(),
        vec![reply],
        &[modifier.clone(), observer.clone()],
    );
    let mut baseline_messages = vec![user_message("Give me a reply.")];
    let mut hooked_messages = baseline_messages.clone();

    let baseline_turn = baseline
        .agent
        .run_single_turn(&mut baseline_messages)
        .await
        .unwrap();
    let hooked_turn = hooked
        .agent
        .run_single_turn(&mut hooked_messages)
        .await
        .unwrap();
    let (
        TurnResult::Complete {
            message: baseline_reply,
            finish_reason: baseline_reason,
        },
        TurnResult::Complete {
            message: hooked_reply,
            finish_reason: hooked_reason,
        },
    ) = (baseline_turn, hooked_turn)
    else {
        panic!("both turns should complete");
    };
    assert_eq!(json!(hooked_reply), json!(baseline_reply));
    assert_eq!(hooked_reason, baseline_reason);
    assert_eq!(json!(hooked_messages), json!(baseline_messages));
    assert_eq!(
        modifier.contexts().len(),
        1,
        "the context-changing stop hook should run"
    );
    assert_eq!(
        observer.contexts(),
        [changed],
        "the next stop hook should see the changed context"
    );
}

#[tokio::test]
async fn stop_denial_returns_the_reply_and_appends_the_exact_reason_as_a_user_message() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop()]);
    let reply = text_response("An incomplete answer");
    let expected_reply = reply.message.clone();
    let mut fixture = stop_loop(default_config(), vec![reply], &[hook]);
    let mut messages = vec![user_message("Give me a complete answer.")];

    let turn = fixture.agent.run_single_turn(&mut messages).await.unwrap();
    let TurnResult::StopDenied {
        assistant_message,
        reason,
    } = turn
    else {
        panic!("expected stop denial, got {turn:?}");
    };
    assert_eq!(json!(assistant_message), json!(expected_reply));
    assert_eq!(reason, DENIAL_REASON);
    assert_eq!(
        json!(messages),
        json!([
            user_message("Give me a complete answer."),
            expected_reply,
            user_message(DENIAL_REASON)
        ])
    );
}

#[tokio::test]
async fn run_continues_after_a_stop_denial_and_counts_both_replies() {
    let hook = ScriptedStopHook::new(STOP_HOOK, [deny_stop(), continue_stop()]);
    let first = s059_cached_response(text_response("An incomplete answer"), 10, 5, 7, 3);
    let second = s059_cached_response(text_response("The complete answer"), 11, 6, 4, 2);
    let expected_tail = json!([first.message, user_message(DENIAL_REASON)]);
    let expected_output = json!([first.message, user_message(DENIAL_REASON), second.message]);
    let mut fixture = stop_loop(default_config(), vec![first, second], &[hook]);

    let output = fixture
        .agent
        .run("Give me a complete answer.")
        .await
        .unwrap();
    assert_eq!(output.exit_reason, ExitReason::Complete);
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "a denied stop should cause a second provider request"
    );
    assert_eq!(json!(requests[1][requests[1].len() - 2..]), expected_tail);
    assert_eq!(
        json!(output.messages[output.messages.len() - 3..]),
        expected_output
    );
    assert_eq!(
        json!(output.token_usage),
        json!({
            "input_tokens": 21,
            "output_tokens": 11,
            "cache_read_input_tokens": 11,
            "cache_write_input_tokens": 5
        })
    );
}
