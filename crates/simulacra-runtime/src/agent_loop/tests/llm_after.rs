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

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(Box::new(CountingHitlTool {
            calls: Arc::clone(&tool_calls),
        }))
        .expect("counting tool registration should succeed");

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
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 0);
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
    assert!(
        collect_token_texts(&events).is_empty(),
        "a cancelled reply must not emit its text as tokens"
    );
    let entries = journal
        .read_all(&agent_id)
        .expect("journal should be readable");
    assert!(entries
        .iter()
        .all(|entry| !matches!(entry.entry, JournalEntryKind::LlmResponse { .. })));

    std::mem::take(&mut *after_contexts.lock().unwrap())
}

#[tokio::test]
async fn llm_after_sees_a_complete_reply_whose_stream_signalled_cancellation() {
    let mut reply = tool_call_response("counting_hitl", serde_json::json!({}));
    reply.message.content = "reply text the cancelled turn discards".into();
    let provider = StreamingFakeProvider::new(s059_cached_response(reply, 20, 10, 7, 3), vec![]);

    let contexts = run_stream_that_signals_cancellation(provider).await;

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

    let contexts = run_stream_that_signals_cancellation(provider).await;

    assert!(
        contexts.is_empty(),
        "a stream that never returned has no reply for the llm after-hook: {contexts:?}"
    );
}
