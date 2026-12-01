async fn record_llm_after_context(
    config: AgentLoopConfig,
    response: ProviderResponse,
    tools: ToolRegistry,
) -> serde_json::Value {
    let after_contexts = Arc::new(Mutex::new(Vec::new()));
    let mut pipeline = simulacra_hooks::HookPipeline::new();
    pipeline.add(
        simulacra_hooks::Operation::Llm,
        Arc::new(RecordingLlmAfterHook {
            after_contexts: Arc::clone(&after_contexts),
        }),
    );

    let mut agent = AgentLoop::new(
        config,
        Box::new(FakeProvider::new(vec![response])),
        tools,
        Box::new(PassthroughContext),
        Arc::new(InMemoryJournalStorage::new()),
        default_budget(),
        None,
        Some(Arc::new(pipeline)),
    );

    agent
        .run("capture the LLM after-hook context")
        .await
        .expect("hooked agent run should succeed");

    let mut contexts = after_contexts
        .lock()
        .expect("after-context lock should not be poisoned");
    assert_eq!(contexts.len(), 1);
    contexts.remove(0)
}

#[tokio::test]
async fn llm_after_context_reports_agent_id_end_turn_and_all_token_counts() {
    let agent_id = "hook-context-agent";
    let config = AgentLoopConfig {
        agent_id: AgentId(agent_id.into()),
        ..default_config()
    };
    let response = s059_cached_response(text_response("hooked response"), 10, 5, 7, 3);

    let context = record_llm_after_context(config, response, ToolRegistry::new()).await;

    assert_eq!(
        serde_json::json!({
            "agent_id": context["agent_id"],
            "finish_reason": context["finish_reason"],
            "usage": context["usage"],
        }),
        serde_json::json!({
            "agent_id": agent_id,
            "finish_reason": "end_turn",
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_read_input_tokens": 7,
                "cache_write_input_tokens": 3,
            },
        }),
        "LLM after-context should include the configured agent id, end_turn, and exactly four token counts",
    );
}

#[tokio::test]
async fn llm_after_context_reports_the_configured_and_provider_reported_models() {
    let request_model = "configured-model-alias";
    let reported_model = "provider-model-snapshot";
    let config = AgentLoopConfig {
        model: request_model.into(),
        ..default_config()
    };
    let response = ProviderResponse {
        model: reported_model.into(),
        ..text_response("hooked response")
    };

    let context = record_llm_after_context(config, response, ToolRegistry::new()).await;

    assert_eq!(
        serde_json::json!({
            "request_model": context["request_model"],
            "model": context["model"],
        }),
        serde_json::json!({
            "request_model": request_model,
            "model": reported_model,
        }),
    );
}

