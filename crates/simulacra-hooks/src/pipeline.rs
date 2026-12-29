use std::collections::HashMap;
use std::sync::Arc;

use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use tracing::warn;

use crate::HookModule;
use crate::error::HookError;
use crate::verdict::{Operation, Phase, Verdict};

/// Lazily-initialized OTel meter instruments for the hook pipeline.
struct HookMeters {
    invocations: Counter<u64>,
    denials: Counter<u64>,
    timeouts: Counter<u64>,
}

impl HookMeters {
    fn get() -> &'static Self {
        use std::sync::OnceLock;
        static METERS: OnceLock<HookMeters> = OnceLock::new();
        METERS.get_or_init(|| {
            let meter = opentelemetry::global::meter("simulacra-hooks");
            HookMeters {
                invocations: meter
                    .u64_counter("simulacra.hooks.invocations")
                    .with_description("Total hook invocations")
                    .build(),
                denials: meter
                    .u64_counter("simulacra.hooks.denials")
                    .with_description("Total hook denials")
                    .build(),
                timeouts: meter
                    .u64_counter("simulacra.hooks.timeouts")
                    .with_description("Total hook timeouts")
                    .build(),
            }
        })
    }
}

/// An ordered chain of hooks for a single operation type.
pub struct HookChain {
    hooks: Vec<Arc<dyn HookModule>>,
}

impl HookChain {
    fn new() -> Self {
        Self { hooks: Vec::new() }
    }

    fn add(&mut self, hook: Arc<dyn HookModule>) {
        self.hooks.push(hook);
    }
}

/// Routes operations to their hook chains and executes them.
pub struct HookPipeline {
    chains: HashMap<Operation, HookChain>,
}

impl HookPipeline {
    /// Create an empty pipeline with no hooks.
    pub fn new() -> Self {
        Self {
            chains: HashMap::new(),
        }
    }

    /// Add a hook to the chain for the given operation.
    pub fn add(&mut self, operation: Operation, hook: Arc<dyn HookModule>) {
        self.chains
            .entry(operation)
            .or_insert_with(HookChain::new)
            .add(hook);
    }

    /// Return hook names registered for the given operation, in execution order.
    pub fn hook_names(&self, operation: Operation) -> Vec<String> {
        self.chains
            .get(&operation)
            .map(|c| c.hooks.iter().map(|h| h.name().to_string()).collect())
            .unwrap_or_default()
    }

    /// Notify LLM observers in registration order without running the after phase.
    pub fn observe_rejected_usage(
        &self,
        agent_id: &str,
        request_model: &str,
        request_provider: Option<&'static str>,
        usage: &simulacra_types::TokenUsage,
    ) {
        for hook in self.hooks(Operation::Llm) {
            hook.observe_rejected_usage(agent_id, request_model, request_provider, usage);
        }
    }

    /// Run before-phase hooks in config order (first-deny-wins).
    ///
    /// Returns the final verdict and the (possibly modified) context.
    /// Modifications chain: each hook sees the output of the previous hook.
    pub fn run_before(
        &self,
        operation: Operation,
        context: &str,
    ) -> Result<(Verdict, String), HookError> {
        self.run_before_attributed(operation, context)
            .map(|(verdict, context, _hook_name)| (verdict, context))
    }

    /// Run before-phase hooks while preserving the identity of the hook that
    /// produced a terminal verdict. Callers that journal policy decisions must
    /// use this form rather than guessing a hook name from the operation.
    pub fn run_before_attributed(
        &self,
        operation: Operation,
        context: &str,
    ) -> Result<(Verdict, String, Option<String>), HookError> {
        // Bound before the chain is looked up, in every runner, so a host's
        // meter provider is captured on the first run even of an empty chain.
        let meters = HookMeters::get();
        let mut current_context = context.to_string();
        for hook in self.hooks(operation) {
            count(&meters.invocations, hook.name(), Phase::Before, operation);
            let answer = hook.invoke(Phase::Before, operation, &current_context);
            if let Some(deny) = before_step(hook.as_ref(), operation, answer, &mut current_context)?
            {
                return Ok((deny, current_context, Some(hook.name().to_string())));
            }
        }
        Ok((Verdict::continue_unchanged(), current_context, None))
    }

    /// [`Self::run_before_attributed`], awaiting each hook's
    /// [`HookModule::invoke_async`].
    pub async fn run_before_async_attributed(
        &self,
        operation: Operation,
        context: &str,
    ) -> Result<(Verdict, String, Option<String>), HookError> {
        let meters = HookMeters::get();
        let mut current_context = context.to_string();
        for hook in self.hooks(operation) {
            count(&meters.invocations, hook.name(), Phase::Before, operation);
            let answer = hook
                .invoke_async(Phase::Before, operation, &current_context)
                .await;
            if let Some(deny) = before_step(hook.as_ref(), operation, answer, &mut current_context)?
            {
                return Ok((deny, current_context, Some(hook.name().to_string())));
            }
        }
        Ok((Verdict::continue_unchanged(), current_context, None))
    }

    /// Run after-phase hooks in reverse order (onion model).
    ///
    /// Deny in after-phase is logged as a warning but treated as Continue.
    /// Kill in after-phase is still enforced.
    pub fn run_after(
        &self,
        operation: Operation,
        context: &str,
    ) -> Result<(Verdict, String), HookError> {
        self.run_after_observed(operation, context, |_, _| {})
    }

