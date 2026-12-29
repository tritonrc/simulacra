use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use simulacra_types::{Provider, StreamingProvider};
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber as _;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use super::forced_tool_tests::{
    FORCED_TOOL, Headers, IgnoreEvents, MODEL, Requests, STREAM_REPLY, TOOL_REPLY, budget, fixture,
    messages, tools,
};

const BETA: &str = "thinking-binding-controls-2026-08-01";
const DROPPED: &str = "simulacra.provider.thinking_blocks_dropped";

const REPLY_WITH_DROPS: &[u8] = br#"{
    "id": "msg_drops",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-20250514",
    "content": [{"type": "text", "text": "Denver is sunny."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 37, "output_tokens": 8},
    "input_transformations": [
        {"type": "thinking_dropped", "path": "messages.3.content.0", "reason": "prefix_binding_mismatch"},
        {"type": "thinking_dropped", "path": "messages.3.content.1", "reason": "prefix_binding_mismatch"},
        {"type": "thinking_dropped", "path": "messages.5.content.0", "reason": "model_binding_mismatch"},
        {"type": "thinking_dropped", "path": "messages.7.content.0", "reason": "a_reason_added_later"},
        {"type": "thinking_dropped", "path": "messages.9.content.0"},
        {"type": "thinking_mismatch_allowed", "path": "messages.1.content.0", "reason": "prefix_binding_mismatch"},
        {"type": "a_type_added_later"}
    ]
}"#;

const REPLY_WITH_NO_DROPS: &[u8] = br#"{
    "id": "msg_clean",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-20250514",
    "content": [{"type": "text", "text": "Denver is sunny."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 37, "output_tokens": 8},
    "input_transformations": []
}"#;

const REPLY_WITH_NULL_TRANSFORMATIONS: &[u8] = br#"{
    "id": "msg_null",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-20250514",
    "content": [{"type": "text", "text": "Denver is sunny."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 37, "output_tokens": 8},
    "input_transformations": null
}"#;

const REPLY_WITH_OBJECT_TRANSFORMATIONS: &[u8] = br#"{
    "id": "msg_object",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-20250514",
    "content": [{"type": "text", "text": "Denver is sunny."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 37, "output_tokens": 8},
    "input_transformations": {"type": "thinking_dropped", "reason": "prefix_binding_mismatch"}
}"#;

