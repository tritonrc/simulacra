#![cfg(any(feature = "anthropic", feature = "openai"))]

mod support;

use serde_json::json;
use simulacra_provider::{Provider, ProviderError, ResolvedModel};
use support::{CannedResponse, FakeHttpClient, NullStreamSink, fresh_budget, user_message};

const KEY: &str = "s086-fixture-key";
const PAYLOAD: &str = "s086-private-provider-text";
const BODY: &str = "s086-private-body-bytes";

#[derive(Clone, Copy, Debug)]
enum Mode {
    Buffered,
    Streamed,
}

const MODES: [Mode; 2] = [Mode::Buffered, Mode::Streamed];
type ProviderAt = fn(&str) -> Box<dyn Provider>;

#[cfg(feature = "anthropic")]
fn messages_at(url: &str) -> Box<dyn Provider> {
    ResolvedModel::anthropic("claude-s086", KEY)
        .unwrap()
        .with_base_url(url)
        .unwrap()
        .agent()
}

#[cfg(feature = "openai")]
fn chat_completions_at(url: &str) -> Box<dyn Provider> {
    ResolvedModel::gateway("gateway/s086", KEY, url, None, None)
        .unwrap()
        .agent()
}

async fn rejected(
    provider_at: ProviderAt,
    mode: Mode,
    status: u16,
    retry_after: Option<u64>,
) -> ProviderError {
    let message = format!("{PAYLOAD} echoed {KEY}");
    let mut reply = if status == 503 {
        CannedResponse {
            status,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: format!("{BODY} {message}").into_bytes(),
        }
    } else {
        let error_type = if status == 429 {
            "rate_limit_error"
        } else {
            "invalid_request_error"
        };
        CannedResponse::json(
            status,
            json!({"type": "error", "error": {"type": error_type, "message": message}, "request_id": BODY}),
        )
    };
    if let Some(seconds) = retry_after {
        reply
            .headers
            .push(("retry-after".into(), seconds.to_string()));
    }

    let server = FakeHttpClient::new(reply);
    let provider = provider_at(&server.base_url());
    let messages = [user_message(PAYLOAD)];
    let mut budget = fresh_budget();
    let result = match mode {
        Mode::Buffered => provider.chat(&messages, &[], &mut budget).await,
        Mode::Streamed => {
            provider
                .as_streaming()
                .expect("adapter supports streaming")
                .chat_stream(&messages, &[], &mut budget, &NullStreamSink)
                .await
        }
    };
    assert_eq!(
        server.requests.lock().unwrap().len(),
        1,
        "{mode:?} {status}"
    );
    result.expect_err("fixture rejected the HTTP request")
}

async fn assert_retry_after(provider_at: ProviderAt, mode: Mode, seconds: u64, expected_ms: u64) {
    let error = rejected(provider_at, mode, 429, Some(seconds)).await;
    assert!(error.is_retryable(), "{mode:?} {error:?}");
    let ProviderError::RateLimit { retry_after_ms } = error else {
        panic!("{mode:?} expected rate limit, got {error:?}");
    };
    assert_eq!(retry_after_ms, Some(expected_ms), "{mode:?} {seconds}s");
}

async fn assert_typical_errors(provider_at: ProviderAt) {
    for mode in MODES {
        for status in [400, 503] {
            let error = rejected(provider_at, mode, status, None).await;
            assert_eq!(error.is_retryable(), status == 503, "{mode:?} {status}");
            let text = match (status, error) {
                (400, ProviderError::BadRequest(text))
                | (503, ProviderError::ServerError(text)) => text,
                (_, error) => panic!("{mode:?} {status}: unexpected classification {error:?}"),
            };
            let scrubbed = format!("{PAYLOAD} echoed <redacted>");
            let expected = if status == 503 {
                format!("{BODY} {scrubbed}")
            } else {
                scrubbed
            };
            assert_eq!(text, expected, "{mode:?} {status}");
        }
        assert_retry_after(provider_at, mode, 7, 7_000).await;
    }
}

