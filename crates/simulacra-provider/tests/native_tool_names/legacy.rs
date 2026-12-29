use super::*;

#[tokio::test]
async fn legacy_adapters_send_qualified_names_verbatim() {
    use simulacra_provider::Provider;
    use support::{CannedResponse, FakeHttpClient};

    let fake = FakeHttpClient::new(CannedResponse::json(400, json!({})));
    let clients: Vec<(Box<dyn Provider>, &str, &str)> = vec![
        #[cfg(feature = "openai")]
        (
            Box::new(simulacra_provider::OpenAiProvider::with_config(
                simulacra_provider::OpenAiConfig::new(fake.base_url(), "key", "gpt-4o-mini"),
            )),
            "/tools/0/function/name",
            "/messages/1/tool_calls/0/function/name",
        ),
        #[cfg(feature = "anthropic")]
        (
            Box::new(
                simulacra_provider::AnthropicProvider::new("key", "claude-sonnet-4-6")
                    .with_base_url(fake.base_url()),
            ),
            "/tools/0/name",
            "/messages/1/content/0/name",
        ),
    ];
    let messages = [
        user_message("Look up"),
        Message {
            role: Role::Assistant,
            tool_calls: vec![ToolCallMessage {
                id: "prior-call".into(),
                name: QUALIFIED.into(),
                arguments: call_arguments(0),
            }],
            ..user_message("")
        },
        Message {
            role: Role::Tool,
            tool_call_id: Some("prior-call".into()),
            ..user_message("found")
        },
    ];
    let tools = [tool(QUALIFIED)];
    for (index, (provider, definition, history)) in clients.into_iter().enumerate() {
        let chat = provider.chat(&messages, &tools, &mut fresh_budget()).await;
        assert!(chat.is_err());
        let requests = fake.requests.lock().unwrap();
        let body: Value = serde_json::from_slice(&requests[index].body).unwrap();
        for path in [definition, history] {
            assert_eq!(body.pointer(path).and_then(Value::as_str), Some(QUALIFIED));
        }
    }
}
