//! Tool registry and generic tool-call hook orchestration.

use std::sync::Arc;

use serde_json::Value;
use simulacra_hooks::pipeline::HookPipeline;
use simulacra_hooks::verdict::Operation;
use simulacra_types::{
    CapabilityToken, TOOL_PREVIEW_MAX_CHARS, Tool, ToolDefinition, ToolError, ToolOutput,
    truncate_chars,
};
use tracing::Instrument;

/// Model/provider exposure level for a registered tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExposure {
    Direct,
    Hidden,
    Deferred,
}

/// Registry-owned tool metadata that providers do not need to receive.
#[derive(Debug, Clone)]
pub struct ToolMetadata {
    pub exposure: ToolExposure,
    pub output_schema: Option<Value>,
    pub supports_parallel_tool_calls: bool,
    pub waits_for_runtime_cancellation: bool,
}

/// A host's change to the definition the model is shown for one tool.
pub type DefinitionAmendment = Arc<dyn Fn(&mut ToolDefinition) + Send + Sync>;

struct RegisteredTool {
    tool: Box<dyn Tool>,
    exposure: ToolExposure,
    amendment: Option<DefinitionAmendment>,
}

impl RegisteredTool {
    /// The tool's own name. Lookups use it so an amendment never renames a
    /// tool and never runs outside an advertisement.
    fn name(&self) -> String {
        self.tool.definition().name
    }

    /// The definition handed out to the model, amended if the host asked.
    fn definition(&self) -> ToolDefinition {
        let mut definition = self.tool.definition();
        if let Some(amend) = &self.amendment {
            let name = definition.name.clone();
            amend(&mut definition);
            definition.name = name;
        }
        definition
    }

    fn metadata(&self) -> ToolMetadata {
        ToolMetadata {
            exposure: self.exposure,
            output_schema: self.tool.output_schema(),
            supports_parallel_tool_calls: self.tool.supports_parallel_tool_calls(),
            waits_for_runtime_cancellation: self.tool.waits_for_runtime_cancellation(),
        }
    }
}

fn tool_message_event_payload(output: &ToolOutput) -> (String, usize, bool) {
    let full = output.log_preview.clone();
    let full_len = output.content.chars().count();
    let content_was_truncated = output.content.chars().count() > TOOL_PREVIEW_MAX_CHARS;
    let (message, preview_was_truncated) = truncate_chars(&full, TOOL_PREVIEW_MAX_CHARS);
    let truncated = content_was_truncated || preview_was_truncated;
    (message, full_len, truncated)
}

fn emit_tool_result_event(name: &str, output: &ToolOutput) {
    let (result_message, result_len, truncated) = if name == "mcp_call" {
        (
            "[REDACTED]".to_string(),
            output.content.chars().count(),
            false,
        )
    } else {
        tool_message_event_payload(output)
    };
    tracing::info!(
        gen_ai.tool.name = name,
        gen_ai.tool.message = result_message,
        gen_ai.tool.result_length = result_len,
        gen_ai.tool.message_truncated = truncated,
        "tool result"
    );
}

fn emit_tool_error_event(name: &str, err: &ToolError) {
    tracing::error!(
        gen_ai.tool.name = name,
        error = %err,
        "tool error"
    );
}

/// Registry holding available tools.
///
/// Provides lookup by name and capability-checked invocation.
pub struct ToolRegistry {
    tools: Vec<RegisteredTool>,
    pipeline: Option<Arc<HookPipeline>>,
}