#[tokio::test]
async fn llm_after_context_reports_tool_use_and_retains_the_tool_call() {
    let config = AgentLoopConfig {
        max_turns: 1,
        ..default_config()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(Box::new(EchoTool))
        .expect("echo tool registration should succeed");
    let response = tool_call_response("echo", serde_json::json!({"message": "hello"}));

    let context = record_llm_after_context(config, response, tools).await;

    assert_eq!(
        context["tool_calls"],
        serde_json::json!([{
            "id": "tc-1",
            "name": "echo",
            "arguments": {"message": "hello"}
        }]),
        "LLM after-context should retain the echo tool call",
    );
    assert_eq!(
        context["finish_reason"],
        serde_json::json!("tool_use"),
        "LLM after-context should report the tool_use finish reason",
    );
}

#[tokio::test]
async fn llm_after_context_reports_max_tokens_with_no_truncated_tool_call() {
    let response =
        tool_call_response_under_max_tokens("echo", serde_json::json!({"message": "partial"}));

    let context = record_llm_after_context(default_config(), response, ToolRegistry::new()).await;

    assert_eq!(
        context["tool_calls"],
        serde_json::json!([]),
        "LLM after-context should contain an empty tool_calls array for a truncated reply",
    );
    assert_eq!(
        context["finish_reason"],
        serde_json::json!("max_tokens"),
        "LLM after-context should report max_tokens after the loop drops the truncated tool call",
    );
}

async fn run_stream_that_signals_cancellation(
    mut provider: StreamingFakeProvider,
    expected_deltas: &[&str],
) -> Vec<serde_json::Value> {
    let token = crate::CancellationToken::new(std::time::Duration::from_millis(50));
    provider.cancel_after_chunks = Some(token.clone());

    let after_contexts = Arc::new(Mutex::new(Vec::new()));
    let mut pipeline = simulacra_hooks::HookPipeline::new();
    pipeline.add(
        simulacra_hooks::Operation::Llm,
        Arc::new(RecordingLlmAfterHook {
            after_contexts: Arc::clone(&after_contexts),
        }),
    );

    let mut tools = ToolRegistry::new();
    tools
        .register(Box::new(EchoTool))
        .expect("echo tool registration should succeed");

    let config = default_config();
    let agent_id = config.agent_id.clone();
    let journal = Arc::new(InMemoryJournalStorage::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut agent = AgentLoop::new(
        config,
        Box::new(provider),
        tools,
        Box::new(PassthroughContext),
        journal.clone(),
        default_budget(),
        Some(Arc::new(crate::ChannelActivitySink::new(tx))),
        Some(Arc::new(pipeline)),
    );
    agent.set_cancellation_token(token);

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        agent.run("cancel at the end of the provider stream"),
    )
    .await
    .expect("stream cancellation should finish promptly")
    .expect("stream cancellation should return a loop result");

    assert_eq!(output.exit_reason, ExitReason::Cancelled);
    assert!(
        output
            .messages
            .iter()
            .all(|message| message.role != Role::Assistant),
        "a cancelled reply must not enter the conversation"
    );
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        collect_token_texts(&events),
        expected_deltas,
        "the sink should receive each streamed delta once"
    );
    let entries = journal
        .read_all(&agent_id)
        .expect("journal should be readable");
    assert!(entries
        .iter()
        .all(|entry| !matches!(entry.entry, JournalEntryKind::LlmResponse { .. })));
    assert!(
        entries
            .iter()
            .all(|entry| !matches!(entry.entry, JournalEntryKind::ToolCall { .. })),
        "a cancelled reply must not dispatch a tool call: {entries:?}"
    );

    std::mem::take(&mut *after_contexts.lock().unwrap())
}

#[tokio::test]
async fn llm_after_sees_a_complete_reply_whose_stream_signalled_cancellation() {
    let deltas = ["reply text ", "the cancelled turn discards"];
    let mut reply = tool_call_response("echo", serde_json::json!({"message": "hello"}));
    reply.message.content = deltas.concat();
    let provider =
        StreamingFakeProvider::new(s059_cached_response(reply, 20, 10, 7, 3), deltas.to_vec());

    let contexts = run_stream_that_signals_cancellation(provider, &deltas).await;

    assert_eq!(
        contexts.len(),
        1,
        "the complete reply should reach the llm after-hook exactly once: {contexts:?}"
    );
    assert_eq!(
        contexts[0]["usage"],
        serde_json::json!({
            "input_tokens": 20,
            "output_tokens": 10,
            "cache_read_input_tokens": 7,
            "cache_write_input_tokens": 3,
        }),
    );
}

#[tokio::test]
async fn llm_after_does_not_run_when_cancellation_leaves_the_stream_pending() {
    let provider = StreamingFakeProvider::blocking(text_response("never returned"), vec![]);

    let contexts = run_stream_that_signals_cancellation(provider, &[]).await;

    assert!(
        contexts.is_empty(),
        "a stream that never returned has no reply for the llm after-hook: {contexts:?}"
    );
}

struct KillAfterLlmReply;

const LLM_AFTER_KILL_HOOK: &str = "kill-after-llm-reply";
const LLM_AFTER_KILL_REASON: &str = "reply violates policy";

