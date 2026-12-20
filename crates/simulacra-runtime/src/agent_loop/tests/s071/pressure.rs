use super::*;
use simulacra_context::SlidingWindowStrategy;

#[derive(Default)]
struct Window(Arc<Mutex<Vec<u64>>>);

impl ContextStrategy for Window {
    fn compact(&self, messages: &[Message], limit: u64) -> Vec<Message> {
        self.0.lock().unwrap().push(limit);
        SlidingWindowStrategy::new().compact(messages, limit)
    }
}

#[tokio::test]
async fn earlier_usage_alone_shortens_a_previously_fitting_observation() {
    let observation = json!({"result":" word".repeat(500)});
    let mut flags = Vec::new();
    for (charge, remaining) in [(30, 1024), (1000, 200)] {
        let mut first = tool_call_response("mcp_call", json!({"key":"a"}));
        first.token_usage.input_tokens = charge - first.token_usage.output_tokens;
        let limits = Arc::default();
        let mut tools = ToolRegistry::new();
        tools
            .register(Box::new(SecretResultMetaTool {
                calls: Arc::default(),
                result: observation.clone(),
            }))
            .unwrap();
        let run = Scenario {
            responses: vec![first, text_response("done")],
            tools,
            strategy: Box::new(Window(Arc::clone(&limits))),
            config: AgentLoopConfig {
                context_token_limit: Some(1024),
                ..default_config()
            },
            budget: ResourceBudget {
                max_tokens: 1200,
                ..default_budget()
            },
            ..Scenario::default()
        }
        .run()
        .await;
        assert_eq!(run.output.exit_reason, ExitReason::Complete);
        assert_eq!(*limits.lock().unwrap(), [1024, remaining]);
        let history = &run.output.messages[..4];
        assert_eq!(history[3].content, observation.to_string());
        assert_eq!(
            json!(SlidingWindowStrategy::new().compact(history, 1024)),
            json!(history)
        );
        let sent = &run.requests[1];
        assert_eq!(sent.len(), 4);
        assert_eq!(json!(sent[..3]), json!(history[..3]));
        assert_eq!(sent[3].role, Role::Tool);
        assert_eq!(sent[3].tool_call_id, history[3].tool_call_id);
        if remaining == 1024 {
            assert_eq!(sent[3].content, history[3].content);
        } else {
            assert!(!sent[3].content.is_empty());
            assert!(sent[3].content.len() < history[3].content.len());
        }
        flags.push(run.flags());
    }
    assert_eq!(json!(flags), json!([[true, true], [true, false]]));
}
