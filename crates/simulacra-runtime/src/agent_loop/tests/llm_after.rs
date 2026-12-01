async fn record_llm_after_context(
    config: AgentLoopConfig,
    response: ProviderResponse,
    tools: ToolRegistry,
) -> serde_json::Value {
    let after_context = Arc::new(Mutex::new(None));
    let mut pipeline = simulacra_hooks::HookPipeline::new();
    pipeline.add(
        simulacra_hooks::Operation::Llm,
        Arc::new(RecordingLlmAfterHook {
            after_context: Arc::clone(&after_context),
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

    after_context
        .lock()
        .expect("after-context lock should not be poisoned")
        .take()
        .expect("LLM after hook should receive a context")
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
