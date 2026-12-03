use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::{Value, json};
use simulacra_types::{
    Message, Provider, ProviderError, ProviderResponse, ProviderStreamEvent, ProviderStreamSink,
    ResourceBudget, Role, StreamingProvider, ToolDefinition,
};
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber as _;
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use super::AnthropicProvider;
use super::client::{HttpClient, HttpResponse, HttpStreamSink};

const MODEL: &str = "claude-sonnet-4-20250514";
const TOOL: &str = "get_weather";
const DEFAULT_URL: &str = "https://api.anthropic.com/v1/messages";
const LOCAL_BASE_URL: &str = "http://127.0.0.1:8080";
const LOCAL_URL: &str = "http://127.0.0.1:8080/v1/messages";
const GATEWAY_BASE_URL: &str = "https://gateway.example/anthropic";
const GATEWAY_URL: &str = "https://gateway.example/anthropic/v1/messages";

const TOOL_REPLY: &[u8] = br#"{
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

const STREAM_REPLY: &[u8] = br#"event: message_start
data: {"type":"message_start","message":{"id":"msg_stream","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[],"stop_reason":null,"usage":{"input_tokens":37,"output_tokens":0}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Denver is sunny."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}

event: message_stop
data: {"type":"message_stop"}

"#;

#[derive(Debug, Clone, Copy)]
enum Method {
    Chat,
    ChatStream,
    ChatForcingTool,
}

const METHODS: [Method; 3] = [Method::Chat, Method::ChatStream, Method::ChatForcingTool];

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Buffered,
    Streaming,
}

struct RecordedRequest {
    entry: Entry,
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
}

struct RecordingHttpClient {
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    method: Method,
}

impl RecordingHttpClient {
    fn record(&self, entry: Entry, url: &str, headers: &[(String, String)], body: &[u8]) {
        self.requests.lock().unwrap().push(RecordedRequest {
            entry,
            url: url.to_owned(),
            headers: headers.to_vec(),
            body: serde_json::from_slice(body).expect("valid Anthropic request JSON"),
        });
    }

    fn reply(&self) -> HttpResponse {
        let (content_type, body) = match self.method {
            Method::ChatStream => ("text/event-stream", STREAM_REPLY),
            Method::Chat | Method::ChatForcingTool => ("application/json", TOOL_REPLY),
        };
        HttpResponse {
            status: 200,
            headers: HashMap::from([("content-type".into(), content_type.into())]),
            body: body.to_vec(),
        }
    }
}

impl HttpClient for RecordingHttpClient {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + '_>> {
        self.record(Entry::Buffered, url, headers, body);
        Box::pin(async move { Ok(self.reply()) })
    }

    fn post_stream<'a>(
        &'a self,
        url: &'a str,
        headers: &'a [(String, String)],
        body: &'a [u8],
        sink: &'a mut dyn HttpStreamSink,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, ProviderError>> + Send + 'a>> {
        self.record(Entry::Streaming, url, headers, body);
        Box::pin(async move {
            let response = self.reply();
            sink.begin(response.status, &response.headers)?;
            sink.chunk(&response.body)?;
            Ok(response)
        })
    }
}

struct IgnoreEvents;

impl ProviderStreamSink for IgnoreEvents {
    fn emit(&self, _event: ProviderStreamEvent) {}
}

async fn call(
    method: Method,
    base_url: Option<&str>,
) -> (
    Result<ProviderResponse, ProviderError>,
    Vec<RecordedRequest>,
) {
    call_with_used_tokens(method, base_url, 25).await
}

async fn call_with_used_tokens(
    method: Method,
    base_url: Option<&str>,
    used_tokens: u64,
) -> (
    Result<ProviderResponse, ProviderError>,
    Vec<RecordedRequest>,
) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let client = RecordingHttpClient {
        requests: Arc::clone(&requests),
        method,
    };
    let mut provider = AnthropicProvider::with_http_client("fixture-key", MODEL, Box::new(client))
        .with_prompt_caching();
    if let Some(base_url) = base_url {
        provider = provider.with_base_url(base_url);
    }
    let messages = [Message {
        role: Role::User,
        content: "What is the weather in Denver?".into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }];
    let tools = [ToolDefinition {
        name: TOOL.into(),
        description: "Get the weather for a city".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"]
        }),
    }];
    let mut budget = ResourceBudget::new(1000, 0, Decimal::ZERO, 0);
    budget.used_tokens = used_tokens;
    let result = match method {
        Method::Chat => provider.chat(&messages, &tools, &mut budget).await,
        Method::ChatStream => {
            provider
                .chat_stream(&messages, &tools, &mut budget, &IgnoreEvents)
                .await
        }
        Method::ChatForcingTool => {
            provider
                .chat_forcing_tool(&messages, &tools, &mut budget, TOOL)
                .await
        }
    };
    let recorded = std::mem::take(&mut *requests.lock().unwrap());
    (result, recorded)
}