    /// As in [`Self::run_after`], reporting each modified Continue context
    /// and its issuing hook before the next hook can replace it.
    pub fn run_after_observed(
        &self,
        operation: Operation,
        context: &str,
        mut observe: impl FnMut(&str, &str),
    ) -> Result<(Verdict, String), HookError> {
        let meters = HookMeters::get();
        let mut current_context = context.to_string();
        for hook in self.hooks(operation).iter().rev() {
            count(&meters.invocations, hook.name(), Phase::After, operation);
            let answer = hook.invoke(Phase::After, operation, &current_context);
            if let Ok(Verdict::Continue(Some(modified))) = &answer {
                observe(hook.name(), modified);
            }
            after_step(hook.as_ref(), operation, answer, &mut current_context)?;
        }
        Ok((Verdict::continue_unchanged(), current_context))
    }

    /// [`Self::run_after`], awaiting each hook's [`HookModule::invoke_async`].
    pub async fn run_after_async(
        &self,
        operation: Operation,
        context: &str,
    ) -> Result<(Verdict, String), HookError> {
        let meters = HookMeters::get();
        let mut current_context = context.to_string();
        for hook in self.hooks(operation).iter().rev() {
            count(&meters.invocations, hook.name(), Phase::After, operation);
            let answer = hook
                .invoke_async(Phase::After, operation, &current_context)
                .await;
            after_step(hook.as_ref(), operation, answer, &mut current_context)?;
        }
        Ok((Verdict::continue_unchanged(), current_context))
    }

    fn hooks(&self, operation: Operation) -> &[Arc<dyn HookModule>] {
        self.chains
            .get(&operation)
            .map(|chain| chain.hooks.as_slice())
            .unwrap_or_default()
    }
}

fn count(counter: &Counter<u64>, hook: &str, phase: Phase, operation: Operation) {
    let phase = match phase {
        Phase::Before => "before",
        Phase::After => "after",
    };
    counter.add(
        1,
        &[
            KeyValue::new("hook", hook.to_string()),
            KeyValue::new("phase", phase),
            KeyValue::new("operation", operation.to_string()),
        ],
    );
}

/// What one before-hook's answer does to the chain: `Some(deny)` ends it,
/// `None` goes on to the next hook with `context` as that hook left it.
fn before_step(
    hook: &dyn HookModule,
    operation: Operation,
    answer: Result<Verdict, HookError>,
    context: &mut String,
) -> Result<Option<Verdict>, HookError> {
    let meters = HookMeters::get();
    match answer {
        Ok(Verdict::Continue(None)) => Ok(None),
        Ok(Verdict::Continue(Some(modified))) => {
            *context = modified;
            Ok(None)
        }
        Ok(Verdict::Deny(reason)) => {
            count(&meters.denials, hook.name(), Phase::Before, operation);
            Ok(Some(Verdict::Deny(reason)))
        }
        Ok(Verdict::Kill(reason)) => Err(HookError::Killed {
            hook: hook.name().to_string(),
            reason,
        }),
        Err(HookError::Timeout {
            hook: reported_hook,
            timeout_ms,
        }) => {
            count(&meters.timeouts, &reported_hook, Phase::Before, operation);
            // Denying a stop buys more model calls, so a stop hook
            // that cannot answer does not hold the agent.
            if operation == Operation::Stop {
                warn!(
                    hook = hook.name(),
                    timeout_ms = timeout_ms,
                    "Timeout in a stop hook, going on to the next one"
                );
                return Ok(None);
            }
            count(&meters.denials, hook.name(), Phase::Before, operation);
            Ok(Some(Verdict::Deny(format!(
                "hook timeout after {timeout_ms}ms (fail closed)"
            ))))
        }
        Err(e) => Err(e),
    }
}

/// What one after-hook's answer does to the chain. Only a kill (or a hook
/// error other than a timeout) ends it; the operation has already run.
fn after_step(
    hook: &dyn HookModule,
    operation: Operation,
    answer: Result<Verdict, HookError>,
    context: &mut String,
) -> Result<(), HookError> {
    let meters = HookMeters::get();
    match answer {
        Ok(Verdict::Continue(None)) => Ok(()),
        Ok(Verdict::Continue(Some(modified))) => {
            *context = modified;
            Ok(())
        }
        Ok(Verdict::Deny(reason)) => {
            count(&meters.denials, hook.name(), Phase::After, operation);
            warn!(
                hook = hook.name(),
                reason = reason,
                "Deny verdict in after-phase is not enforced, treating as Continue"
            );
            Ok(())
        }
        Ok(Verdict::Kill(reason)) => Err(HookError::Killed {
            hook: hook.name().to_string(),
            reason,
        }),
        Err(HookError::Timeout { hook, timeout_ms }) => {
            count(&meters.timeouts, &hook, Phase::After, operation);
            // After-phase timeout: log warning but treat as Continue (fail open)
            // since the operation already executed.
            warn!(
                hook = hook,
                timeout_ms = timeout_ms,
                "Timeout in after-phase, treating as Continue"
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

impl Default for HookPipeline {
    fn default() -> Self {
        Self::new()
    }
}
