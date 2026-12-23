use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::{Value, json};
use simulacra_types::{
    FinishReason, Message, Provider, ProviderError, ProviderStreamEvent, ProviderStreamSink,
    ResourceBudget, Role, StreamingProvider, ToolDefinition,
};
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber as _;
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Subscriber, dispatcher};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use super::AnthropicProvider;
use super::client::{HttpClient, HttpResponse};

pub(super) const MODEL: &str = "claude-sonnet-4-20250514";
pub(super) const FORCED_TOOL: &str = "get_weather";

pub(super) const TOOL_REPLY: &[u8] = br#"{
    "id": "msg_weather",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-20250514",
    "content": [{
        "type": "tool_use",
        "id": "toolu_weather",
        "name": "get_weather",
        "input": {"city": "Denver"}
    }],
    "stop_reason": "tool_use",
    "usage": {"input_tokens": 37, "output_tokens": 8}
}"#;

pub(super) const STREAM_REPLY: &[u8] = br#"event: message_start
data: {"type":"message_start","message":{"id":"msg_stream","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[],"stop_reason":null,"usage":{"input_tokens":37,"output_tokens":0}}}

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

pub(super) type Headers = Vec<(String, String)>;

#[derive(Clone, Default)]
pub(super) struct Requests {
    bodies: Arc<Mutex<Vec<Value>>>,
    headers: Arc<Mutex<Vec<Headers>>>,
}

impl Requests {
    pub(super) fn take_bodies(&self) -> Vec<Value> {
        std::mem::take(&mut *self.bodies.lock().unwrap())
    }

    pub(super) fn take_headers(&self) -> Vec<Headers> {
        std::mem::take(&mut *self.headers.lock().unwrap())
    }
}

struct RecordingHttpClient {
    requests: Requests,
    status: u16,
    content_type: &'static str,
    reply: &'static [u8],
}

impl HttpClient for RecordingHttpClient {
    fn post(
        &self,
        _url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>> {
        let body = serde_json::from_slice(body).expect("valid Anthropic request JSON");
        self.requests.bodies.lock().unwrap().push(body);
        self.requests.headers.lock().unwrap().push(headers.to_vec());
        Box::pin(async move {
            Ok(HttpResponse {
                status: self.status,
                headers: HashMap::from([("content-type".into(), self.content_type.into())]),
                body: self.reply.to_vec(),
            })
        })
    }
}

pub(super) fn fixture(
    status: u16,
    content_type: &'static str,
    reply: &'static [u8],
) -> (AnthropicProvider, Requests) {
    fixture_for(MODEL, status, content_type, reply)
}

pub(super) fn fixture_for(
    model: &str,
    status: u16,
    content_type: &'static str,
    reply: &'static [u8],
) -> (AnthropicProvider, Requests) {
    let requests = Requests::default();
    let client = RecordingHttpClient {
        requests: requests.clone(),
        status,
        content_type,
        reply,
    };
    (
        AnthropicProvider::with_http_client("fixture-key", model, Box::new(client)),
        requests,
    )
}

fn tool_reply_fixture() -> (AnthropicProvider, Requests) {
    fixture(200, "application/json", TOOL_REPLY)
}

pub(super) fn messages() -> [Message; 1] {
    [Message {
        role: Role::User,
        content: "What is the weather in Denver?".into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }]
}

pub(super) fn tools() -> [ToolDefinition; 2] {
    ["get_time", FORCED_TOOL].map(|name| ToolDefinition {
        name: name.into(),
        description: format!("Call {name} for a city"),
        input_schema: json!({
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"]
        }),
    })
}

pub(super) fn budget(limit: u64, used: u64) -> ResourceBudget {
    let mut budget = ResourceBudget::new(limit, 0, Decimal::ZERO, 0);
    budget.used_tokens = used;
    budget
}

async fn chat_and_forced_bodies(provider: &AnthropicProvider, requests: Requests) -> [Value; 2] {
    let messages = messages();
    let tools = tools();
    let mut chat_budget = budget(1000, 25);
    let mut forced_budget = chat_budget.clone();
    provider
        .chat(&messages, &tools, &mut chat_budget)
        .await
        .unwrap();
    provider
        .chat_forcing_tool(&messages, &tools, &mut forced_budget, FORCED_TOOL)
        .await
        .unwrap();

    requests
        .take_bodies()
        .try_into()
        .expect("two requests, chat followed by forced chat")
}

fn assert_only_tool_choice_differs(chat: Value, mut forced: Value) {
    let choice = forced
        .as_object_mut()
        .expect("forced request is a JSON object")
        .remove("tool_choice");
    assert_eq!(forced, chat, "request bodies excluding tool_choice");
    let choice = choice.expect("no tool_choice in the forced request body");
    assert_eq!(choice, json!({"type": "tool", "name": FORCED_TOOL}));
}

#[tokio::test]
async fn forced_choice_is_the_only_change_to_chat() {
    let (provider, requests) = tool_reply_fixture();
    let [chat, forced] = chat_and_forced_bodies(&provider, requests).await;
    assert_only_tool_choice_differs(chat, forced);
}

#[tokio::test]
async fn forced_request_carries_the_headers_chat_sends() {
    let (provider, requests) = tool_reply_fixture();
    chat_and_forced_bodies(&provider, requests.clone()).await;

    let [chat, forced]: [Headers; 2] = requests
        .take_headers()
        .try_into()
        .expect("two requests, chat followed by forced chat");
    assert!(
        chat.contains(&("x-api-key".to_owned(), "fixture-key".to_owned())),
        "{chat:?}"
    );
    assert_eq!(forced, chat);
}

#[tokio::test]
async fn forced_choice_is_the_only_change_to_cached_chat() {
    let (provider, requests) = tool_reply_fixture();
    let [chat, forced] = chat_and_forced_bodies(&provider.with_prompt_caching(), requests).await;
    assert_eq!(chat["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(forced.get("cache_control"), chat.get("cache_control"));
    assert_only_tool_choice_differs(chat, forced);
}

#[tokio::test]
async fn chat_omits_tool_choice_when_tools_are_available() {
    let (provider, requests) = tool_reply_fixture();
    provider
        .chat(&messages(), &tools(), &mut budget(0, 0))
        .await
        .unwrap();

    let [body]: [Value; 1] = requests.take_bodies().try_into().expect("one chat request");
    assert!(body.get("tool_choice").is_none());
}

pub(super) struct IgnoreEvents;

impl ProviderStreamSink for IgnoreEvents {
    fn emit(&self, _event: ProviderStreamEvent) {}
}

#[tokio::test]
async fn chat_stream_omits_tool_choice_when_tools_are_available() {
    let (provider, requests) = fixture(200, "text/event-stream", STREAM_REPLY);
    let response = provider
        .chat_stream(&messages(), &tools(), &mut budget(0, 0), &IgnoreEvents)
        .await
        .unwrap();
    assert_eq!(response.message.content, "Denver is sunny.");

    let [body]: [Value; 1] = requests
        .take_bodies()
        .try_into()
        .expect("one streaming request");
    assert!(body.get("tool_choice").is_none());
}

#[tokio::test]
async fn forced_reply_maps_the_tool_call_finish_reason_and_usage() {
    let (provider, _) = tool_reply_fixture();
    let response = provider
        .chat_forcing_tool(&messages(), &tools(), &mut budget(0, 0), FORCED_TOOL)
        .await
        .unwrap();

    let [call] = response.message.tool_calls.as_slice() else {
        panic!("expected exactly one tool call");
    };
    assert_eq!(call.id, "toolu_weather");
    assert_eq!(call.name, FORCED_TOOL);
    assert_eq!(call.arguments, json!({"city": "Denver"}));
    assert_eq!(response.finish_reason, FinishReason::ToolUse);
    assert_eq!(response.token_usage.input_tokens, 37);
    assert_eq!(response.token_usage.output_tokens, 8);
    assert_eq!(response.token_usage.cache_read_input_tokens, 0);
    assert_eq!(response.token_usage.cache_write_input_tokens, 0);
}

#[tokio::test]
async fn exhausted_forced_call_sends_no_request() {
    let (provider, requests) = tool_reply_fixture();
    let error = provider
        .chat_forcing_tool(&messages(), &tools(), &mut budget(100, 100), FORCED_TOOL)
        .await
        .unwrap_err();

    assert!(
        matches!(error, ProviderError::BudgetExhausted(_)),
        "{error:?}"
    );
    assert!(requests.take_bodies().is_empty());
}

async fn forced_max_tokens(mut budget: ResourceBudget) -> Value {
    let (provider, requests) = tool_reply_fixture();
    provider
        .with_max_output_tokens(64)
        .chat_forcing_tool(&messages(), &tools(), &mut budget, FORCED_TOOL)
        .await
        .unwrap();

    let [mut body]: [Value; 1] = requests
        .take_bodies()
        .try_into()
        .expect("one forced request");
    body["max_tokens"].take()
}

#[tokio::test]
async fn forced_call_uses_output_cap_with_unlimited_budget() {
    assert_eq!(forced_max_tokens(budget(0, 0)).await, 64);
}

#[tokio::test]
async fn forced_call_lowers_output_cap_to_remaining_budget() {
    assert_eq!(forced_max_tokens(budget(100, 90)).await, 10);
}

#[tokio::test]
async fn forced_call_propagates_the_api_400_as_nonretryable() {
    let (provider, requests) = fixture(
        400,
        "application/json",
        br#"{"type":"error","error":{"type":"invalid_request_error","message":"unknown tool"}}"#,
    );
    let error = provider
        .chat_forcing_tool(&messages(), &tools(), &mut budget(0, 0), "unlisted_tool")
        .await
        .unwrap_err();

    let [body]: [Value; 1] = requests
        .take_bodies()
        .try_into()
        .expect("one forced request");
    assert_eq!(
        body["tool_choice"],
        json!({"type": "tool", "name": "unlisted_tool"})
    );
    assert!(
        matches!(&error, ProviderError::BadRequest(message) if message == "unknown tool"),
        "{error:?}"
    );
    assert!(!error.is_retryable());
}

#[derive(Default)]
struct ChatFields {
    otel_name: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl Visit for ChatFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "otel.name" {
            self.otel_name = Some(value.to_owned());
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "gen_ai.usage.input_tokens" => self.input_tokens = Some(value),
            "gen_ai.usage.output_tokens" => self.output_tokens = Some(value),
            _ => {}
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

#[derive(Clone, Default)]
struct ChatSpans(Arc<Mutex<HashMap<Id, ChatFields>>>);

impl<S: Subscriber> Layer<S> for ChatSpans {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
        if attrs.metadata().name() == "chat" {
            let mut fields = ChatFields::default();
            attrs.record(&mut fields);
            self.0.lock().unwrap().insert(id.clone(), fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, _ctx: Context<'_, S>) {
        if let Some(fields) = self.0.lock().unwrap().get_mut(id) {
            values.record(fields);
        }
    }
}

#[tokio::test]
async fn forced_call_records_model_and_numeric_usage_on_the_same_chat_span() {
    let (provider, _) = tool_reply_fixture();
    let spans = ChatSpans::default();
    // With a single registered dispatch, a parallel test without a subscriber can cache an
    // inactive interest when it first reaches the provider's span callsite.
    let _other_dispatch = Dispatch::new(Registry::default());
    let dispatch = Dispatch::new(Registry::default().with(spans.clone()));
    let messages = messages();
    let tools = tools();
    let mut budget = budget(0, 0);

    let call = dispatcher::with_default(&dispatch, || {
        provider.chat_forcing_tool(&messages, &tools, &mut budget, FORCED_TOOL)
    });
    call.with_subscriber(dispatch).await.unwrap();

    let spans = spans.0.lock().unwrap();
    assert_eq!(spans.len(), 1);
    let fields = spans.values().next().unwrap();
    assert_eq!(fields.otel_name, Some(format!("chat {MODEL}")));
    assert_eq!(fields.input_tokens, Some(37));
    assert_eq!(fields.output_tokens, Some(8));
}
