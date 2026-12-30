//! S103: compare actual lookup locations across wakes, independent of cache hits.
#![cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]

use simulacra_provider::cache_breakpoint_before;

#[test]
fn direct_provider_hosts_can_create_runtime_cache_boundaries() {
    let block = cache_breakpoint_before();
    assert_eq!(block.provider, "simulacra");
    assert_eq!(
        block.value,
        serde_json::json!({"type":"cache_breakpoint_before"})
    );
}

#[cfg(any(feature = "anthropic", feature = "openai"))]
mod support;

#[cfg(any(feature = "anthropic", feature = "openai"))]
mod cache_boundaries {
    use super::{cache_breakpoint_before, support};

    use serde_json::{Value, json};
    use simulacra_provider::{ModelRef, Provider};
    use simulacra_types::{Message, ProviderContentBlock, Role, ToolDefinition};
    use support::{CannedResponse, FakeHttpClient, fresh_budget, user_message};

    fn marker(provider: &str) -> ProviderContentBlock {
        ProviderContentBlock {
            provider: provider.into(),
            value: json!({"type":"cache_breakpoint_before"}),
        }
    }

    fn direct(server: &FakeHttpClient, route: &str) -> Box<dyn Provider> {
        let model = route.parse::<ModelRef>().unwrap().bind("fixture").unwrap();
        model.with_base_url(&server.base_url()).unwrap().agent()
    }

    fn upstream(reply: Value) -> FakeHttpClient {
        FakeHttpClient::new(CannedResponse::json(200, reply))
    }

    fn body(server: &FakeHttpClient, index: usize) -> Value {
        let requests = server.requests.lock().unwrap();
        let body: Value = serde_json::from_slice(&requests[index].body).unwrap();
        assert!(!body.to_string().contains("cache_breakpoint_before"));
        for key in body.as_object().unwrap().keys() {
            assert!(!key.starts_with("prompt_cache"), "unexpected {key}");
        }
        body
    }

    async fn send(agent: &dyn Provider, messages: &[Message]) -> Message {
        agent
            .chat(messages, &[lookup()], &mut fresh_budget())
            .await
            .unwrap()
            .message
    }

    fn lookup() -> ToolDefinition {
        ToolDefinition {
            name: "lookup".into(),
            description: "Read".into(),
            input_schema: json!({"type":"object"}),
        }
    }

    #[cfg(feature = "anthropic")]
    #[tokio::test]
    async fn host_metadata_and_legacy_markers_keep_anthropic_prefix_and_tool_breakpoints() {
        let server = upstream(json!({
            "id":"msg","type":"message","role":"assistant","model":"claude-sonnet-4-5",
            "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":4,"output_tokens":2}
        }));
        let agent = direct(&server, "anthropic/claude-sonnet-4-5");
        let assistant = |boundary| Message {
            role: Role::Assistant,
            provider_content: vec![boundary],
            ..user_message("changed")
        };
        let host_message = assistant(cache_breakpoint_before());
        let saved = serde_json::to_vec(&host_message).unwrap();
        let restored_message: Message = serde_json::from_slice(&saved).unwrap();
        assert_eq!(restored_message, host_message);
        for reply in [
            assistant(marker("gemini")),
            assistant(marker("anthropic")),
            host_message,
            restored_message,
        ] {
            send(&*agent, &[user_message("stable"), reply]).await;
        }
        let [foreign, sent, host, restored] = [0, 1, 2, 3].map(|index| body(&server, index));
        assert_eq!(foreign["messages"][0]["content"], "stable");
        assert_eq!(sent, host);
        let ephemeral = json!({"type":"ephemeral"});
        assert_eq!(sent["cache_control"], ephemeral);
        assert_eq!(sent["tools"][0]["cache_control"], ephemeral);
        assert_eq!(
            sent["messages"][0]["content"][0]["cache_control"],
            ephemeral
        );
        assert_eq!(sent["messages"][1]["content"], "changed");
        assert_eq!(sent, restored);
    }

    #[cfg(feature = "openai")]
    mod openai;
}
