use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use simulacra_context::SlidingWindowStrategy;
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use simulacra_runtime::{
    ActivitySink, AgentLoop, AgentLoopConfig, CancellationToken, InMemoryJournalStorage, TurnResult,
};
use simulacra_tool::ToolRegistry;
use simulacra_types::{
    ActivityEvent, AgentId, CapabilityToken, FinishReason, JournalEntryKind, JournalStorage,
    Message, Provider, ProviderError, ProviderResponse, ResourceBudget, Role, Tool,
    ToolCallMessage, ToolDefinition, ToolError,
};
use tokio::sync::{Barrier, Notify, mpsc};

pub const AGENT: &str = "cancel-start-agent";

pub enum Behavior {
    Immediate,
    /// Signals that it was entered, then never finishes on its own.
    Pending(Arc<Notify>),
    Barrier(Arc<Barrier>),
}

pub struct ProbeTool {
    name: String,
    parallel: bool,
    waits: bool,
    behavior: Behavior,
    pub invocations: Arc<AtomicUsize>,
}

impl ProbeTool {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            parallel: false,
            waits: false,
            behavior: Behavior::Immediate,
            invocations: Arc::default(),
        }
    }

    pub fn parallel(mut self) -> Self {
        self.parallel = true;
        self
    }

    /// A tool that waits for runtime cancellation is awaited, not aborted, so a
    /// task that was spawned runs to completion and its invocation is visible.
    pub fn waits(mut self) -> Self {
        self.waits = true;
        self
    }

    pub fn behavior(mut self, behavior: Behavior) -> Self {
        self.behavior = behavior;
        self
    }
}

impl Tool for ProbeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Counts its invocations".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    fn call(
        &self,
        _arguments: serde_json::Value,
        _capability: &CapabilityToken,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, ToolError>> + Send + '_>> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match &self.behavior {
                Behavior::Immediate => {}
                Behavior::Pending(entered) => {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                }
                Behavior::Barrier(barrier) => {
                    barrier.wait().await;
                }
            }
            Ok(serde_json::json!({ "tool": self.name }))
        })
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.parallel
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        self.waits
    }
}

pub enum SignalAt {
    Never,
    /// Once the provider's reply is accepted, before any call is dispatched.
    AfterLlm,
    /// From whichever tool's `tool_call` before-hook runs first.
    FirstBeforeAny,
}

pub struct HookProbe {
    before: Mutex<HashMap<String, usize>>,
    first: Mutex<Option<String>>,
    signal_at: SignalAt,
    token: Option<CancellationToken>,
}

impl HookProbe {
    pub fn before_count(&self, tool: &str) -> usize {
        self.before.lock().unwrap().get(tool).copied().unwrap_or(0)
    }

    /// The tool whose before-hook ran first.
    pub fn first_before(&self) -> Option<String> {
        self.first.lock().unwrap().clone()
    }

    fn signal(&self) {
        if let Some(token) = &self.token {
            token.signal();
        }
    }
}

impl HookModule for HookProbe {
    fn name(&self) -> &str {
        "cancel-start-probe"
    }

    fn invoke(&self, phase: Phase, op: Operation, context: &str) -> Result<Verdict, HookError> {
        match (op, phase, &self.signal_at) {
            (Operation::Llm, Phase::After, SignalAt::AfterLlm) => self.signal(),
            (Operation::ToolCall, Phase::Before, _) => {
                let context: serde_json::Value = serde_json::from_str(context).unwrap();
                let tool = context["tool"].as_str().unwrap().to_owned();
                if matches!(self.signal_at, SignalAt::FirstBeforeAny) {
                    let mut first = self.first.lock().unwrap();
                    if first.is_none() {
                        *first = Some(tool.clone());
                        self.signal();
                    }
                }
                *self.before.lock().unwrap().entry(tool).or_default() += 1;
            }
            _ => {}
        }
        Ok(Verdict::Continue(None))
    }
}

struct ScriptedProvider(Mutex<Vec<ProviderResponse>>);

impl Provider for ScriptedProvider {
    fn chat<'a>(
        &'a self,
        _messages: &'a [Message],
        _tools: &'a [ToolDefinition],
        _budget: &'a mut ResourceBudget,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        let reply = self.0.lock().unwrap().remove(0);
        Box::pin(std::future::ready(Ok(reply)))
    }
}

fn reply(tool_calls: Vec<ToolCallMessage>, finish_reason: FinishReason) -> ProviderResponse {
    ProviderResponse {
        message: Message {
            role: Role::Assistant,
            content: if tool_calls.is_empty() { "done" } else { "" }.into(),
            tool_calls,
            tool_call_id: None,
            provider_content: vec![],
        },
        token_usage: Default::default(),
        finish_reason,
        provider_response_id: None,
        model: "test-model".into(),
    }
}

/// Activity entries as `start:<id>`, `finish:<id>` and `approval:<id>`.
pub struct Log {
    entries: Mutex<Vec<String>>,
    tx: mpsc::UnboundedSender<String>,
}

impl Log {
    pub fn entries(&self) -> Vec<String> {
        self.entries.lock().unwrap().clone()
    }

    pub fn count_prefix(&self, prefix: &str) -> usize {
        self.entries()
            .iter()
            .filter(|e| e.starts_with(prefix))
            .count()
    }
}

