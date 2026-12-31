//! The current request hint ends an OpenAI-compatible request; earlier ones
//! are left out.

#![cfg(feature = "openai")]

mod support;

use serde_json::{Value, json};
use simulacra_provider::{OpenAiConfig, OpenAiProvider, Provider};
use simulacra_types::{Message, ProviderContentBlock, Role, ToolCallMessage};
use support::*;

fn message(role: Role, content: &str) -> Message {
    Message {
        role,
        content: content.into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }
}

async fn sent(model: &str, messages: &[Message]) -> Value {
    let fake = FakeHttpClient::new(CannedResponse::json(200, success_response_json("stop")));
    OpenAiProvider::with_config(OpenAiConfig::new(fake.base_url(), "k", model))
        .chat(messages, &[], &mut fresh_budget())
        .await
        .expect("fake upstream answers 200");
    let body: Value = serde_json::from_slice(&fake.first_request().body).unwrap();
    body["messages"].clone()
}

const NOTE: &str = "[Note from the agent runtime for this step only, not from the user]\nsecond";

fn image_step() -> [Message; 2] {
    let image = json!({ "type": "image",
        "source": { "type": "url", "url": "https://example.com/a.png" } });
    [
        Message {
            tool_calls: vec![ToolCallMessage {
                id: "a".into(),
                name: "shot".into(),
                arguments: json!({}),
            }],
            ..message(Role::Assistant, "")
        },
        Message {
            tool_call_id: Some("a".into()),
            provider_content: vec![ProviderContentBlock {
                provider: "anthropic".into(),
                value: image,
            }],
            ..message(Role::Tool, "ok")
        },
    ]
}

fn history() -> Vec<Message> {
    vec![
        message(Role::System, "prompt"),
        message(Role::User, "task"),
        message(Role::Assistant, "reply"),
        message(Role::User, "next"),
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn an_openai_model_gets_the_current_hint_as_a_trailing_developer_message() {
    let mut run = history();
    run.insert(2, Message::request_hint("first"));
    run.push(Message::request_hint("second"));
    for model in ["gpt-6.2", "openai/gpt-5.6", "o4-mini"] {
        let mut wire = sent(model, &history()).await;
        wire.as_array_mut()
            .unwrap()
            .push(json!({ "role": "developer", "content": "second" }));
        assert_eq!(sent(model, &run).await, wire, "{model}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn any_other_model_gets_user_text_without_two_user_messages_in_a_row() {
    let mut run = history();
    run.insert(2, Message::request_hint("first"));
    run.push(Message::request_hint("second"));
    for model in [
        "openai/gpt-oss-120b",
        "qwen/qwen3-coder",
        "anthropic/claude-sonnet-5-6",
    ] {
        let mut wire = sent(model, &history()).await;
        wire[3]["content"] = json!(format!("next\n\n{NOTE}"));
        assert_eq!(sent(model, &run).await, wire, "{model}");
    }

    let mut after_image = history();
    after_image.extend(image_step());
    let mut wire = sent("qwen/qwen3-coder", &after_image).await;
    let parts = wire[6]["content"].as_array_mut().expect("image parts");
    parts.push(json!({ "type": "text", "text": NOTE }));
    after_image.push(Message::request_hint("second"));
    assert_eq!(sent("qwen/qwen3-coder", &after_image).await, wire);

    let mut after_tool = history();
    after_tool.extend(image_step());
    after_tool[5].provider_content.clear();
    after_tool.push(Message::request_hint("second"));
    let wire = sent("qwen/qwen3-coder", &after_tool).await;
    assert_eq!(wire[5]["role"], "tool");
    assert_eq!(wire[6], json!({ "role": "user", "content": NOTE }));
}