const STREAM_WITH_OBJECT_TRANSFORMATIONS: &[u8] = br#"event: message_start
data: {"type":"message_start","message":{"id":"msg_stream","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[],"stop_reason":null,"usage":{"input_tokens":37,"output_tokens":0},"input_transformations":{"type":"thinking_dropped","reason":"prefix_binding_mismatch"}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Denver is sunny."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}

event: message_stop
data: {"type":"message_stop"}

"#;

const STREAM_WITH_DROPS: &[u8] = br#"event: message_start
data: {"type":"message_start","message":{"id":"msg_stream","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"stop_reason":null,"usage":{"input_tokens":37,"output_tokens":0},"input_transformations":[{"type":"thinking_dropped","path":"messages.3.content.0","reason":"prefix_binding_mismatch"},{"type":"thinking_dropped","path":"messages.3.content.1","reason":"organization_binding_mismatch"},{"type":"thinking_dropped","path":"messages.5.content.0","reason":"prefix_binding_mismatch"}]}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Denver is sunny."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}

event: message_stop
data: {"type":"message_stop"}

"#;

fn drop_invalidated_thinking() -> Value {
    json!({
        "type": "adaptive",
        "block_binding": {"prefix_mismatch_behavior": "drop_block"}
    })
}

fn beta_values(headers: &Headers) -> Vec<&str> {
    headers
        .iter()
        .filter(|(name, _)| name == "anthropic-beta")
        .map(|(_, value)| value.as_str())
        .collect()
}

/// One request of each kind: `chat`, `chat_stream`, `chat_forcing_tool`.
async fn each_request(history_edits: bool) -> Vec<(Value, Headers)> {
    let mut sent = Vec::new();
    for (content_type, reply) in [
        ("application/json", TOOL_REPLY),
        ("text/event-stream", STREAM_REPLY),
        ("application/json", TOOL_REPLY),
    ] {
        let (provider, requests) = fixture(200, content_type, reply);
        let provider = if history_edits {
            provider.with_history_edits()
        } else {
            provider
        };
        let (messages, tools, mut budget) = (messages(), tools(), budget(0, 0));
        match sent.len() {
            0 => provider.chat(&messages, &tools, &mut budget).await,
            1 => {
                provider
                    .chat_stream(&messages, &tools, &mut budget, &IgnoreEvents)
                    .await
            }
            _ => {
                provider
                    .chat_forcing_tool(&messages, &tools, &mut budget, FORCED_TOOL)
                    .await
            }
        }
        .unwrap();
        sent.push(one_request(requests));
    }
    sent
}

fn one_request(requests: Requests) -> (Value, Headers) {
    let [body]: [Value; 1] = requests.take_bodies().try_into().expect("one request");
    let [headers]: [Headers; 1] = requests.take_headers().try_into().expect("one request");
    (body, headers)
}

#[tokio::test]
async fn declared_history_edits_ask_for_invalidated_thinking_to_be_dropped() {
    for (body, headers) in each_request(true).await {
        assert_eq!(body["thinking"], drop_invalidated_thinking(), "{body}");
        assert_eq!(beta_values(&headers), [BETA], "{headers:?}");
    }
}

#[tokio::test]
async fn by_default_no_request_names_thinking_or_a_beta() {
    for (body, headers) in each_request(false).await {
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(beta_values(&headers).is_empty(), "{headers:?}");
    }
}

#[tokio::test]
async fn history_edits_are_off_until_declared() {
    let (provider, _) = fixture(200, "application/json", TOOL_REPLY);
    assert!(!provider.history_edits());
    assert!(provider.with_history_edits().history_edits());
}

#[tokio::test]
async fn declaring_history_edits_adds_only_the_thinking_field() {
    let plain = each_request(false).await;
    let declared = each_request(true).await;
    for ((plain, plain_headers), (mut declared, mut declared_headers)) in
        plain.into_iter().zip(declared)
    {
        declared
            .as_object_mut()
            .expect("request body is a JSON object")
            .remove("thinking")
            .expect("a thinking field");
        assert_eq!(declared, plain);
        declared_headers.retain(|(name, _)| name != "anthropic-beta");
        assert_eq!(declared_headers, plain_headers);
    }
}

#[tokio::test]
async fn history_edits_compose_with_prompt_caching() {
    let (provider, requests) = fixture(200, "application/json", TOOL_REPLY);
    provider
        .with_prompt_caching()
        .with_history_edits()
        .chat(&messages(), &tools(), &mut budget(0, 0))
        .await
        .unwrap();
    let (body, _) = one_request(requests);
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["thinking"], drop_invalidated_thinking());
}

/// One event's fields. The counter is kept only when it is recorded as a
/// number, which is what makes it a counter to a metrics layer.
#[derive(Default)]
struct DropFields {
    count: Option<u64>,
    names_counter: bool,
    text: HashMap<String, String>,
}

impl Visit for DropFields {
    fn record_debug(&mut self, field: &Field, _value: &dyn std::fmt::Debug) {
        self.names_counter |= field.name() == DROPPED;
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.names_counter |= field.name() == DROPPED;
        self.text.insert(field.name().into(), value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == DROPPED {
            self.names_counter = true;
            self.count = Some(value);
        }
    }
}

#[derive(Clone, Default)]
struct DropEvents(Arc<Mutex<Vec<DropFields>>>);

impl<S: Subscriber> Layer<S> for DropEvents {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = DropFields::default();
        event.record(&mut fields);
        if fields.names_counter {
            self.0.lock().unwrap().push(fields);
        }
    }
}

impl DropEvents {
    /// `(reason, count)` of every counter event, sorted, each for `MODEL`.
    fn by_reason(&self) -> Vec<(String, u64)> {
        let mut drops: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|fields| {
                assert_eq!(fields.text["model"], MODEL);
                let count = fields.count.expect("the counter is recorded as a u64");
                (fields.text["reason"].clone(), count)
            })
            .collect();
        drops.sort();
        drops
    }
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Chat,
    ChatStream,
}

