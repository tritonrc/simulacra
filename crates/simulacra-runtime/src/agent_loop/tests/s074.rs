//! Where hints sit across a run of requests.

use super::s072::fixture;
use super::*;

const NUMBERED: (&str, &str) = (
    "steer",
    "if (phase === 'before') ctx.request_hint = `hint ${ctx.message_count}`;",
);

fn contents(request: &[Message]) -> Vec<&str> {
    request.iter().map(|m| m.content.as_str()).collect()
}

fn user(content: &str) -> Message {
    Message {
        role: Role::User,
        content: content.into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }
}

/// A reply whose signed reasoning block identifies it, as `text` may not.
fn signed(text: &str, signature: &str) -> ProviderResponse {
    let mut reply = text_response(text);
    reply.message.provider_content = vec![simulacra_types::ProviderContentBlock {
        provider: "anthropic".into(),
        value: serde_json::json!({ "type": "thinking", "thinking": "", "signature": signature }),
    }];
    reply
}

fn call(id: &str) -> ProviderResponse {
    let mut reply = tool_call_response("echo", serde_json::json!({ "value": 1 }));
    reply.message.tool_calls[0].id = id.into();
    reply
}

#[tokio::test]
async fn every_request_extends_the_one_before_when_the_hint_changes() {
    let replies = vec![call("a"), call("b"), text_response("done")];
    let mut f = fixture(replies, &[NUMBERED], false);
    f.agent.run("task").await.unwrap();
    let requests = f.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        assert_eq!(pair[1][..pair[0].len()], pair[0][..]);
    }
    let hints: Vec<_> = requests[2]
        .iter()
        .filter(|m| m.is_request_hint())
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(hints, ["hint 2", "hint 4", "hint 6"]);
}

#[tokio::test]
async fn a_hint_stays_with_its_own_reply_when_replies_read_the_same() {
    struct WithoutSecondExchange;
    impl simulacra_types::ContextStrategy for WithoutSecondExchange {
        fn compact(&self, messages: &[Message], _: u64) -> Vec<Message> {
            [&messages[..3], &messages[5..]].concat()
        }
    }
    let replies = ["1", "2", "3", "4"].map(|n| signed("ok", n)).to_vec();
    let mut f = fixture(replies, &[NUMBERED], false);
    let mut history = conversation("a");
    for next in ["b", "c", "d"] {
        f.agent.run_single_turn(&mut history).await.unwrap();
        history.push(user(next));
    }
    f.agent.context_strategy = Box::new(WithoutSecondExchange);
    f.agent.run_single_turn(&mut history).await.unwrap();
    let requests = f.requests.lock().unwrap();
    assert_eq!(
        contents(&requests[3])[1..],
        ["a", "hint 2", "ok", "c", "hint 6", "ok", "d", "hint 6"]
    );
}

/// A host can take a cut-off reply back out of the history and ask again.
#[tokio::test]
async fn a_reply_taken_back_leaves_no_hint() {
    let replies = vec![call("a"), signed("cut", "1"), text_response("done")];
    let mut f = fixture(replies, &[NUMBERED], false);
    let mut history = conversation("task");
    f.agent.run_single_turn(&mut history).await.unwrap();
    f.agent.run_single_turn(&mut history).await.unwrap();
    history.pop();
    f.agent.run_single_turn(&mut history).await.unwrap();
    let requests = f.requests.lock().unwrap();
    assert_eq!(requests[2], requests[1]);
}

#[tokio::test]
async fn a_shortened_reply_keeps_its_hint() {
    struct WithoutNarration;
    impl simulacra_types::ContextStrategy for WithoutNarration {
        fn compact(&self, messages: &[Message], _: u64) -> Vec<Message> {
            let mut messages = messages.to_vec();
            messages.iter_mut().for_each(|m| m.content.truncate(1));
            messages
        }
    }
    let mut first = call("a");
    first.message.content = "long narration".into();
    let mut f = fixture(vec![first, text_response("done")], &[NUMBERED], false);
    let mut history = conversation("task");
    f.agent.run_single_turn(&mut history).await.unwrap();
    f.agent.context_strategy = Box::new(WithoutNarration);
    f.agent.run_single_turn(&mut history).await.unwrap();
    let requests = f.requests.lock().unwrap();
    assert_eq!(contents(&requests[1])[1..4], ["t", "hint 2", "l"]);
}

#[tokio::test]
async fn a_replaced_history_gets_no_earlier_hint() {
    let replies = vec![signed("done", "1"), text_response("two")];
    let mut f = fixture(replies, &[NUMBERED], false);
    let mut first = conversation("a");
    f.agent.run_single_turn(&mut first).await.unwrap();
    let mut other = conversation("b");
    other.push(signed("done", "2").message);
    other.push(user("c"));
    f.agent.run_single_turn(&mut other).await.unwrap();
    let requests = f.requests.lock().unwrap();
    assert_eq!(contents(&requests[1])[1..], ["b", "done", "c", "hint 4"]);
}
