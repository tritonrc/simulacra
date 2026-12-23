//! A hint on the wire: a turn-scoped system message where the model takes
//! one, otherwise user text outside the cached prefix.

use serde_json::{Value, json};
use simulacra_types::{Message, Provider, Role, ToolCallMessage};

use super::cache_breakpoint_before;
use super::forced_tool_tests::{TOOL_REPLY, budget, fixture_for};

const BETA: &str = "mid-conversation-system-clear-at-2026-08-21";
const NOTE: &str = "[Note from the agent runtime for this step only, not from the user]\nsecond";

fn text(role: Role, content: &str) -> Message {
    Message {
        role,
        content: content.into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }
}

fn step(id: &str) -> [Message; 2] {
    let call = ToolCallMessage {
        id: id.into(),
        name: "read".into(),
        arguments: json!({}),
    };
    [
        Message {
            tool_calls: vec![call],
            ..text(Role::Assistant, "")
        },
        Message {
            tool_call_id: Some(id.into()),
            ..text(Role::Tool, "ok")
        },
    ]
}

/// Two requests into a run: "first" ended the earlier one.
fn run() -> Vec<Message> {
    let mut messages = vec![
        text(Role::System, "prompt"),
        text(Role::User, "task"),
        Message::request_hint("first"),
    ];
    messages.extend(step("a"));
    messages.push(Message::request_hint("second"));
    messages
}

async fn sent(model: &str, messages: &[Message]) -> (Value, String) {
    let (provider, requests) = fixture_for(model, 200, "application/json", TOOL_REPLY);
    let provider = provider.with_prompt_caching().with_history_edits();
    provider
        .chat(messages, &[], &mut budget(1000, 0))
        .await
        .unwrap();
    let betas: Vec<String> = requests.take_headers()[0]
        .iter()
        .filter(|(name, _)| name == "anthropic-beta")
        .map(|(_, value)| value.clone())
        .collect();
    (requests.take_bodies().remove(0), betas.join("|"))
}

fn hint(text: &str) -> Value {
    json!({ "role": "system", "clear_at": "next_user_message", "content": text })
}

#[tokio::test]
async fn a_supporting_model_gets_every_hint_in_place() {
    for model in [
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-opus-5-6",
        "claude-opus-4-8",
        "claude-haiku-5-5",
        "claude-fable-5-2",
    ] {
        let (body, beta) = sent(model, &run()).await;
        assert_eq!(body["system"], "prompt");
        assert_eq!(body["messages"][1], hint("first"), "{model}");
        assert_eq!(body["messages"][4], hint("second"), "{model}");
        assert_eq!(body["messages"].as_array().unwrap().len(), 5);
        assert_eq!(body["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(beta, format!("thinking-binding-controls-2026-08-01,{BETA}"));
    }
}

#[tokio::test]
async fn a_request_without_hints_does_not_ask_for_the_beta() {
    let (_, beta) = sent("claude-sonnet-5-6", &[text(Role::User, "task")]).await;
    assert_eq!(beta, "thinking-binding-controls-2026-08-01");
}

#[tokio::test]
async fn any_other_model_gets_only_the_current_hint_after_the_cached_prefix() {
    for model in ["claude-sonnet-5", "claude-haiku-4-5", "claude-sonnet-4-6"] {
        let (body, beta) = sent(model, &run()).await;
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(body["system"], "prompt");
        assert_eq!(messages.len(), 4, "{model}: {body}");
        assert_eq!(messages[3], json!({ "role": "user", "content": NOTE }));
        assert_eq!(
            messages[2]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(body.to_string().matches("cache_control").count(), 1);
        assert!(!beta.contains(BETA));
    }
}

#[tokio::test]
async fn the_fallback_keeps_three_marked_prefixes_as_well() {
    let mut messages = vec![text(Role::User, "0")];
    for n in 1..5 {
        let mut marked = text(Role::User, &n.to_string());
        marked.provider_content = vec![cache_breakpoint_before()];
        messages.push(marked);
    }
    messages.push(Message::request_hint("second"));
    let (body, _) = sent("claude-haiku-4-5", &messages).await;
    let cached: Vec<usize> = (0..6)
        .filter(|&n| body["messages"][n].to_string().contains("cache_control"))
        .collect();
    assert_eq!(cached, [1, 2, 3, 4], "{body}");
}

#[tokio::test]
async fn a_hint_never_ends_a_marked_prefix() {
    let mut messages = run();
    messages[3].provider_content = vec![cache_breakpoint_before()];
    let (body, _) = sent("claude-sonnet-5-6", &messages).await;
    assert_eq!(body["messages"][1], hint("first"));
    assert!(body["messages"][0].to_string().contains("cache_control"));
}

/// An assistant reply with nothing to send is left out, which would put the
/// earlier hint in front of a user message, where Anthropic rejects it.
#[tokio::test]
async fn a_hint_left_without_its_reply_is_dropped() {
    let messages = [
        text(Role::User, "task"),
        Message::request_hint("first"),
        text(Role::Assistant, ""),
        text(Role::User, "again"),
        Message::request_hint("second"),
    ];
    let (body, _) = sent("claude-sonnet-5-6", &messages).await;
    let roles: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "user", "system"]);
    assert_eq!(body["messages"][2], hint("second"));
}

#[tokio::test]
async fn a_hint_after_an_assistant_message_goes_as_user_text() {
    let messages = [
        text(Role::User, "task"),
        text(Role::Assistant, "reply"),
        Message::request_hint("second"),
    ];
    let (body, beta) = sent("claude-sonnet-5-6", &messages).await;
    assert_eq!(
        body["messages"][2],
        json!({ "role": "user", "content": NOTE })
    );
    assert!(!beta.contains(BETA));
    // The hint is gone from the next request, so nothing may cache it.
    assert_eq!(body.to_string().matches("cache_control").count(), 1);
    assert!(body["messages"][1].to_string().contains("cache_control"));
}
