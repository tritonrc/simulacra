//! S096 through the production Chat Completions HTTP transport.

use std::{sync::Mutex, time::Duration};

use serde_json::{Value, json};
use simulacra_provider::{
    AuthStyle, OpenAiConfig, OpenAiProvider, OutputCapField, Provider, ProviderError,
    ProviderFailure, ProviderResponse, ResolvedModel, provider_failure,
};
use simulacra_types::{ProviderStreamEvent, ProviderStreamSink};

use super::native::{HARD_QUOTA_CODES, assert_hard_quota, assert_throttle, has_field};
use super::native_telemetry;
use super::quota_body::{
    CAP, CONFLICTING_FIELDS, POSITIONAL_ENVELOPE, POSITIONAL_ERROR, QUOTA, RETRY_AFTER,
    assert_body_deadline, chunked_quota, padded_quota, with_429_body,
};
use super::support::{
    CannedResponse, FakeHttpClient, fresh_budget, success_response_json, user_message,
};

const MODEL: &str = "vendor/s096-model";
const KEY: &str = "s096-test-credential";
const EXTRA: &str = "s096-test-extra-header";
const DIAGNOSTIC: &str = "s096-private-diagnostic";
const BODY_MARKER: &str = "s096-private-body";
const SSE: &str = concat!(
    "data: {\"id\":\"s096-private-body\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

#[derive(Clone, Copy, Debug)]
enum Client {
    Legacy,
    Bound,
}

const CLIENTS: [Client; 2] = [Client::Legacy, Client::Bound];

impl Client {
    fn at(self, url: &str) -> Box<dyn Provider> {
        let base = format!("{url}/gateway/v1");
        match self {
            Self::Legacy => Box::new(OpenAiProvider::with_config(
                OpenAiConfig::new(base, KEY, MODEL)
                    .with_auth_style(AuthStyle::Header("api-key".into()))
                    .with_extra_headers(vec![("x-gateway-key".into(), EXTRA.into())])
                    .with_output_cap_field(OutputCapField::MaxTokens),
            )),
            Self::Bound => {
                let binding = ResolvedModel::gateway(MODEL, KEY, &base, None, None).unwrap();
                assert_eq!(binding.provider_name(), "openai_gateway");
                binding.agent()
            }
        }
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<ProviderStreamEvent>>);

impl ProviderStreamSink for Events {
    fn emit(&self, event: ProviderStreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

async fn call(
    client: Client,
    url: &str,
    stream: bool,
) -> (
    Result<ProviderResponse, ProviderError>,
    Vec<ProviderStreamEvent>,
) {
    let provider = client.at(url);
    let messages = [user_message("Hello")];
    let mut budget = fresh_budget();
    let sink = Events::default();
    let result = if stream {
        provider
            .as_streaming()
            .unwrap()
            .chat_stream(&messages, &[], &mut budget, &sink)
            .await
    } else {
        provider.chat(&messages, &[], &mut budget).await
    };
    (result, sink.0.into_inner().unwrap())
}

async fn rejected(client: Client, url: &str, stream: bool) -> ProviderError {
    let (result, events) = call(client, url, stream).await;
    assert!(
        events.is_empty(),
        "{client:?} stream={stream}: unexpected events"
    );
    result.expect_err("the upstream rejected the request")
}

fn quota_reply(code: &str, kind: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "error": {"code": code, "type": kind, "param": null, "message": format!("{DIAGNOSTIC} {KEY} {EXTRA}")},
        "request_id": BODY_MARKER
    }))
    .unwrap()
}

fn json_429(body: impl Into<Vec<u8>>) -> CannedResponse {
    CannedResponse {
        status: 429,
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("retry-after".into(), "2".into()),
        ],
        body: body.into(),
    }
}

async fn check_429(
    client: Client,
    stream: bool,
    response: CannedResponse,
    hard_limit: bool,
) -> ProviderError {
    native_telemetry::install();
    let server = FakeHttpClient::new(response);
    let url = server.base_url();
    let (error, recorded) = native_telemetry::capture(tokio::time::timeout(
        Duration::from_secs(5),
        rejected(client, &url, stream),
    ))
    .await;
    let error = error.expect("loopback reply");
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    let failure = provider_failure(&error);
    let rendered = format!("{error:?} {error} {failure:?} {failure}");
    let markers = [KEY, EXTRA, DIAGNOSTIC, BODY_MARKER];
    for marker in markers {
        assert!(!rendered.contains(marker), "429 error leaked {marker}");
    }
    recorded.assert_response_metadata_private(&markers, "gateway HTTP 429");
    let span = recorded.chat_span(MODEL);
    assert!(has_field(span, "gen_ai.provider.name", "openai"), "{span}");
    let mut events = recorded.logs().lines().filter(|line| {
        line.contains("simulacra_provider::openai")
            && matches!(line.split_whitespace().next(), Some("WARN" | "ERROR"))
    });
    let event = events.next().expect("gateway must log its HTTP 429");
    assert!(events.next().is_none(), "one error event per HTTP attempt");
    assert!(has_field(event, "status", "429"), "{event}");
    let (level, category) = if hard_limit {
        ("ERROR", "client_error")
    } else {
        ("WARN", "server_error")
    };
    assert_eq!(event.split_whitespace().next(), Some(level), "{event}");
    assert!(has_field(event, "error_type", category), "{event}");
    error
}