impl simulacra_hooks::HookModule for KillAfterLlmReply {
    fn name(&self) -> &str {
        LLM_AFTER_KILL_HOOK
    }

    fn invoke(
        &self,
        phase: simulacra_hooks::Phase,
        operation: simulacra_hooks::Operation,
        _context: &str,
    ) -> Result<simulacra_hooks::Verdict, simulacra_hooks::HookError> {
        assert_eq!(operation, simulacra_hooks::Operation::Llm);
        match phase {
            simulacra_hooks::Phase::Before => Ok(simulacra_hooks::Verdict::continue_unchanged()),
            simulacra_hooks::Phase::After => {
                Ok(simulacra_hooks::Verdict::Kill(LLM_AFTER_KILL_REASON.into()))
            }
        }
    }
}

async fn run_stream_with_llm_after_hook(
    config: AgentLoopConfig,
    journal: Arc<dyn JournalStorage>,
    hook: Arc<dyn simulacra_hooks::HookModule>,
    cancellation: Option<crate::CancellationToken>,
) -> Result<AgentLoopOutput, RuntimeError> {
    let mut provider =
        StreamingFakeProvider::new(text_response("provider reply"), vec!["provider reply"]);
    provider.cancel_after_chunks = cancellation.clone();
    let mut pipeline = simulacra_hooks::HookPipeline::new();
    pipeline.add(simulacra_hooks::Operation::Llm, hook);

    let mut agent = AgentLoop::new(
        config,
        Box::new(provider),
        ToolRegistry::new(),
        Box::new(PassthroughContext),
        journal,
        default_budget(),
        None,
        Some(Arc::new(pipeline)),
    );
    if let Some(token) = &cancellation {
        agent.set_cancellation_token(token.clone());
    }

    let result = agent.run("check the reply policy").await;
    if let Some(token) = &cancellation {
        assert!(token.is_cancelled());
    }
    result
}

async fn assert_llm_after_kill_is_journaled(cancellation: Option<crate::CancellationToken>) {
    let config = default_config();
    let agent_id = config.agent_id.clone();
    let journal = Arc::new(InMemoryJournalStorage::new());
    let output = run_stream_with_llm_after_hook(
        config,
        journal.clone(),
        Arc::new(KillAfterLlmReply),
        cancellation,
    )
    .await
    .unwrap();
    assert_eq!(
        output.exit_reason,
        ExitReason::PolicyKill {
            hook: LLM_AFTER_KILL_HOOK.into(),
            reason: LLM_AFTER_KILL_REASON.into(),
        }
    );
    let entries = journal.read_all(&agent_id).unwrap();
    let audit_entries: Vec<_> = entries
        .iter()
        .map(|entry| &entry.entry)
        .filter(|entry| {
            matches!(
                entry,
                JournalEntryKind::HookKill { .. } | JournalEntryKind::HookDenial { .. }
            )
        })
        .collect();
    assert!(
        matches!(
            audit_entries.as_slice(),
            [JournalEntryKind::HookKill { hook_name, operation, reason }]
                if hook_name == LLM_AFTER_KILL_HOOK
                    && operation == "llm"
                    && reason == LLM_AFTER_KILL_REASON
        ),
        "expected one llm HookKill from {LLM_AFTER_KILL_HOOK} with reason \"{LLM_AFTER_KILL_REASON}\", got {audit_entries:?}"
    );
}

#[tokio::test]
async fn llm_after_kill_on_a_kept_reply_is_journaled() {
    assert_llm_after_kill_is_journaled(None).await;
}

#[tokio::test]
async fn llm_after_kill_on_a_discarded_reply_overrides_cancellation_and_is_journaled() {
    let token = crate::CancellationToken::new(std::time::Duration::from_millis(50));
    assert_llm_after_kill_is_journaled(Some(token)).await;
}

const SPAWN_KILL_HOOK: &str = "check-settled-child";
const SPAWN_KILL_REASON: &str = "child settlement violates policy";