/// The counter events one call emits, and its reply text.
async fn drops_reported(
    call: Call,
    history_edits: bool,
    content_type: &'static str,
    reply: &'static [u8],
) -> (Vec<(String, u64)>, String) {
    let events = DropEvents::default();
    let subscriber = Registry::default().with(events.clone());
    let (provider, _) = fixture(200, content_type, reply);
    let provider = if history_edits {
        provider.with_history_edits()
    } else {
        provider
    };
    let (messages, tools, mut budget) = (messages(), tools(), budget(0, 0));
    let response = match call {
        Call::Chat => {
            provider
                .chat(&messages, &tools, &mut budget)
                .with_subscriber(subscriber)
                .await
        }
        Call::ChatStream => {
            provider
                .chat_stream(&messages, &tools, &mut budget, &IgnoreEvents)
                .with_subscriber(subscriber)
                .await
        }
    }
    .unwrap();
    (events.by_reason(), response.message.content)
}

fn counts(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
    pairs
        .iter()
        .map(|(reason, count)| ((*reason).to_owned(), *count))
        .collect()
}

const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

#[tokio::test]
async fn a_json_reply_listing_dropped_thinking_counts_it_by_reason() {
    for call in [Call::Chat, Call::ChatStream] {
        let (drops, text) = drops_reported(call, true, JSON, REPLY_WITH_DROPS).await;
        assert_eq!(
            drops,
            counts(&[
                ("model_binding_mismatch", 1),
                ("other", 2),
                ("prefix_binding_mismatch", 2),
            ]),
            "{call:?}"
        );
        assert_eq!(text, "Denver is sunny.");
    }
}

#[tokio::test]
async fn a_streamed_reply_listing_dropped_thinking_counts_it_by_reason() {
    for call in [Call::Chat, Call::ChatStream] {
        let (drops, text) = drops_reported(call, true, SSE, STREAM_WITH_DROPS).await;
        assert_eq!(
            drops,
            counts(&[
                ("organization_binding_mismatch", 1),
                ("prefix_binding_mismatch", 2),
            ]),
            "{call:?}"
        );
        assert_eq!(text, "Denver is sunny.");
    }
}

#[tokio::test]
async fn a_reply_that_dropped_nothing_counts_nothing() {
    for (content_type, reply) in [
        (JSON, TOOL_REPLY),
        (JSON, REPLY_WITH_NO_DROPS),
        (SSE, STREAM_REPLY),
    ] {
        let (drops, _) = drops_reported(Call::Chat, true, content_type, reply).await;
        assert!(drops.is_empty(), "{drops:?}");
    }
}

#[tokio::test]
async fn transformations_that_are_not_a_list_leave_the_reply_readable() {
    for (content_type, reply) in [
        (JSON, REPLY_WITH_NULL_TRANSFORMATIONS),
        (JSON, REPLY_WITH_OBJECT_TRANSFORMATIONS),
        (SSE, STREAM_WITH_OBJECT_TRANSFORMATIONS),
    ] {
        for history_edits in [true, false] {
            for call in [Call::Chat, Call::ChatStream] {
                let (drops, text) = drops_reported(call, history_edits, content_type, reply).await;
                assert!(drops.is_empty(), "{drops:?}");
                assert_eq!(text, "Denver is sunny.", "{call:?} {content_type}");
            }
        }
    }
}