async fn successful_request(method: Method, base_url: Option<&str>) -> RecordedRequest {
    let (result, mut requests) = call(method, base_url).await;
    assert!(result.is_ok(), "{method:?} failed: {result:?}");
    assert_eq!(requests.len(), 1, "{method:?} request count");
    requests.pop().unwrap()
}

async fn assert_request_urls(base_url: Option<&str>, expected: &str) {
    let mut urls = Vec::new();
    for method in METHODS {
        urls.push(successful_request(method, base_url).await.url);
    }
    assert_eq!(urls, [expected; 3], "request URLs in {METHODS:?} order");
}

#[tokio::test]
async fn all_methods_post_to_the_default_endpoint() {
    assert_request_urls(None, DEFAULT_URL).await;
}

#[tokio::test]
async fn all_methods_post_to_the_configured_endpoint() {
    assert_request_urls(Some(LOCAL_BASE_URL), LOCAL_URL).await;
}

#[tokio::test]
async fn all_methods_preserve_the_base_url_path() {
    assert_request_urls(Some(GATEWAY_BASE_URL), GATEWAY_URL).await;
}

#[tokio::test]
async fn all_methods_join_a_gateway_path_with_a_single_slash() {
    assert_request_urls(Some("https://gateway.example/anthropic/"), GATEWAY_URL).await;
    assert_request_urls(Some("https://gateway.example/anthropic//"), GATEWAY_URL).await;
}

#[tokio::test]
async fn all_methods_join_a_bare_host_with_a_single_slash() {
    assert_request_urls(Some("http://127.0.0.1:8080/"), LOCAL_URL).await;
}

