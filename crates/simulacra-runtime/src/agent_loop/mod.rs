//! The core ReAct agent loop.
//!
//! Composites: provider + tool registry + context strategy + journal + budget.
//! Policy (budget, compaction, telemetry) is injected, not hardcoded.
//! ExitReason enum controls termination.

mod construct;
mod hitl;
mod input;
mod journal;
mod meters;
mod replay_helpers;
mod run;
mod sent_hints;
mod tool_execution;
mod tool_runtime;
mod turn;
mod types;

#[cfg(test)]
mod tests;

pub use hitl::{
    AgentHitlRuntime, AgentHitlSenders, REQUEST_INPUT_TOOL_NAME, RequestInputTool,
    ToolApprovalResponse,
};
pub use input::{AgentInputQueue, ChildInputHandle};
pub use types::{
    ActiveTurn, AgentLoopConfig, AgentLoopOutput, StepContext, TurnContext, TurnResult, TurnState,
};

use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex};

use std::sync::atomic::Ordering;
use std::time::Instant;

use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use rust_decimal::Decimal;
use simulacra_hooks::pipeline::HookPipeline;
use simulacra_tool::ToolRegistry;
use simulacra_types::{
    ActivityEvent, AgentId, CapabilityToken, CheckpointData, Clock, ContextStrategy, ExitReason,
    JOURNAL_SCHEMA_VERSION, JournalEntry, JournalEntryKind, JournalStorage, Message, Provider,
    ResourceBudget, Role, SystemClock, TokenUsage, VfsSnapshot, VirtualFs,
};

use crate::RuntimeError;
use crate::activity_sink::{ActivitySink, NoopActivitySink};
use crate::replay::JournalReplayIterator;
use meters::RuntimeMeters;
use replay_helpers::{
    ReplayedToolResult, describe_replay_entry, entry_kind_name, replay_entries_match,
    replay_llm_response, replay_tool_result,
};
use tool_execution::execute_tool_live;
use tool_runtime::{ToolCallRuntime, ToolExecutionResult};

/// Fallback compaction target when the model's context window is unknown.
/// Deliberately conservative: an unknown model gets the historical 128k
/// ceiling rather than a guess that might exceed its real window.
const CONTEXT_TOKEN_LIMIT: u64 = 128_000;

/// The prefixes cover point releases: `claude-opus-5` covers `claude-opus-5-6`.
const ONE_MILLION_WINDOW_FAMILIES: [&str; 4] = [
    "claude-fable-5",
    "claude-mythos-5",
    "claude-opus-5",
    "claude-sonnet-5",
];

/// Best-known context window for a model id, by family. Returns `None` for
/// models this table does not recognize (the caller falls back to
/// [`CONTEXT_TOKEN_LIMIT`]). `[1m]`-suffixed ids get the 1M window regardless
/// of family.
fn model_context_window(model: &str) -> Option<u64> {
    if model.ends_with("[1m]") {
        return Some(1_000_000);
    }
    // These families serve a 1M window at one price for every prompt size.
    // claude-haiku-5 is left out: its price rises on prompts over 100k.
    if ONE_MILLION_WINDOW_FAMILIES
        .iter()
        .any(|family| model.starts_with(family))
    {
        return Some(1_000_000);
    }
    if model.starts_with("claude-") {
        return Some(200_000);
    }
    None
}

/// Compaction target for a 1M-window model, in estimated tokens. The strategies
/// count with cl100k_base, and Claude counts 1.4x to 1.85x as many tokens for the
/// same code, diffs and tool output, so this is up to 740k real tokens. The rest
/// of the window holds what rides on top of the compacted messages: tool schemas
/// (attached after compaction, uncounted by the strategy), the response's
/// max_tokens, and within-turn growth.
const ONE_MILLION_WINDOW_TARGET: u64 = 400_000;

/// The compaction target for a model. A deployment whose tool schemas approach
/// the reserve should set an explicit, lower `context_token_limit`.
fn default_context_limit(model: &str) -> u64 {
    match model_context_window(model) {
        Some(1_000_000) => ONE_MILLION_WINDOW_TARGET,
        Some(window) => window / 5 * 4,
        None => CONTEXT_TOKEN_LIMIT,
    }
}

/// Size the compaction window: the lesser of the remaining cost budget and the
/// model context ceiling. `max_tokens == 0` means an unlimited cost budget.
fn compaction_token_limit(max_tokens: u64, used_tokens: u64, context_limit: u64) -> u64 {
    let remaining = if max_tokens == 0 {
        u64::MAX
    } else {
        max_tokens.saturating_sub(used_tokens)
    };
    remaining.min(context_limit)
}

/// The core ReAct agent loop.
///
/// Runs: receive task -> [LLM -> tool calls -> journal -> repeat] -> exit.
/// Supports replay: when given a replay journal, replays recorded results
/// until the frontier, then switches to live execution.
pub struct AgentLoop {
    config: AgentLoopConfig,
    provider: Box<dyn Provider>,
    tools: Arc<ToolRegistry>,
    context_strategy: Box<dyn ContextStrategy>,
    journal: Arc<dyn JournalStorage>,
    budget: ResourceBudget,
    budget_mirror: Option<Arc<Mutex<ResourceBudget>>>,
    turn_mirror: Option<Arc<AtomicU64>>,
    clock: Box<dyn Clock>,
    replay: Option<JournalReplayIterator>,
    /// Governance hook pipeline for LLM call interception (S026).
    pipeline: Option<Arc<HookPipeline>>,
    /// Activity sink for real-time event emission (S019).
    /// If None at construction, a `NoopActivitySink` is used.
    sink: Arc<dyn ActivitySink>,
    /// Count of journal write failures since last drain.
    /// Surfaced to the caller so the user sees a warning instead of silent data loss.
    journal_write_failures: AtomicU32,
    /// Optional VFS handle used to restore `vfs_snapshot` from a `CheckpointData`
    /// during replay-from-checkpoint. When `None`, VFS state is not restored
    /// (tests and some in-process callers may legitimately skip this).
    vfs: Option<Arc<dyn VirtualFs>>,
    /// Runtime-owned cancellation token shared with supervisors or interactive
    /// sessions.
    cancellation: Option<crate::CancellationToken>,
    /// Optional queue for parent steering messages delivered to live child agents.
    input_queue: Option<AgentInputQueue>,
    /// Optional human-in-the-loop channels for server-launched resumable waits.
    hitl: Option<AgentHitlRuntime>,
    /// First journal entry not yet inspected for an asynchronous spawn-hook kill.
    ///
    /// This cursor is initialized from the journal state that predates this loop,
    /// then advanced monotonically as turns run. That prevents a newly completed
    /// child from killing its parent only when completion happens to overlap the
    /// synchronous `spawn_agent` tool call.
    spawn_hook_journal_frontier: Option<usize>,
    /// Live first-wins spawn-policy signal for this parent. This remains
    /// authoritative even when the corresponding HookKill audit append fails.
    policy_kill_signal: Arc<crate::policy_kill::PolicyKillSignal>,
    /// Stops the `stop` chain has denied since the last one it let through.
    stop_denials: u32,
    sent_hints: sent_hints::SentHints,
}