impl ToolRegistry {
    /// Create an empty tool registry.
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            pipeline: None,
        }
    }

    /// Set the governance hook pipeline for tool call interception.
    pub fn set_pipeline(&mut self, pipeline: Arc<HookPipeline>) {
        self.pipeline = Some(pipeline);
    }

    /// Register a directly exposed tool, returning an error for duplicate names.
    pub fn register(&mut self, tool: Box<dyn Tool>) -> Result<(), ToolError> {
        self.try_register(tool)
    }

    /// Register a directly exposed tool, returning an error for duplicate names.
    pub fn try_register(&mut self, tool: Box<dyn Tool>) -> Result<(), ToolError> {
        self.try_register_with_exposure(tool, ToolExposure::Direct)
    }

    /// Register a tool with explicit exposure metadata.
    pub fn try_register_with_exposure(
        &mut self,
        tool: Box<dyn Tool>,
        exposure: ToolExposure,
    ) -> Result<(), ToolError> {
        let name = tool.definition().name;
        if self
            .tools
            .iter()
            .any(|registered| registered.name() == name)
        {
            return Err(ToolError::ExecutionFailed(format!(
                "duplicate tool registration: {name}"
            )));
        }
        self.tools.push(RegisteredTool {
            tool,
            exposure,
            amendment: None,
        });
        Ok(())
    }

    /// Register a hidden dispatch-only tool.
    pub fn try_register_hidden(&mut self, tool: Box<dyn Tool>) -> Result<(), ToolError> {
        self.try_register_with_exposure(tool, ToolExposure::Hidden)
    }

    /// Register a deferred tool that is discoverable but not initially exposed.
    pub fn try_register_deferred(&mut self, tool: Box<dyn Tool>) -> Result<(), ToolError> {
        self.try_register_with_exposure(tool, ToolExposure::Deferred)
    }

    /// Change the definition the model is shown for the tool named `name`,
    /// replacing any earlier amendment. The amendment cannot rename the tool,
    /// and it changes nothing about how the tool is called: arguments the
    /// amended schema advertises but the tool does not take need a
    /// `tool_call` before-hook to translate them. A panic in the amendment
    /// is not caught; it reaches whoever asked for the definitions.
    pub fn amend_definition(
        &mut self,
        name: &str,
        amend: DefinitionAmendment,
    ) -> Result<(), ToolError> {
        let registered = self
            .tools
            .iter_mut()
            .find(|registered| registered.name() == name)
            .ok_or_else(|| ToolError::ExecutionFailed(format!("unknown tool: {name}")))?;
        registered.amendment = Some(amend);
        Ok(())
    }

    /// Return definitions for directly exposed tools.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .iter()
            .filter(|registered| registered.exposure == ToolExposure::Direct)
            .map(RegisteredTool::definition)
            .collect()
    }

    /// Return definitions for directly exposed tools advertised to `capability`.
    ///
    /// This derives an immutable advertisement view only; it does not enforce
    /// authorization or mutate registry exposure. Execution-time checks in the
    /// Golden Rule host chain remain authoritative. For an honest view, callers
    /// must supply a token with the same effective capabilities as the token
    /// enforced by the tool's execution host or cell. A mismatch can under- or
    /// over-advertise tools but cannot bypass execution-time enforcement.
    pub fn definitions_for(&self, capability: &CapabilityToken) -> Vec<ToolDefinition> {
        self.tools
            .iter()
            .filter(|registered| registered.exposure == ToolExposure::Direct)
            .filter(|registered| registered.tool.advertised_to(capability))
            .map(RegisteredTool::definition)
            .collect()
    }

    /// Return registry metadata for a tool.
    pub fn metadata(&self, name: &str) -> Option<ToolMetadata> {
        self.tools
            .iter()
            .find(|registered| registered.name() == name)
            .map(RegisteredTool::metadata)
    }

    /// Search deferred tools by simple case-insensitive name/description match.
    pub fn search_deferred(&self, query: &str) -> Vec<ToolDefinition> {
        let query = query.to_ascii_lowercase();
        self.tools
            .iter()
            .filter(|registered| registered.exposure == ToolExposure::Deferred)
            .filter_map(|registered| {
                let definition = registered.definition();
                let haystack = format!(
                    "{}\n{}",
                    definition.name.to_ascii_lowercase(),
                    definition.description.to_ascii_lowercase()
                );
                if query.is_empty() || haystack.contains(&query) {
                    Some(definition)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Search deferred tools advertised to `capability`.
    ///
    /// Like [`Self::definitions_for`], this is a derived advertisement view,
    /// not an execution-time authorization check. Its token-alignment contract
    /// is the same as [`Self::definitions_for`].
    pub fn search_deferred_for(
        &self,
        query: &str,
        capability: &CapabilityToken,
    ) -> Vec<ToolDefinition> {
        let query = query.to_ascii_lowercase();
        self.tools
            .iter()
            .filter(|registered| registered.exposure == ToolExposure::Deferred)
            .filter(|registered| registered.tool.advertised_to(capability))
            .filter_map(|registered| {
                let definition = registered.definition();
                let haystack = format!(
                    "{}\n{}",
                    definition.name.to_ascii_lowercase(),
                    definition.description.to_ascii_lowercase()
                );
                if query.is_empty() || haystack.contains(&query) {
                    Some(definition)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Look up a tool by name, check capabilities, and call it.
    ///
    /// Creates an OTel span with `gen_ai.tool.name` and emits result/error events.
    /// When a governance hook pipeline is set, tool calls are wrapped with
    /// before/after hooks that can modify arguments/results or deny/kill.
    pub fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: serde_json::Value,
        capability: &'a CapabilityToken,
    ) -> impl std::future::Future<Output = Result<serde_json::Value, ToolError>> + 'a {
        self.call_raw(name, arguments, capability)
    }

    /// Call a tool and return the typed output contract.
    pub async fn call_output(
        &self,
        name: &str,
        arguments: serde_json::Value,
        capability: &CapabilityToken,
    ) -> Result<ToolOutput, ToolError> {
        let raw = self.call_raw(name, arguments, capability).await?;
        let tool = self
            .tools
            .iter()
            .find(|registered| registered.name() == name)
            .ok_or_else(|| ToolError::ExecutionFailed(format!("unknown tool: {name}")))?;
        Ok(tool.tool.output_from_value(raw))
    }

    fn call_raw<'a>(
        &'a self,
        name: &'a str,
        arguments: serde_json::Value,
        capability: &'a CapabilityToken,
    ) -> impl std::future::Future<Output = Result<serde_json::Value, ToolError>> + 'a {
        // Create the span eagerly (before the future is polled) so it is
        // registered with whatever subscriber is active at construction time.
        let span = tracing::info_span!("tool_invoke", gen_ai.tool.name = name);

        async move {
            let tool = match self
                .tools
                .iter()
                .find(|registered| registered.name() == name)
            {
                Some(tool) => tool,
                None => {
                    let err = ToolError::ExecutionFailed(format!("unknown tool: {name}"));
                    emit_tool_error_event(name, &err);
                    return Err(err);
                }
            };

            // Tools that own their own hook lifecycle (e.g. memory tools that
            // translate deny verdicts into graceful payload shapes) opt out of
            // the generic before/after wrapping so hooks do not fire twice.
            let tool_owns_hooks = tool.tool.handles_own_hooks();

            let effective_args = if let Some(ref pipeline) = self.pipeline
                && !tool_owns_hooks
            {
                let before_ctx = tool.tool.hook_input_payload(name, &arguments).to_string();
                match pipeline
                    .run_before_async_attributed(Operation::ToolCall, &before_ctx)
                    .await
                {
                    Ok((verdict, modified_ctx, hook)) => match verdict {
                        simulacra_hooks::Verdict::Continue(_) if modified_ctx == before_ctx => {
                            arguments
                        }
                        simulacra_hooks::Verdict::Continue(_) => {
                            if let Ok(parsed) = serde_json::from_str::<Value>(&modified_ctx) {
                                tool.tool.arguments_from_hook_input(arguments, &parsed)
                            } else {
                                arguments
                            }
                        }
                        simulacra_hooks::Verdict::Deny(reason) => {
                            let err = ToolError::ExecutionFailed(reason);
                            tracing::error!(
                                gen_ai.tool.name = name,
                                simulacra.hook.name = hook.as_deref().unwrap_or_default(),
                                error = %err,
                                "hook denied tool call"
                            );
                            return Err(err);
                        }
                        simulacra_hooks::Verdict::Kill(_) => {
                            unreachable!("Kill is returned as Err from the before chain")
                        }
                    },
                    Err(e) => {
                        let err = ToolError::ExecutionFailed(format!("hook error: {e}"));
                        emit_tool_error_event(name, &err);
                        return Err(err);
                    }
                }
            } else {
                arguments
            };

            let mut result = tool.tool.call(effective_args.clone(), capability).await;

            if let Some(ref pipeline) = self.pipeline
                && !tool_owns_hooks
            {
                let after_ctx = match &result {
                    Ok(value) => tool.tool.hook_output_payload(name, &effective_args, value),
                    Err(err) => serde_json::json!({
                        "tool": name,
                        "arguments": effective_args,
                        "error": err,
                    }),
                }
                .to_string();
                result = match pipeline
                    .run_after_async(Operation::ToolCall, &after_ctx)
                    .await
                {
                    Ok((_verdict, modified_ctx)) if modified_ctx == after_ctx => result,
                    Ok((_verdict, modified_ctx)) => {
                        match (serde_json::from_str::<Value>(&modified_ctx), result) {
                            (Ok(parsed), Ok(value)) => {
                                Ok(tool.tool.result_from_hook_output(value, &parsed))
                            }
                            (Ok(parsed), Err(err)) => Err(parsed
                                .get("error")
                                .and_then(|amended| serde_json::from_value(amended.clone()).ok())
                                .unwrap_or(err)),
                            (Err(_), result) => result,
                        }
                    }
                    Err(e) => Err(ToolError::ExecutionFailed(format!("hook error: {e}"))),
                };
            }

            match &result {
                Ok(value) => {
                    emit_tool_result_event(name, &tool.tool.output_from_value(value.clone()))
                }
                Err(err) => emit_tool_error_event(name, err),
            }
            result
        }
        .instrument(span)
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}
