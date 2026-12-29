use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::json;
use simulacra_types::{
    Message, Provider, ProviderError, ProviderResponse, ProviderStreamEvent, ProviderStreamSink,
    ResourceBudget, Role, StreamingProvider, ToolDefinition,
};
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber as _;
use tracing::{Dispatch, Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use super::AnthropicProvider;
use super::client::{HttpClient, HttpResponse};

const MODEL: &str = "claude-sonnet-4-20250514";
const KEY: &str = "sk-fixture-key-7f3a9c";
const REDACTED: &str = "<redacted>";
const STATUSES: [u16; 4] = [400, 401, 500, 529];

#[derive(Debug, Clone, Copy)]
enum Method {
    Chat,
    ChatStream,
    ChatForcingTool,
}

const METHODS: [Method; 3] = [Method::Chat, Method::ChatStream, Method::ChatForcingTool];

struct Reply {
    status: u16,
    content_type: &'static str,
    retry_after: Option<&'static str>,
    body: Vec<u8>,
}

struct FixedReply(Reply);

impl HttpClient for FixedReply {
    fn post(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _body: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>> {
        let mut headers = HashMap::from([("content-type".into(), self.0.content_type.into())]);
        if let Some(seconds) = self.0.retry_after {
            headers.insert("retry-after".into(), seconds.into());
        }
        Box::pin(async move {
            Ok(HttpResponse {
                status: self.0.status,
                headers,
                body: self.0.body.clone(),
            })
        })
    }
}

struct IgnoreEvents;

impl ProviderStreamSink for IgnoreEvents {
    fn emit(&self, _event: ProviderStreamEvent) {}
}

async fn call(method: Method, reply: Reply) -> Result<ProviderResponse, ProviderError> {
    call_with_key(method, reply, KEY).await
}

async fn call_with_key(
    method: Method,
    reply: Reply,
    key: &str,
) -> Result<ProviderResponse, ProviderError> {
    let provider = AnthropicProvider::with_http_client(key, MODEL, Box::new(FixedReply(reply)));
    let messages = [Message {
        role: Role::User,
        content: "What is the weather in Denver?".into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }];
    let tools = [ToolDefinition {
        name: "get_weather".into(),
        description: "Get the weather for a city".into(),
        input_schema: json!({"type": "object", "properties": {"city": {"type": "string"}}}),
    }];
    let mut budget = ResourceBudget::new(0, 0, Decimal::ZERO, 0);
    match method {
        Method::Chat => provider.chat(&messages, &tools, &mut budget).await,
        Method::ChatStream => {
            provider
                .chat_stream(&messages, &tools, &mut budget, &IgnoreEvents)
                .await
        }
        Method::ChatForcingTool => {
            provider
                .chat_forcing_tool(&messages, &tools, &mut budget, "get_weather")
                .await
        }
    }
}

fn json_error(status: u16, message: &str) -> Reply {
    let body = json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": message}
    });
    Reply {
        status,
        content_type: "application/json",
        retry_after: None,
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn raw_error(status: u16, body: &str) -> Reply {
    Reply {
        status,
        content_type: "text/plain",
        retry_after: None,
        body: body.as_bytes().to_vec(),
    }
}

fn stream_error(kind: &str, message: &str) -> Reply {
    let event = json!({"type": "error", "error": {"type": kind, "message": message}});
    let body = format!(
        "event: message_start\ndata: {}\n\nevent: error\ndata: {event}\n\n",
        json!({"type": "message_start", "message": {
            "id": "msg_stream", "type": "message", "role": "assistant", "model": MODEL,
            "content": [], "stop_reason": null,
            "usage": {"input_tokens": 3, "output_tokens": 0}
        }})
    );
    Reply {
        status: 200,
        content_type: "text/event-stream",
        retry_after: None,
        body: body.into_bytes(),
    }
}

fn texts(error: &ProviderError) -> [String; 2] {
    [error.to_string(), format!("{error:?}")]
}

fn invalid_json_reply() -> Reply {
    Reply {
        status: 200,
        content_type: "application/json",
        retry_after: None,
        body: serde_json::to_vec(&json!({
            "id": "msg_invalid",
            "model": MODEL,
            "content": [],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": KEY, "output_tokens": 0}
        }))
        .unwrap(),
    }
}

fn assert_masked(error: &ProviderError, context: &str) {
    for text in texts(error) {
        assert!(!text.contains(KEY), "{context} leaked the key: {text}");
        assert!(text.contains(REDACTED), "{context} not masked: {text}");
    }
}

async fn assert_masked_json_parse_error(method: Method) {
    let error = call(method, invalid_json_reply()).await.unwrap_err();
    assert_masked(&error, &format!("{method:?}"));
}

#[tokio::test]
async fn chat_masks_the_json_parse_error() {
    assert_masked_json_parse_error(Method::Chat).await;
}

#[tokio::test]
async fn chat_stream_masks_the_json_parse_error() {
    assert_masked_json_parse_error(Method::ChatStream).await;
}

#[tokio::test]
async fn chat_forcing_tool_masks_the_json_parse_error() {
    assert_masked_json_parse_error(Method::ChatForcingTool).await;
}

fn message_of(error: ProviderError) -> String {
    match error {
        ProviderError::BadRequest(message)
        | ProviderError::AuthError(message)
        | ProviderError::ServerError(message)
        | ProviderError::Overloaded(message) => message,
        other => panic!("expected an error carrying the upstream text, got {other:?}"),
    }
}

#[tokio::test]
async fn a_json_error_message_is_masked_for_every_status_and_method() {
    let message = format!("invalid key {KEY}, again {KEY}");
    for status in STATUSES {
        for method in METHODS {
            let error = call(method, json_error(status, &message))
                .await
                .unwrap_err();
            let context = format!("{method:?} {status}");
            assert_masked(&error, &context);
            for text in texts(&error) {
                assert!(text.contains("invalid key"), "{context} lost the text");
                assert_eq!(text.matches(REDACTED).count(), 2, "{context}: {text}");
            }
        }
    }
}

#[tokio::test]
async fn a_non_json_body_is_masked_for_every_status_and_method() {
    let body = format!("gateway rejected {KEY} and {KEY}");
    for status in STATUSES {
        for method in METHODS {
            let error = call(method, raw_error(status, &body)).await.unwrap_err();
            let context = format!("{method:?} {status}");
            assert_masked(&error, &context);
            for text in texts(&error) {
                assert!(text.contains("gateway rejected"), "{context} lost the text");
                assert_eq!(text.matches(REDACTED).count(), 2, "{context}: {text}");
            }
        }
    }
}

#[tokio::test]
async fn a_json_body_of_another_shape_is_masked_as_raw_text() {
    let body = format!(r#"{{"detail":"rejected {KEY}"}}"#);
    for status in STATUSES {
        for method in METHODS {
            let error = call(method, raw_error(status, &body)).await.unwrap_err();
            assert_masked(&error, &format!("{method:?} {status}"));
        }
    }
}

#[tokio::test]
async fn a_message_over_512_characters_is_cut_to_512_ending_in_an_ellipsis() {
    let expected = format!("{}...", "a".repeat(509));
    for method in METHODS {
        let long = "a".repeat(600);
        let from_json = call(method, json_error(400, &long)).await.unwrap_err();
        assert_eq!(message_of(from_json), expected, "{method:?} json message");
        let from_raw = call(method, raw_error(400, &long)).await.unwrap_err();
        assert_eq!(message_of(from_raw), expected, "{method:?} raw body");
    }
}

#[tokio::test]
async fn the_cut_counts_characters_not_bytes() {
    let long = "é".repeat(600);
    for method in METHODS {
        let error = call(method, json_error(400, &long)).await.unwrap_err();
        assert_eq!(
            message_of(error),
            format!("{}...", "é".repeat(509)),
            "{method:?}"
        );
    }
}

#[tokio::test]
async fn a_message_of_512_characters_or_fewer_is_returned_whole() {
    for length in [1, 511, 512] {
        let message = "b".repeat(length);
        for method in METHODS {
            let from_json = call(method, json_error(400, &message)).await.unwrap_err();
            assert_eq!(message_of(from_json), message, "{method:?} json {length}");
            let from_raw = call(method, raw_error(400, &message)).await.unwrap_err();
            assert_eq!(message_of(from_raw), message, "{method:?} raw {length}");
        }
    }
}

#[tokio::test]
async fn a_key_across_the_cut_leaves_no_part_of_it() {
    let message = format!("{}{KEY}{}", "a".repeat(500), "b".repeat(100));
    for method in METHODS {
        let error = call(method, json_error(400, &message)).await.unwrap_err();
        let text = message_of(error);
        assert_eq!(text.chars().count(), 512, "{method:?}");
        assert!(text.ends_with("..."), "{method:?}");
        assert!(!text.contains(&KEY[..6]), "{method:?} kept part of the key");
    }
}

#[tokio::test]
async fn a_streamed_error_event_is_masked_whatever_its_kind() {
    let message = format!("invalid key {KEY}, again {KEY}");
    let kinds = [
        "invalid_request_error",
        "authentication_error",
        "overloaded_error",
        "api_error",
    ];
    for kind in kinds {
        for method in METHODS {
            let error = call(method, stream_error(kind, &message))
                .await
                .unwrap_err();
            let context = format!("{method:?} {kind}");
            assert_masked(&error, &context);
            for text in texts(&error) {
                assert_eq!(text.matches(REDACTED).count(), 2, "{context}: {text}");
            }
        }
    }
}

#[tokio::test]
async fn a_streamed_error_event_message_is_bounded() {
    let long = "a".repeat(600);
    for method in METHODS {
        let error = call(method, stream_error("invalid_request_error", &long))
            .await
            .unwrap_err();
        assert_eq!(
            message_of(error),
            format!("{}...", "a".repeat(509)),
            "{method:?}"
        );
    }
}

async fn assert_masked_permission_error(method: Method) {
    let reply = stream_error("permission_error", "invalid key permission");
    let error = call_with_key(method, reply, "permission")
        .await
        .unwrap_err();
    let ProviderError::AuthError(message) = error else {
        panic!("expected an auth error, got {error:?}");
    };
    assert_eq!(message, "invalid key <redacted>");
}

#[tokio::test]
async fn chat_preserves_the_streamed_permission_error_kind() {
    assert_masked_permission_error(Method::Chat).await;
}

#[tokio::test]
async fn chat_stream_preserves_the_streamed_permission_error_kind() {
    assert_masked_permission_error(Method::ChatStream).await;
}

async fn assert_bounded_streamed_server_error(method: Method) {
    let reply = stream_error("api_error", &"a".repeat(600));
    let error = call(method, reply).await.unwrap_err();
    let ProviderError::ServerError(message) = error else {
        panic!("expected a server error, got {error:?}");
    };
    assert_eq!(message.chars().count(), 512, "{message}");
    assert!(message.ends_with("..."), "{message}");
}

#[tokio::test]
async fn chat_bounds_the_whole_streamed_server_error() {
    assert_bounded_streamed_server_error(Method::Chat).await;
}

#[tokio::test]
async fn chat_stream_bounds_the_whole_streamed_server_error() {
    assert_bounded_streamed_server_error(Method::ChatStream).await;
}

#[derive(Default)]
struct EventText(String);

impl Visit for EventText {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<String>>>);

impl<S: Subscriber> Layer<S> for Events {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut text = EventText::default();
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }
}

fn rate_limited(message: &str) -> Reply {
    Reply {
        retry_after: Some("2"),
        ..json_error(429, message)
    }
}

#[tokio::test]
async fn the_log_line_for_an_upstream_error_omits_the_masked_text() {
    // Hold a second dispatch so the event callsites never cache an interest computed
    // for one thread's default alone.
    let _other_dispatch = Dispatch::new(Registry::default());
    let message = format!("invalid key {KEY}");
    for status in [400, 401, 429, 500, 529] {
        for method in METHODS {
            let events = Events::default();
            let dispatch = Dispatch::new(Registry::default().with(events.clone()));
            let reply = if status == 429 {
                rate_limited(&message)
            } else {
                json_error(status, &message)
            };
            call(method, reply)
                .with_subscriber(dispatch)
                .await
                .unwrap_err();

            let events = events.0.lock().unwrap();
            let context = format!("{method:?} {status}");
            let category = match status {
                429 => "rate_limit",
                500 | 529 => "server_error",
                _ => "client_error",
            };
            assert!(
                events.iter().any(|event| {
                    event.contains(&format!("status={status} "))
                        && event.contains(&format!("error_type={category:?} "))
                }),
                "{context} missing status or category: {events:?}"
            );
            assert!(
                events.iter().all(|event| {
                    !event.contains(KEY)
                        && !event.contains(REDACTED)
                        && !event.contains("invalid key")
                }),
                "{context} logged private upstream text: {events:?}"
            );
        }
    }
}

#[tokio::test]
async fn the_log_line_for_a_non_json_body_omits_the_masked_text() {
    let _other_dispatch = Dispatch::new(Registry::default());
    let body = format!("gateway rejected {KEY}");
    for status in [400, 500] {
        for method in METHODS {
            let events = Events::default();
            let dispatch = Dispatch::new(Registry::default().with(events.clone()));
            call(method, raw_error(status, &body))
                .with_subscriber(dispatch)
                .await
                .unwrap_err();

            let events = events.0.lock().unwrap();
            let context = format!("{method:?} {status}");
            let category = if status == 400 {
                "client_error"
            } else {
                "server_error"
            };
            assert!(
                events.iter().any(|event| {
                    event.contains(&format!("status={status} "))
                        && event.contains(&format!("error_type={category:?} "))
                }),
                "{context} missing status or category: {events:?}"
            );
            assert!(
                events.iter().all(|event| {
                    !event.contains(KEY)
                        && !event.contains(REDACTED)
                        && !event.contains("gateway rejected")
                }),
                "{context} logged private upstream text: {events:?}"
            );
        }
    }
}