impl ActivitySink for Log {
    fn emit(&self, event: ActivityEvent) {
        let entry = match event {
            ActivityEvent::ToolStart { tool_call_id, .. } => format!("start:{tool_call_id}"),
            ActivityEvent::ToolFinish { tool_call_id, .. } => format!("finish:{tool_call_id}"),
            ActivityEvent::ToolApprovalRequired { tool_call_id, .. } => {
                format!("approval:{tool_call_id}")
            }
            _ => return,
        };
        self.entries.lock().unwrap().push(entry.clone());
        let _ = self.tx.send(entry);
    }
}

pub struct Rig {
    pub agent: AgentLoop,
    pub journal: Arc<InMemoryJournalStorage>,
    pub log: Arc<Log>,
    pub events: mpsc::UnboundedReceiver<String>,
    pub hooks: Arc<HookProbe>,
}

/// One scripted reply calling `calls` (ids `call-1`, `call-2`, ...) and a final
/// text reply for the step after it.
pub fn rig(
    tools: Vec<ProbeTool>,
    calls: &[&str],
    token: Option<CancellationToken>,
    signal_at: SignalAt,
) -> Rig {
    let hooks = Arc::new(HookProbe {
        before: Mutex::default(),
        first: Mutex::default(),
        signal_at,
        token: token.clone(),
    });
    let mut pipeline = HookPipeline::new();
    pipeline.add(Operation::Llm, hooks.clone());
    pipeline.add(Operation::ToolCall, hooks.clone());
    let pipeline = Arc::new(pipeline);

    let mut registry = ToolRegistry::new();
    registry.set_pipeline(Arc::clone(&pipeline));
    for tool in tools {
        registry.register(Box::new(tool)).unwrap();
    }

    let tool_calls = calls
        .iter()
        .enumerate()
        .map(|(i, name)| ToolCallMessage {
            id: format!("call-{}", i + 1),
            name: (*name).into(),
            arguments: serde_json::json!({}),
        })
        .collect();
    let provider = ScriptedProvider(Mutex::new(vec![
        reply(tool_calls, FinishReason::ToolUse),
        reply(vec![], FinishReason::EndTurn),
    ]));

    let (tx, events) = mpsc::unbounded_channel();
    let log = Arc::new(Log {
        entries: Mutex::default(),
        tx,
    });
    let journal = Arc::new(InMemoryJournalStorage::new());
    let mut agent = AgentLoop::new(
        AgentLoopConfig {
            agent_id: AgentId(AGENT.into()),
            system_prompt: "Test prompt.".into(),
            model: "test-model".into(),
            max_turns: 4,
            capability: Default::default(),
            context_token_limit: None,
        },
        Box::new(provider),
        registry,
        Box::new(SlidingWindowStrategy::new()),
        journal.clone(),
        ResourceBudget::new(1000, 4, rust_decimal::Decimal::ZERO, 0),
        Some(log.clone()),
        Some(pipeline),
    );
    if let Some(token) = token {
        agent.set_cancellation_token(token);
    }
    Rig {
        agent,
        journal,
        log,
        events,
        hooks,
    }
}

pub fn token() -> CancellationToken {
    CancellationToken::new(Duration::from_millis(50))
}

pub fn conversation() -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: "go".into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }]
}

pub async fn step(agent: &mut AgentLoop, messages: &mut Vec<Message>) -> TurnResult {
    tokio::time::timeout(Duration::from_secs(5), agent.run_single_turn(messages))
        .await
        .expect("the step must not hang")
        .unwrap()
}

pub fn processed(result: TurnResult) -> Vec<Message> {
    match result {
        TurnResult::ToolCallsProcessed { tool_results, .. } => tool_results,
        other => panic!("expected ToolCallsProcessed, got {other:?}"),
    }
}

pub fn invocations(tool: &ProbeTool) -> Arc<AtomicUsize> {
    Arc::clone(&tool.invocations)
}

pub fn seen(count: &Arc<AtomicUsize>) -> usize {
    count.load(Ordering::SeqCst)
}

/// One cancelled answer per id, in the message list and in the journal.
pub fn assert_cancelled(results: &[Message], journal: &InMemoryJournalStorage, ids: &[&str]) {
    assert_eq!(results.len(), ids.len(), "one result per call");
    for (message, id) in results.iter().zip(ids) {
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some(*id));
        assert_eq!(message.content, "ERROR: cancelled by user");
    }
    assert_journal_cancelled(journal, ids);
}

pub fn assert_journal_cancelled(journal: &InMemoryJournalStorage, ids: &[&str]) {
    let entries = journal.read_all(&AgentId(AGENT.into())).unwrap();
    for id in ids {
        let journalled: Vec<(String, bool)> = entries
            .iter()
            .filter_map(|e| match &e.entry {
                JournalEntryKind::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } if tool_call_id.as_deref() == Some(*id) => Some((content.clone(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(journalled, vec![("cancelled by user".to_string(), true)]);
    }
}

/// The parallel path announces every call before any of them finishes.
pub fn assert_parallel(log: &Log, calls: usize) {
    let entries = log.entries();
    let first_finish = entries
        .iter()
        .position(|e| e.starts_with("finish:"))
        .unwrap();
    assert_eq!(
        first_finish, calls,
        "every start precedes every finish: {entries:?}"
    );
    assert_eq!(log.count_prefix("start:"), calls);
    assert_eq!(log.count_prefix("finish:"), calls);
}

/// The serial path finishes each call before it starts the next.
pub fn assert_serial(log: &Log, ids: &[&str]) {
    let expected: Vec<String> = ids
        .iter()
        .flat_map(|id| [format!("start:{id}"), format!("finish:{id}")])
        .collect();
    assert_eq!(log.entries(), expected);
}