#[tokio::test]
async fn gateway_429_exact_account_codes_are_permanent_for_both_clients_and_paths() {
    for client in CLIENTS {
        for stream in [false, true] {
            for &code in HARD_QUOTA_CODES {
                for kind in [code, "rate_limit_error"] {
                    let case = format!("{client:?} stream={stream} code={code} type={kind}");
                    let reply = json_429(quota_reply(code, kind));
                    let error = check_429(client, stream, reply, true).await;
                    assert_hard_quota(error, &case);
                }
            }
        }
    }
}

#[tokio::test]
async fn gateway_429_requires_complete_json_with_one_explicit_account_code() {
    let invalid = [
        r#"{"error":{"code":"insufficient_quota_extra"}}"#,
        r#"{"error":{"code":"Insufficient_quota"}}"#,
        r#"{"error":{"code":17}}"#,
        r#"{"error":{"type":"insufficient_quota"}}"#,
        r#"{"error":{"message":"insufficient_quota"}}"#,
        r#"{"error":{"code":"rate_limit_exceeded","type":"insufficient_quota"}}"#,
        r#"[{"error":{"code":"insufficient_quota"}}]"#,
        r#"{"error":[{"code":"insufficient_quota"}]}"#,
        POSITIONAL_ENVELOPE,
        POSITIONAL_ERROR,
        r#"{"error":{"code":"insufficient_quota","code":"insufficient_quota"}}"#,
        r#"{"error":{"code":"insufficient_quota"}"#,
        r#"{"error":{"code":"insufficient_quota"}}junk"#,
    ];
    for stream in [false, true] {
        for body in invalid.into_iter().chain(CONFLICTING_FIELDS) {
            let reply = json_429(body.as_bytes());
            let error = check_429(Client::Bound, stream, reply, false).await;
            assert_throttle(error, RETRY_AFTER, body);
        }
        let reply = json_429(quota_reply("rate_limit_exceeded", "rate_limit_error"));
        let error = check_429(Client::Legacy, stream, reply, false).await;
        assert_throttle(
            error,
            RETRY_AFTER,
            "ordinary throttle with private diagnostics",
        );
    }
}

#[tokio::test]
async fn gateway_429_never_emits_sse_deltas_and_keeps_retry_after() {
    for stream in [false, true] {
        for (header, delay) in [
            (None, None),
            (Some("invalid"), None),
            (Some("7"), Some(7_000)),
        ] {
            let mut reply = CannedResponse::sse(SSE.as_bytes().to_vec());
            reply.status = 429;
            if let Some(value) = header {
                reply.headers.push(("retry-after".into(), value.into()));
            }
            let error = check_429(Client::Legacy, stream, reply, false).await;
            assert_throttle(error, delay, "SSE-shaped HTTP rejection");
        }
    }
}

async fn gateway_wire_429(
    stream: bool,
    framing: &str,
    body: &[u8],
    eof: bool,
    drip: &[u8],
) -> (ProviderError, Duration) {
    with_429_body(framing, body, eof, drip, |url| async move {
        rejected(Client::Bound, &url, stream).await
    })
    .await
}

#[tokio::test]
async fn gateway_429_enforces_inclusive_declared_and_chunked_body_cap() {
    for stream in [false, true] {
        for size in [CAP, CAP + 1] {
            for (framing, body) in [
                (format!("Content-Length: {size}"), padded_quota(size)),
                ("Transfer-Encoding: chunked".into(), chunked_quota(size)),
            ] {
                let case = format!("stream={stream} {framing} size={size}");
                let (error, _) = gateway_wire_429(stream, &framing, &body, true, b"").await;
                if size == CAP {
                    assert_hard_quota(error, &case);
                } else {
                    assert_throttle(error, RETRY_AFTER, &case);
                }
            }
        }
    }
}

#[tokio::test]
async fn gateway_429_oversized_declaration_needs_no_body() {
    let framing = format!("Content-Length: {}", CAP + 1);
    for stream in [false, true] {
        let (error, elapsed) = gateway_wire_429(stream, &framing, b"", false, b"").await;
        assert_throttle(error, RETRY_AFTER, "oversized declaration");
        assert!(
            elapsed < Duration::from_secs(2),
            "waited for the body: {elapsed:?}"
        );
    }
}