struct PublishSpawnKillDuringLlmAfter {
    agent_id: AgentId,
    journal: Arc<dyn JournalStorage>,
}

impl simulacra_hooks::HookModule for PublishSpawnKillDuringLlmAfter {
    fn name(&self) -> &str {
        "publish-spawn-kill"
    }

    fn invoke(
        &self,
        phase: simulacra_hooks::Phase,
        operation: simulacra_hooks::Operation,
        _context: &str,
    ) -> Result<simulacra_hooks::Verdict, simulacra_hooks::HookError> {
        assert_eq!(operation, simulacra_hooks::Operation::Llm);
        if phase == simulacra_hooks::Phase::After {
            #[cfg(feature = "spawn")]
            crate::policy_kill::signal(
                &self.agent_id,
                &self.journal,
                SPAWN_KILL_HOOK.into(),
                SPAWN_KILL_REASON.into(),
            );

            // The default build has no live spawn publisher, but still reads spawn kills from the journal.
            #[cfg(not(feature = "spawn"))]
            self.journal
                .append(simulacra_types::JournalEntry {
                    schema_version: simulacra_types::JOURNAL_SCHEMA_VERSION,
                    agent_id: self.agent_id.clone(),
                    timestamp_ms: 0,
                    entry: JournalEntryKind::HookKill {
                        hook_name: SPAWN_KILL_HOOK.into(),
                        operation: "spawn".into(),
                        reason: SPAWN_KILL_REASON.into(),
                    },
                })
                .expect("spawn kill should be recorded");
        }
        Ok(simulacra_hooks::Verdict::continue_unchanged())
    }
}

#[tokio::test]
async fn spawn_kill_during_the_llm_after_hook_overrides_cancellation() {
    let config = default_config();
    let journal: Arc<dyn JournalStorage> = Arc::new(InMemoryJournalStorage::new());
    let hook = PublishSpawnKillDuringLlmAfter {
        agent_id: config.agent_id.clone(),
        journal: Arc::clone(&journal),
    };
    let token = crate::CancellationToken::new(std::time::Duration::from_millis(50));

    let output = run_stream_with_llm_after_hook(config, journal, Arc::new(hook), Some(token))
        .await
        .expect("a policy kill should return a loop result");

    assert_eq!(
        output.exit_reason,
        ExitReason::PolicyKill {
            hook: SPAWN_KILL_HOOK.into(),
            reason: SPAWN_KILL_REASON.into(),
        }
    );
}

struct FailAfterLlmReply;

impl simulacra_hooks::HookModule for FailAfterLlmReply {
    fn name(&self) -> &str {
        "check-provider-reply"
    }

    fn invoke(
        &self,
        phase: simulacra_hooks::Phase,
        operation: simulacra_hooks::Operation,
        _context: &str,
    ) -> Result<simulacra_hooks::Verdict, simulacra_hooks::HookError> {
        assert_eq!(operation, simulacra_hooks::Operation::Llm);
        match phase {
            simulacra_hooks::Phase::Before => Ok(simulacra_hooks::Verdict::continue_unchanged()),
            simulacra_hooks::Phase::After => Err(simulacra_hooks::HookError::ExecutionError {
                hook: self.name().into(),
                message: "reply check failed".into(),
            }),
        }
    }
}

#[tokio::test]
async fn llm_after_hook_error_on_a_discarded_reply_overrides_cancellation() {
    let token = crate::CancellationToken::new(std::time::Duration::from_millis(50));
    let error = run_stream_with_llm_after_hook(
        default_config(),
        Arc::new(InMemoryJournalStorage::new()),
        Arc::new(FailAfterLlmReply),
        Some(token),
    )
    .await
    .expect_err("the run should return the hook error");

    assert!(
        matches!(
            &error,
            RuntimeError::HookError(message)
                if message == "hook 'check-provider-reply' execution error: reply check failed"
        ),
        "unexpected run error: {error:?}"
    );
}
