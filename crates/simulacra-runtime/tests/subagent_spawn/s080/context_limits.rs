use super::*;

#[derive(Clone, Default)]
struct CapturedLimits(Arc<Mutex<Vec<u64>>>);

impl ContextStrategy for CapturedLimits {
    fn compact(&self, messages: &[Message], limit: u64) -> Vec<Message> {
        self.0.lock().unwrap().push(limit);
        messages.to_vec()
    }
}

#[tokio::test]
async fn embedded_loop_uses_selected_limits_and_attributes_only_live_replies() {
    const AGENT: &str = "embedded-test";
    const MODEL: &str = "claude-sonnet-5";
    const TASK: &str = "anthropic is user input";
    for (profiled, target, explicit, max_tokens, used_tokens, expected) in [
        (true, Some(32_000), Some(12_000), 0, 0, 12_000),
        // Keep the 400,000-token legacy Claude target with a 160,000-token gateway profile.
        (true, Some(160_000), Some(400_000), 0, 0, 400_000),
        (true, Some(32_000), None, 0, 0, 32_000),
        (true, Some(32_000), None, 60_000, 55_000, 5_000),
        (true, None, None, 0, 0, 128_000),
        (false, None, None, 0, 0, 400_000),
    ] {
        let profile = profiled.then_some(ProviderProfile {
            provider_name: "openai_gateway",
            context_token_limit: target,
            image_tokens: None,
            max_output_tokens: None,
        });
        let mut reply = child_env_assistant("gemini", vec![], FinishReason::EndTurn);
        reply.token_usage = TokenUsage {
            input_tokens: 23,
            output_tokens: 7,
            cache_read_input_tokens: 11,
            cache_write_input_tokens: 3,
        };
        let seen = ChildEnvRequests::default();
        let limits = CapturedLimits::default();
        let after = Arc::new(AfterContexts::default());
        let mut budget = child_budget(max_tokens, 4, 1);
        budget.used_tokens = used_tokens;
        let mut agent = AgentLoop::new(
            AgentLoopConfig {
                agent_id: AgentId(AGENT.into()),
                system_prompt: "test instructions".into(),
                model: MODEL.into(),
                max_turns: 4,
                capability: CapabilityToken::default(),
                context_token_limit: explicit,
            },
            Box::new(ProfiledScript::new(profile, vec![reply], seen.clone())),
            ToolRegistry::new(),
            Box::new(limits.clone()),
            Arc::new(InMemoryJournalStorage::new()),
            budget,
            None,
            Some(after.pipeline()),
        );
        let recorded = child_env_assistant("recorded reply", vec![], FinishReason::EndTurn);
        agent.set_replay_journal(
            [
                JournalEntryKind::TurnStart,
                JournalEntryKind::LlmRequest {
                    model: MODEL.into(),
                    message_count: 2,
                },
                JournalEntryKind::LlmResponse {
                    model: recorded.model,
                    token_usage: recorded.token_usage,
                    finish_reason: "EndTurn".into(),
                    assistant_message: Some(recorded.message),
                },
            ]
            .into_iter()
            .map(|entry| replay_entry(AGENT, entry))
            .collect(),
        );
        agent.run(TASK).await.unwrap();
        assert!(seen.lock().unwrap().is_empty());
        agent.run(TASK).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(*limits.0.lock().unwrap(), [expected, expected]);

        let mut payload = json!({
            "agent_id": AGENT,
            "request_complete": true,
            "request_model": MODEL,
            "model": "child-model",
            "content": "gemini",
            "tool_calls": [],
            "finish_reason": "end_turn",
            "usage": {"input_tokens":23, "output_tokens":7,
                      "cache_read_input_tokens":11, "cache_write_input_tokens":3}
        });
        let mut replayed = payload.clone();
        replayed["request_complete"] = json!(false);
        replayed["content"] = json!("recorded reply");
        replayed["usage"] = json!(TokenUsage::default());
        if profiled {
            payload["request_provider"] = json!("openai_gateway");
        }
        assert_eq!(*after.0.lock().unwrap(), [replayed, payload]);
    }
}