#[cfg(feature = "anthropic")]
mod messages {
    use super::*;
    use std::fmt::Debug;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::instrument::WithSubscriber as _;
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Dispatch, Event, Level};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::{Layer, Registry};

    const FAILURES: [(u16, Level, &str); 3] = [
        (400, Level::ERROR, "client_error"),
        (429, Level::WARN, "rate_limit"),
        (503, Level::WARN, "server_error"),
    ];

    // Keep every visit, including multiple fields with the same name.
    #[derive(Default, Debug)]
    struct Fields(Vec<(&'static str, String)>);

    impl Fields {
        fn has(&self, name: &str, value: &str) -> bool {
            self.0
                .iter()
                .any(|(key, field)| *key == name && field == value)
        }
    }

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            self.0.push((field.name(), format!("{value:?}")));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push((field.name(), value.to_owned()));
        }

        fn record_bytes(&mut self, field: &Field, value: &[u8]) {
            self.0
                .push((field.name(), String::from_utf8_lossy(value).into_owned()));
        }
    }

    #[derive(Debug)]
    struct RecordedEvent {
        level: Level,
        in_chat: bool,
        fields: Fields,
    }

    #[derive(Default)]
    struct RecordedTelemetry {
        events: Vec<RecordedEvent>,
        span_fields: Fields,
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<RecordedTelemetry>>);

    impl Layer<Registry> for Capture {
        fn on_new_span(&self, attrs: &Attributes<'_>, _id: &Id, _ctx: Context<'_, Registry>) {
            if attrs.metadata().target().starts_with("simulacra_provider") {
                attrs.record(&mut self.0.lock().unwrap().span_fields);
            }
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, Registry>) {
            if ctx
                .span(id)
                .is_some_and(|span| span.metadata().target().starts_with("simulacra_provider"))
            {
                values.record(&mut self.0.lock().unwrap().span_fields);
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, Registry>) {
            if event.metadata().target().starts_with("simulacra_provider") {
                let mut fields = Fields::default();
                event.record(&mut fields);
                self.0.lock().unwrap().events.push(RecordedEvent {
                    level: *event.metadata().level(),
                    in_chat: ctx
                        .event_scope(event)
                        .is_some_and(|mut scope| scope.any(|span| span.name() == "chat")),
                    fields,
                });
            }
        }
    }

    async fn recorded_failure(mode: Mode, status: u16) -> RecordedTelemetry {
        let _other_dispatch = Dispatch::new(Registry::default());
        let capture = Capture::default();
        let dispatch = Dispatch::new(Registry::default().with(capture.clone()));
        rejected(messages_at, mode, status, (status == 429).then_some(7))
            .with_subscriber(dispatch)
            .await;
        std::mem::take(&mut *capture.0.lock().unwrap())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_failures_record_status_category_and_severity_in_chat_span() {
        for mode in MODES {
            for (status, level, category) in FAILURES {
                let events = recorded_failure(mode, status).await.events;
                let status_field = status.to_string();
                assert!(
                    events.iter().any(|event| {
                        event.in_chat
                            && event.level == level
                            && event.fields.has("error_type", category)
                            && event.fields.has("status", &status_field)
                    }),
                    "{mode:?} {status}: missing {level} {category} with status in chat span: {events:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_failures_keep_upstream_payload_out_of_event_and_span_fields() {
        for mode in MODES {
            for (status, _, category) in FAILURES {
                let RecordedTelemetry {
                    events,
                    span_fields,
                } = recorded_failure(mode, status).await;
                assert!(
                    events
                        .iter()
                        .any(|event| event.fields.has("error_type", category)),
                    "{mode:?} {status}: missing failure event"
                );
                assert!(
                    span_fields.has("gen_ai.operation.name", "chat"),
                    "{mode:?} {status}: missing chat span fields"
                );
                for marker in [KEY, PAYLOAD, BODY] {
                    let debug_bytes = format!("{:?}", marker.as_bytes());
                    for (key, value) in events
                        .iter()
                        .flat_map(|event| &event.fields.0)
                        .chain(&span_fields.0)
                    {
                        assert!(
                            !value.contains(marker)
                                && !value.contains(debug_bytes.trim_matches(['[', ']'])),
                            "{mode:?} {status}: {key} leaked {marker}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preserves_classification_scrubbing_and_typical_retry_after() {
        assert_typical_errors(messages_at).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn buffered_retry_after_overflow_saturates() {
        assert_retry_after(messages_at, Mode::Buffered, u64::MAX, u64::MAX).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn streamed_retry_after_overflow_saturates() {
        assert_retry_after(messages_at, Mode::Streamed, u64::MAX, u64::MAX).await;
    }
}

#[cfg(feature = "openai")]
mod chat_completions {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn preserves_classification_scrubbing_and_typical_retry_after() {
        assert_typical_errors(chat_completions_at).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn buffered_retry_after_overflow_saturates() {
        assert_retry_after(chat_completions_at, Mode::Buffered, u64::MAX, u64::MAX).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn streamed_retry_after_overflow_saturates() {
        assert_retry_after(chat_completions_at, Mode::Streamed, u64::MAX, u64::MAX).await;
    }
}
