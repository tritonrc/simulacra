use std::future::Future;
use std::pin::Pin;

use super::*;

pub type ChildCellConfigurator = Arc<dyn Fn(&mut simulacra_sandbox::AgentCell) + Send + Sync>;

pub type ChildToolRegistrar = Arc<
    dyn Fn(
            &mut simulacra_tool::ToolRegistry,
            Arc<simulacra_sandbox::AgentCell>,
        ) -> Result<(), simulacra_types::ToolError>
        + Send
        + Sync,
>;

/// What a host gives one native child: the filesystem it sees and how its
/// `file_read` presents. Asked once per spawn, inside the spawned task, so the
/// host can open per-child state with the child's id.
pub struct ChildFsEnvironment {
    pub vfs: Arc<dyn VirtualFs>,
    pub file_presenter: Option<Arc<dyn simulacra_tool::FilePresenter>>,
    /// The skills this child may discover, in place of its placement's
    /// `skills`. `None` keeps the placement's list; an empty list offers none.
    /// The child's capability still filters the list (`skill_patterns`), and a
    /// listed name missing from `/skills` still fails the spawn. A host whose
    /// skill shelf changes after the factory was built answers with the shelf
    /// current at this spawn, read together with the `/skills` tree in `vfs`.
    /// ACP children never ask the provider, so this is native-only. Existing
    /// constructors keep today's behaviour with `skills: None`.
    pub skills: Option<Vec<String>>,
    /// Files the host adds to this child's `/proc`. A name `/proc` already
    /// uses fails the spawn.
    pub proc_files: HostProcFiles,
}

pub type ChildEnvironmentProvider = Arc<
    dyn Fn(
            &SpawnConfig,
        )
            -> Pin<Box<dyn Future<Output = Result<ChildFsEnvironment, RuntimeError>> + Send>>
        + Send
        + Sync,
>;

/// Creates a fresh provider for each spawned child agent.
///
/// The factory receives each child's spawn config, provider kind and placement
/// model. Hosts using [`ProviderKind::Configured`] must supply this factory and
/// select a provider for each placement. Built-in kinds can omit the factory
/// to use the runtime's normal provider adapter.
pub type ChildProviderFactory = Arc<
    dyn Fn(&SpawnConfig, &ProviderKind, &str) -> Result<Box<dyn Provider>, RuntimeError>
        + Send
        + Sync,
>;

// ---------------------------------------------------------------------------
// ProviderKind
// ---------------------------------------------------------------------------

/// Which LLM provider backend to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAI,
    Ollama,
    /// The host selects a native provider through its `ChildProviderFactory`.
    Configured,
}

// ---------------------------------------------------------------------------
// NoopContextStrategy
// ---------------------------------------------------------------------------

/// A context strategy that performs no compaction — returns messages as-is.
pub struct NoopContextStrategy;

impl ContextStrategy for NoopContextStrategy {
    fn compact(&self, messages: &[Message], _token_limit: u64) -> Vec<Message> {
        messages.to_vec()
    }
}
