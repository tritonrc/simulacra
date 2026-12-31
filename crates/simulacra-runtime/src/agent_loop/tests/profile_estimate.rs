use super::*;
use simulacra_context::estimate_context;
use simulacra_types::ProviderProfile;

struct Script(Option<ProviderProfile>, FakeProvider);

impl Provider for Script {
    fn profile(&self) -> Option<ProviderProfile> {
        self.0
    }

    fn chat<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
    > {
        self.1.chat(messages, tools, budget)
    }
}

#[tokio::test]
async fn estimate_matches_a_live_profiled_turn_before_loop_and_budget_overrides() {
    const MODEL: &str = "claude-sonnet-5";
    for (profiled, target, explicit, allowance, used, expected) in [
        (true, None, None, 0, 0, 128_000),
        (true, Some(77_123), None, 0, 0, 77_123),
        (true, Some(77_123), Some(203_000), 0, 0, 203_000),
        (true, None, None, 90_000, 70_000, 20_000),
        (true, Some(77_123), Some(45_000), 50_000, 15_000, 35_000),
        (false, None, None, 0, 0, 400_000),
    ] {
        let profile = ProviderProfile {
            provider_name: "openai",
            context_token_limit: target,
            image_tokens: None,
            max_output_tokens: Some(17),
        };
        let config = AgentLoopConfig {
            model: MODEL.into(),
            context_token_limit: explicit,
            ..default_config()
        };
        let id = config.agent_id.clone();
        let journal = Arc::new(InMemoryJournalStorage::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut budget = ResourceBudget::new(allowance, 10, Decimal::ZERO, 0);
        budget.used_tokens = used;
        let provider = Script(
            profiled.then_some(profile),
            FakeProvider::new(vec![text_response("ok")]),
        );
        let mut agent = AgentLoop::new(
            config,
            Box::new(provider),
            ToolRegistry::new(),
            Box::new(LimitCapturingContext { seen: seen.clone() }),
            journal.clone(),
            budget,
            None,
            None,
        );

        let output = agent.run("go").await.expect("one turn");
        assert_eq!(output.exit_reason, ExitReason::Complete);
        assert_eq!(output.messages.len(), 3);
        let estimate = estimate_context(profile, &output.messages[..2]);
        assert_eq!(estimate.token_limit, target.unwrap_or(128_000));
        let applied = seen.lock().unwrap().clone();
        assert_eq!(applied, [expected]);
        if profiled && explicit.is_none() && allowance == 0 {
            assert_eq!(applied, [estimate.token_limit]);
        }

        let entries = journal.read_all(&id).expect("read journal");
        assert_eq!(entries.len(), 3);
        assert!(matches!(entries[0].entry, JournalEntryKind::TurnStart));
        assert!(matches!(&entries[1].entry,
            JournalEntryKind::LlmRequest { model, message_count: 2 } if model == MODEL));
        assert!(matches!(&entries[2].entry,
            JournalEntryKind::LlmResponse { token_usage, assistant_message: Some(reply), .. }
            if token_usage.total() == 15 && reply == &output.messages[2]));
    }
}