#[tokio::test]
async fn all_methods_preserve_headers_and_json_when_the_endpoint_changes() {
    let mut configured_urls = Vec::new();
    for method in METHODS {
        let default = successful_request(method, None).await;
        let configured = successful_request(method, Some(LOCAL_BASE_URL)).await;
        assert!(
            default.headers.iter().any(|(name, _)| name == "x-api-key"),
            "{method:?} sends x-api-key"
        );
        assert_eq!(configured.headers, default.headers, "{method:?} headers");
        assert_eq!(configured.body, default.body, "{method:?} JSON body");
        configured_urls.push(configured.url);
    }
    // Equal requests alone could also mean the configured endpoint was ignored.
    assert_eq!(
        configured_urls, [LOCAL_URL; 3],
        "configured request URLs in {METHODS:?} order"
    );
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ChatFields {
    otel_name: Option<String>,
    address: Option<String>,
    port: Option<u64>,
}

impl Visit for ChatFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "otel.name" => self.otel_name = Some(value.to_owned()),
            "server.address" => self.address = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "server.port" {
            self.port = Some(value);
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

async fn assert_span_endpoints(base_url: Option<&str>, address: &str, port: u64) {
    // With a single registered dispatch, a parallel test without a subscriber can cache
    // inactive interest when it first reaches the provider's span callsite.
    let _other_dispatch = Dispatch::new(Registry::default());
    let mut captured = Vec::new();
    for method in METHODS {
        let spans = ChatSpans::default();
        let dispatch = Dispatch::new(Registry::default().with(spans.clone()));
        // The provider creates the span before returning its future, so scope the entire call.
        successful_request(method, base_url)
            .with_subscriber(dispatch)
            .await;
        let fields = std::mem::take(&mut *spans.0.lock().unwrap());
        assert_eq!(fields.len(), 1, "{method:?} chat span count");
        captured.push(fields.into_values().next().unwrap());
    }
    let expected = METHODS.map(|_| ChatFields {
        otel_name: Some(format!("chat {MODEL}")),
        address: Some(address.to_owned()),
        port: Some(port),
    });
    assert_eq!(captured, expected, "chat span fields in {METHODS:?} order");
}

#[tokio::test]
async fn all_methods_trace_the_default_endpoint() {
    assert_span_endpoints(None, "api.anthropic.com", 443).await;
}

#[tokio::test]
async fn all_methods_trace_the_configured_host_and_explicit_port() {
    assert_span_endpoints(Some(LOCAL_BASE_URL), "127.0.0.1", 8080).await;
}

#[tokio::test]
async fn all_methods_trace_the_gateway_host_and_default_https_port() {
    assert_span_endpoints(Some(GATEWAY_BASE_URL), "gateway.example", 443).await;
}

#[tokio::test]
async fn all_methods_trace_the_http_default_port() {
    assert_span_endpoints(Some("http://gateway.example"), "gateway.example", 80).await;
}

#[tokio::test]
async fn all_methods_keep_the_base_url_query_after_the_joined_path() {
    assert_request_urls(
        Some("https://gateway.example/anthropic?api-version=1"),
        "https://gateway.example/anthropic/v1/messages?api-version=1",
    )
    .await;
    assert_request_urls(
        Some("https://gateway.example/anthropic/?api-version=1"),
        "https://gateway.example/anthropic/v1/messages?api-version=1",
    )
    .await;
}

#[tokio::test]
async fn all_methods_append_v1_messages_even_to_a_base_url_ending_in_v1() {
    let expected = "https://gateway.example/v1/v1/messages";
    assert_request_urls(Some("https://gateway.example/v1"), expected).await;
    assert_request_urls(Some("https://gateway.example/v1/"), expected).await;
}

#[tokio::test]
async fn chat_stream_posts_through_the_streaming_call_and_the_others_through_the_buffered_call() {
    for method in METHODS {
        let request = successful_request(method, Some(LOCAL_BASE_URL)).await;
        let expected = match method {
            Method::ChatStream => Entry::Streaming,
            Method::Chat | Method::ChatForcingTool => Entry::Buffered,
        };
        assert_eq!(request.entry, expected, "{method:?} entry point");
        assert_eq!(request.url, LOCAL_URL, "{method:?} URL");
    }
}

#[tokio::test]
async fn all_methods_post_to_an_ipv6_endpoint_in_brackets() {
    assert_request_urls(Some("http://[::1]:8080"), "http://[::1]:8080/v1/messages").await;
}

#[tokio::test]
async fn all_methods_trace_an_ipv6_host_without_brackets() {
    assert_span_endpoints(Some("http://[::1]:8080"), "::1", 8080).await;
}

async fn assert_rejected(base_url: &str, credentials: &[&str]) {
    let mut outcomes = Vec::new();
    for method in METHODS {
        let (result, requests) = call(method, Some(base_url)).await;
        outcomes.push((method, result, requests.len()));
    }
    for (method, result, request_count) in outcomes {
        assert!(
            matches!(&result, Err(ProviderError::Other(_))),
            "{method:?} must return ProviderError::Other (recorded {request_count} requests)"
        );
        assert_eq!(request_count, 0, "{method:?} request count");
        let message = result.unwrap_err().to_string();
        assert!(
            credentials
                .iter()
                .all(|credential| !message.contains(credential)),
            "{method:?} leaked credentials in the error"
        );
    }
}

#[tokio::test]
async fn all_methods_reject_a_malformed_base_url_before_posting() {
    assert_rejected("not a url", &[]).await;
}

#[tokio::test]
async fn all_methods_reject_and_redact_a_user_name_and_password() {
    assert_rejected(
        "https://user:secret-pass@gateway.example",
        &["user:", "secret-pass"],
    )
    .await;
}

#[tokio::test]
async fn all_methods_reject_and_redact_a_user_name_without_a_password() {
    assert_rejected("https://fixture-user@gateway.example", &["fixture-user"]).await;
}

#[tokio::test]
async fn all_methods_reject_and_redact_a_password_without_a_user_name() {
    assert_rejected("https://:secret-pass@gateway.example", &["secret-pass"]).await;
}

#[tokio::test]
async fn all_methods_reject_an_ftp_base_url_before_posting() {
    assert_rejected("ftp://gateway.example", &[]).await;
}

#[tokio::test]
async fn all_methods_reject_a_websocket_base_url_before_posting() {
    assert_rejected("ws://gateway.example:8080", &[]).await;
}

#[tokio::test]
async fn all_methods_reject_a_file_base_url_before_posting() {
    assert_rejected("file:///tmp/x", &[]).await;
}

#[tokio::test]
async fn an_exhausted_budget_wins_over_a_malformed_base_url() {
    for method in METHODS {
        let (result, requests) = call_with_used_tokens(method, Some("not a url"), 1000).await;
        assert!(
            matches!(&result, Err(ProviderError::BudgetExhausted(_))),
            "{method:?}: {result:?}"
        );
        assert!(requests.is_empty(), "{method:?} request count");
    }
}