#[tokio::test]
async fn gateway_429_interrupted_read_preserves_delay_even_with_parseable_prefix() {
    let framing = format!("Content-Length: {}", QUOTA.len() + 1);
    for stream in [false, true] {
        let (error, _) = gateway_wire_429(stream, &framing, QUOTA, true, b"").await;
        assert_throttle(error, RETRY_AFTER, "interrupted quota body");
    }
}

#[tokio::test]
async fn gateway_429_uses_one_deadline_for_stalled_and_dripping_bodies() {
    for stream in [false, true] {
        let framing = format!("Content-Length: {}", QUOTA.len());
        let prefix = &QUOTA[..QUOTA.len() - 1];
        let (error, _) = gateway_wire_429(stream, &framing, prefix, false, b"}").await;
        assert_hard_quota(error, "quota body completed before the deadline");

        let framing = format!("Content-Length: {}", QUOTA.len() + 1);
        let (error, elapsed) = gateway_wire_429(stream, &framing, QUOTA, false, b"").await;
        assert_throttle(error, RETRY_AFTER, "stalled quota body");
        assert_body_deadline(elapsed);

        // The dripping body becomes valid JSON after five 700 ms gaps.
        let tail = b"    }";
        let framing = format!("Content-Length: {}", prefix.len() + tail.len());
        let (error, _) = gateway_wire_429(stream, &framing, prefix, false, tail).await;
        assert_throttle(
            error,
            RETRY_AFTER,
            "quota body past the whole-body deadline",
        );
    }
}

#[tokio::test]
async fn gateway_success_preserves_request_and_response_contract() {
    native_telemetry::install();
    for client in CLIENTS {
        for stream in [false, true] {
            let response = if stream {
                CannedResponse::sse(SSE.as_bytes().to_vec())
            } else {
                CannedResponse::json(200, success_response_json("stop"))
            };
            let server = FakeHttpClient::new(response);
            let (result, events) = call(client, &server.base_url(), stream).await;
            let response = result.unwrap();
            assert_eq!(response.message.content, "hi");
            if stream {
                assert_eq!(
                    events,
                    [ProviderStreamEvent::TextDelta { text: "hi".into() }]
                );
                assert_eq!(response.provider_response_id.as_deref(), Some(BODY_MARKER));
            } else {
                assert!(events.is_empty());
                assert_eq!(
                    response.provider_response_id.as_deref(),
                    Some("chatcmpl_compat")
                );
            }
            assert_eq!(server.requests.lock().unwrap().len(), 1);
            let request = server.first_request();
            assert_eq!(request.path, "/gateway/v1/chat/completions");
            assert_eq!(request.headers["content-type"], "application/json");
            let cap_field = match client {
                Client::Legacy => {
                    assert_eq!(request.headers["api-key"], KEY);
                    assert_eq!(request.headers["x-gateway-key"], EXTRA);
                    "max_tokens"
                }
                Client::Bound => {
                    assert_eq!(request.headers["authorization"], format!("Bearer {KEY}"));
                    "max_completion_tokens"
                }
            };
            let mut expected = json!({
                "model": MODEL,
                "messages": [{"role": "user", "content": "Hello"}],
                "stream": true,
                "stream_options": {"include_usage": true}
            });
            expected[cap_field] = json!(fresh_budget().max_tokens);
            let actual: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(actual, expected);
        }
    }
}

#[tokio::test]
async fn gateway_non_429_status_send_and_read_failures_keep_their_semantics() {
    for stream in [false, true] {
        for status in [400, 503] {
            let server = FakeHttpClient::new(CannedResponse {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: quota_reply("insufficient_quota", "rate_limit_error"),
            });
            let error = rejected(Client::Bound, &server.base_url(), stream).await;
            assert_eq!(error.is_retryable(), status == 503);
            match (status, error) {
                (400, ProviderError::BadRequest(text))
                | (503, ProviderError::ServerError(text)) => {
                    assert_eq!(text, format!("{DIAGNOSTIC} <redacted> {EXTRA}"));
                }
                (_, error) => panic!("unexpected non-429 error: {error:?}"),
            }
        }

        let mut response = CannedResponse::sse(b": keep-alive\n\n".to_vec());
        response
            .headers
            .push(("content-length".into(), "1024".into()));
        let server = FakeHttpClient::new(response);
        let error = rejected(Client::Bound, &server.base_url(), stream).await;
        let part = if stream { "chunk" } else { "body" };
        assert!(
            matches!(&error, ProviderError::Other(text) if text.starts_with(&format!("failed to read response {part}: ")))
        );
        assert_eq!(provider_failure(&error), ProviderFailure::Transport);
        assert!(!error.is_retryable());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let close_before_headers = async {
            let (socket, _) = listener.accept().await.unwrap();
            socket.readable().await.unwrap();
        };
        let (error, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(rejected(Client::Bound, &url, stream), close_before_headers)
        })
        .await
        .expect("connection closes before response headers");
        assert!(matches!(error, ProviderError::Transport(_)), "{error:?}");
        assert!(error.is_retryable());
    }
}
