use std::future::Future;
use std::pin::Pin;

pub mod error;
pub mod js;
pub mod pipeline;
pub mod verdict;

pub use error::HookError;
pub use pipeline::HookPipeline;
pub use verdict::{Operation, Phase, Verdict};

/// A hook module that can intercept operations.
pub trait HookModule: Send + Sync {
    /// The name of this hook (used for attribution in errors and logging).
    fn name(&self) -> &str;

    /// Invoke the hook for a given phase, operation, and context JSON.
    fn invoke(
        &self,
        phase: Phase,
        operation: Operation,
        context: &str,
    ) -> Result<Verdict, HookError>;

    /// Observe verified token usage from a rejected model reply. This
    /// notification carries only request identity and counts. It cannot
    /// change the outcome of the call.
    fn observe_rejected_usage(
        &self,
        _agent_id: &str,
        _request_model: &str,
        _request_provider: Option<&'static str>,
        _usage: &simulacra_types::TokenUsage,
    ) {
    }

    /// Invoke the hook where the caller can wait for it: the `tool_call`
    /// chains a `ToolRegistry` runs. A hook that has to read or write
    /// something before it can answer overrides this; it still answers
    /// through [`Self::invoke`] everywhere else.
    fn invoke_async<'a>(
        &'a self,
        phase: Phase,
        operation: Operation,
        context: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Verdict, HookError>> + Send + 'a>> {
        Box::pin(std::future::ready(self.invoke(phase, operation, context)))
    }
}
