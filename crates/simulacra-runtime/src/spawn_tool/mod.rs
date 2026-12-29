//! SpawnAgentTool and AgentTaskFactory — moved from simulacra-cli.
//!
//! `SpawnAgentTool` is a `Tool` implementation that sends spawn requests to the
//! supervisor via an mpsc channel. `AgentTaskFactory` is the `TaskFactory`
//! implementation that constructs child `AgentLoop` instances.

mod child_control_tools;
mod child_environment;
mod factory;
mod helpers;
mod json_output;
mod proc_runtime;
mod prompt;
mod provider_adapter;
mod tool;
mod types;

#[cfg(test)]
mod placement_target_tests;
#[cfg(test)]
mod tests;

pub use child_control_tools::{
    CancelChildAgentTool, ChildStatusTool, CloseChildAgentTool, JoinChildAgentTool,
    ListChildAgentTool, SteerChildAgentTool, WaitChildAgentTool,
};
pub use factory::AgentTaskFactory;
pub use prompt::DEFAULT_SYSTEM_PROMPT;
pub use tool::{SpawnAgentGuidance, SpawnAgentTool};
pub use types::{
    ChildCellConfigurator, ChildEnvironmentProvider, ChildFsEnvironment, ChildProviderFactory,
    ChildToolRegistrar, NoopContextStrategy, ProviderKind,
};

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use simulacra_config::{AgentBackend, SimulacraConfig, build_child_placement_capability};
use simulacra_types::{
    AgentId, CapabilityToken, ContextStrategy, JournalStorage, Message, NetworkPermission,
    PathPattern, Provider, ResourceBudget, ToolDefinition, ToolError, VirtualFs,
};
use simulacra_vfs::{HookLister, HostProcFiles, ProcFs, ProcState, ToolLister};

use crate::exit_reason::exit_reason_to_snake_case;
use crate::supervisor::{
    ChildRosterEntry, ChildStatus, ChildTerminalResult, WaitChildResult, WaitChildrenResult,
};
use crate::{
    AcpChildRequest, AcpChildRuntime, ActivitySink, AgentInputQueue, AgentLoop, AgentLoopConfig,
    AgentLoopOutput, BoxTaskFuture, CancellationToken, CountingJournalStorage,
    ForwardingActivitySink, MessagePriority, RuntimeError, SpawnConfig, SupervisorMessage,
    SupervisorPayload,
};

use child_environment::{ChildEnvironmentSpec, ChildSpawnToolSpec, build_child_environment};
#[cfg(test)]
use helpers::inherit_memory_when_override_unset;
use helpers::{normalize_spawn_path_scope, run_spawn_after_hook, run_spawn_before_hook};
#[cfg(test)]
use proc_runtime::child_proc_runtime;
use proc_runtime::{ChildProcRuntime, ChildProcSpec, child_proc_runtime_with_budget};
use provider_adapter::build_provider;
