#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
#[path = "support/native_telemetry.rs"]
#[expect(dead_code, reason = "Error calls have no successful usage to assert")]
mod native_telemetry;
#[cfg(feature = "openai")]
#[path = "provider_failures/quota_body.rs"]
mod quota_body;
mod support;

use simulacra_provider::{ProviderError, ProviderFailure as Failure, provider_failure};
use support::fresh_budget;

const RAW: &str = "private-upstream-detail-079";
const WORKSPACE_QUOTA: &str = "You have reached your specified workspace API usage limits.";
const ACCOUNT_QUOTA: &str = "You have reached your specified API usage limits.";
const RESET_SUFFIX: &str = " You will regain access on 2028-02-29 at 07:05 UTC.";

fn assert_safe_explanation(failure: &Failure) {
    assert!(!format!("{failure:?}").contains(RAW));
    let explanation = failure.to_string();
    assert!(!explanation.trim().is_empty());
    assert!(!explanation.contains(RAW));
}

fn assert_category(error: &ProviderError, expected: Failure, retryable: bool) {
    use std::mem::discriminant;

    let failure = provider_failure(error);
    assert_eq!(discriminant(&failure), discriminant(&expected), "{error}");
    assert_eq!(error.is_retryable(), retryable, "{error:?}");
    assert_safe_explanation(&failure);
}

fn assert_timed_quota(error: &ProviderError) {
    let failure = provider_failure(error);
    let Failure::UsageLimit {
        resumes_at: Some(at),
    } = &failure
    else {
        panic!("expected a quota reset time for {error}");
    };
    assert_eq!(at.to_string(), "2028-02-29 07:05:00");
    assert!(!error.is_retryable());
    assert_safe_explanation(&failure);
    assert!(!failure.to_string().contains("You have reached"));
}

#[test]
fn typed_errors_keep_retry_policy_and_have_safe_explanations() {
    use Failure::*;

    let mut budget = fresh_budget();
    budget.used_tokens = budget.max_tokens;
    let malformed = ProviderError::MalformedToolInput {
        tool_name: RAW.into(),
        raw_len: 17,
    };
    let cases = [
        (ProviderError::AuthError(RAW.into()), Auth, false),
        (ProviderError::BadRequest(RAW.into()), BadRequest, false),
        (malformed, BadRequest, false),
        (budget.check_budget().unwrap_err().into(), Budget, false),
        (ProviderError::Overloaded(RAW.into()), Overloaded, true),
        (ProviderError::ServerError(RAW.into()), Server, true),
        (ProviderError::Transport(RAW.into()), Transport, true),
        (ProviderError::Other(RAW.into()), Other, false),
    ];
    for (error, expected, retryable) in cases {
        assert_category(&error, expected, retryable);
    }
    for retry_after_ms in [None, Some(1_700)] {
        let error = ProviderError::RateLimit { retry_after_ms };
        let failure = provider_failure(&error);
        assert_eq!(failure, RateLimit { retry_after_ms });
        assert!(error.is_retryable());
        assert_safe_explanation(&failure);
    }
}

#[test]
fn only_exact_adapter_read_prefixes_classify_as_permanent_transport() {
    for part in ["response body", "response chunk"] {
        let text = format!("failed to read {part}: {RAW}");
        assert_category(
            &ProviderError::Other(text.clone()),
            Failure::Transport,
            false,
        );
        assert_category(&ProviderError::BadRequest(text), Failure::BadRequest, false);

        for text in [
            format!("note: failed to read {part}: {RAW}"),
            format!("failed to read {part}s: {RAW}"),
            format!("failed to read {part}:{RAW}"),
        ] {
            assert_category(&ProviderError::Other(text), Failure::Other, false);
        }
    }
}

#[test]
fn quota_prefixes_accept_only_an_exact_valid_utc_timestamp() {
    for prefix in [WORKSPACE_QUOTA, ACCOUNT_QUOTA] {
        let text = format!("{prefix}{RESET_SUFFIX}");
        assert_timed_quota(&ProviderError::BadRequest(text.clone()));
        assert_category(&ProviderError::Other(text.clone()), Failure::Other, false);
        assert_category(&ProviderError::ServerError(text), Failure::Server, true);

        for suffix in [
            "",
            " You will regain access on 28-02-29 at 07:05 UTC.",
            " You will regain access on +028-02-29 at 07:05 UTC.",
            " You will regain access on 2028-2-29 at 07:05 UTC.",
            " You will regain access on 2028-02-29 at 7:05 UTC.",
            " You will regain access on 2028- 2-29 at 07:05 UTC.",
            " You will regain access on 2028-02-29 at  7:05 UTC.",
            " You will regain access on 2027-02-29 at 07:05 UTC.",
            " You will regain access on 2028-02-29 at 24:00 UTC.",
            " You will regain access on 2028-02-29 at 23:59:60 UTC.",
            " You will regain access on 2028-02-29 at 23:60 UTC.",
            " You will regain access on 2028-02-29 at 07:05 GMT.",
            " You will regain access on 2028-02-29 at 07:05 UTC. trailing junk",
            " You will regain access on 2028-02-29 at 07:05 UTC.\n",
        ] {
            let error = ProviderError::BadRequest(format!("{prefix}{suffix}"));
            let failure = provider_failure(&error);
            assert!(
                matches!(failure, Failure::UsageLimit { resumes_at: None }),
                "{error}"
            );
        }
        for text in [
            format!(" {prefix}"),
            prefix.trim_end_matches('.').to_owned(),
            prefix.to_lowercase(),
        ] {
            assert_category(&ProviderError::BadRequest(text), Failure::BadRequest, false);
        }
    }
}

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
mod native {
    use super::*;
    use serde_json::json;
    use simulacra_provider::ModelRef;
    use std::time::Duration;
    use support::{CannedResponse, FakeHttpClient, NullStreamSink, user_message};

    const KEY: &str = "test-credential-079";
    #[cfg(feature = "anthropic")]
    const ANTHROPIC: &str = "anthropic/claude-sonnet-5-6";
    #[cfg(feature = "openai")]
    pub(super) const OPENAI: &str = "openai/gpt-5";
    #[cfg(feature = "openai")]
    const GATEWAY: &str = "gateway/gpt-5";
    #[cfg(feature = "openai")]
    const HARD_QUOTA_CODES: &[&str] = &[
        "insufficient_quota",
        "credit_balance_exhausted",
        "organization_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "api_key_spend_limit_exceeded",
        "organization_usage_limit_exceeded",
    ];
    #[cfg(feature = "gemini")]
    const GEMINI: &str = "gemini/gemini-3-flash-preview";
    const MODELS: &[&str] = &[
        #[cfg(feature = "anthropic")]
        ANTHROPIC,
        #[cfg(feature = "openai")]
        OPENAI,
        #[cfg(feature = "gemini")]
        GEMINI,
    ];

    pub(super) async fn call(model: &str, url: &str, stream: bool) -> ProviderError {
        native_telemetry::install();
        let resolved = match model {
            #[cfg(feature = "openai")]
            GATEWAY => simulacra_provider::ResolvedModel::gateway("gpt-5", KEY, url, None, None),
            _ => model
                .parse::<ModelRef>()
                .unwrap()
                .bind(KEY)
                .unwrap()
                .with_base_url(url),
        };
        let agent = resolved.unwrap().agent();
        let messages = [user_message("Hello")];
        let mut budget = fresh_budget();
        let result = if stream {
            agent
                .as_streaming()
                .expect("native streaming")
                .chat_stream(&messages, &[], &mut budget, &NullStreamSink)
                .await
        } else {
            agent.chat(&messages, &[], &mut budget).await
        };
        result.expect_err("the fixture supplies no successful response")
    }

    async fn call_once(model: &str, response: CannedResponse, stream: bool) -> ProviderError {
        let fake = FakeHttpClient::new(response);
        let url = fake.base_url();
        let error = tokio::time::timeout(Duration::from_secs(5), call(model, &url, stream))
            .await
            .expect("loopback response");
        assert_eq!(fake.requests.lock().unwrap().len(), 1, "{model}");
        error
    }

    async fn call_with_safe_telemetry(
        model: &str,
        response: CannedResponse,
        stream: bool,
    ) -> ProviderError {
        let (error, recorded) = native_telemetry::capture(call_once(model, response, stream)).await;
        let (failure, classification) =
            native_telemetry::capture(async { provider_failure(&error) }).await;
        assert!(
            classification.logs().is_empty(),
            "classification emitted an event"
        );
        assert_safe_explanation(&failure);
        assert!(!format!("{failure:?} {failure} {error:?} {error}").contains(KEY));

        let logs = recorded.logs();
        assert!(logs.contains("gen_ai.provider.name="), "{model}: {logs}");
        let level = if error.is_retryable() {
            "WARN"
        } else {
            "ERROR"
        };
        assert!(
            logs.lines()
                .any(|line| line.split_whitespace().next() == Some(level)),
            "{model}, stream={stream}, expected {level}: {logs}"
        );
        assert!(!logs.contains(KEY), "{model}, stream={stream}");
        assert!(!logs.contains(RAW), "{model}, stream={stream}");
        error
    }

    #[cfg(feature = "anthropic")]
    #[tokio::test]
    async fn anthropic_classifies_quota_and_preserves_other_bad_request_messages() {
        let quota = format!("{WORKSPACE_QUOTA}{RESET_SUFFIX}");
        for stream in [false, true] {
            for message in [RAW, quota.as_str()] {
                let body = json!({
                    "type": "error", "error": {"type": "invalid_request_error", "message": message}
                });
                let response = CannedResponse::json(400, body);
                let error = call_with_safe_telemetry(ANTHROPIC, response, stream).await;
                if message == RAW {
                    assert!(matches!(&error, ProviderError::BadRequest(text) if text == RAW));
                    assert_category(&error, Failure::BadRequest, false);
                } else {
                    assert_timed_quota(&error);
                }
            }
        }
    }

    #[tokio::test]
    async fn native_body_and_chunk_reads_are_permanent_but_send_failure_is_transient() {
        for &model in MODELS {
            let buffered = CannedResponse::json(200, json!({}));
            let streamed = CannedResponse::sse(b": keep-alive\n\n".to_vec());
            for (stream, part, mut response) in [
                (false, "response body", buffered),
                (true, "response chunk", streamed),
            ] {
                response
                    .headers
                    .push(("content-length".into(), "1024".into()));
                let error = call_once(model, response, stream).await;
                let prefix = format!("failed to read {part}: ");
                let correct_read =
                    matches!(&error, ProviderError::Other(text) if text.starts_with(&prefix));
                assert!(correct_read, "{model}: {error}");
                assert_category(&error, Failure::Transport, false);

                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                let close_before_headers = async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    socket.readable().await.unwrap();
                };
                let (error, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(call(model, &url, stream), close_before_headers)
                })
                .await
                .expect("connection closes before response headers");
                assert!(
                    matches!(error, ProviderError::Transport(_)),
                    "{model}: {error}"
                );
                assert_category(&error, Failure::Transport, true);
            }
        }
    }

    #[cfg(any(feature = "openai", feature = "gemini"))]
    fn too_many_requests(body: serde_json::Value) -> CannedResponse {
        let mut response = CannedResponse::json(429, body);
        response.headers.push(("retry-after".into(), "2".into()));
        response
    }

    #[cfg(any(feature = "openai", feature = "gemini"))]
    pub(super) fn assert_throttle(error: ProviderError, expected_delay: Option<u64>, case: &str) {
        let ProviderError::RateLimit { retry_after_ms } = error else {
            panic!("{case}: expected a throttle, got {error}");
        };
        assert_eq!(retry_after_ms, expected_delay, "{case}");
        let failure = provider_failure(&error);
        assert_eq!(
            failure,
            Failure::RateLimit {
                retry_after_ms: expected_delay,
            },
            "{case}"
        );
        assert!(error.is_retryable(), "{case}: throttle must be retryable");
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn openai_http_quota_labels_native_span_log_and_duration() {
        for stream in [false, true] {
            let body = json!({"error": {"code": "insufficient_quota", "message": RAW}});
            let (error, recorded) =
                native_telemetry::capture(call_once(OPENAI, too_many_requests(body), stream)).await;
            assert_hard_quota(error, "HTTP 429 telemetry");

            // The close line contains the span's own recorded fields.
            let span = recorded.chat_span("gpt-5");
            assert!(has_field(span, "error.type", "usage_limit"), "{span}");

            let logs = recorded.logs();
            assert!(
                logs.lines().any(|line| {
                    line.split_whitespace().next() == Some("ERROR")
                        && has_field(line, "error_type", "usage_limit")
                }),
                "{logs}"
            );
            assert!(!logs.contains(RAW), "{logs}");

            let mut durations = recorded.measurements("gen_ai.client.operation.duration");
            let (duration, attrs) = durations.next().expect("failed HTTP attempt duration");
            assert!(duration.is_finite() && duration >= 0.0);
            assert!(durations.next().is_none(), "one duration per HTTP attempt");
            for (key, value) in [
                ("gen_ai.operation.name", "chat"),
                ("gen_ai.provider.name", "openai"),
                ("gen_ai.request.model", "gpt-5"),
                ("error.type", "usage_limit"),
            ] {
                let mut values = attrs.iter().filter(|attr| attr.key.as_str() == key);
                assert_eq!(
                    values.next().map(|attr| attr.value.as_str()).as_deref(),
                    Some(value),
                    "{key}"
                );
                assert!(values.next().is_none(), "duplicate {key}");
            }
        }
    }

    #[cfg(feature = "openai")]
    fn has_field(line: &str, name: &str, value: &str) -> bool {
        line.split_ascii_whitespace()
            .filter_map(|word| word.trim_end_matches(['}', ':']).split_once('='))
            .any(|(key, field)| key == name && field.trim_matches('"') == value)
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn only_direct_openai_with_the_exact_code_has_hard_quota_on_http_429() {
        let message = format!("{} {RAW} {KEY}", HARD_QUOTA_CODES.join(" "));
        let private_detail = format!("{RAW} {KEY}");
        for stream in [false, true] {
            for &code in HARD_QUOTA_CODES {
                for kind in [code, "rate_limit_error"] {
                    let body = json!({
                        "error": {"code": code, "type": kind, "param": null, "message": private_detail}
                    });
                    let error =
                        call_with_safe_telemetry(OPENAI, too_many_requests(body), stream).await;
                    assert_hard_quota(
                        error,
                        &format!("HTTP 429, stream={stream}, code={code}, type={kind}"),
                    );
                }

                let body = json!({"error": {"type": code, "message": RAW}});
                let error = call_with_safe_telemetry(OPENAI, too_many_requests(body), stream).await;
                assert_throttle(
                    error,
                    Some(2_000),
                    &format!("HTTP 429, stream={stream}, type={code}, no code"),
                );
            }

            for (model, code, kind) in [
                (OPENAI, Some("insufficient_quota_extra"), "rate_limit_error"),
                (OPENAI, Some("Credit_balance_exhausted"), "rate_limit_error"),
                (OPENAI, Some("rate_limit_exceeded"), "rate_limit_error"),
                (OPENAI, Some("rate_limit_exceeded"), "insufficient_quota"),
                (OPENAI, None, "insufficient_quota"),
                (OPENAI, None, "rate_limit_error"),
            ]
            .into_iter()
            .chain(
                HARD_QUOTA_CODES
                    .iter()
                    .map(|&code| (GATEWAY, Some(code), code)),
            ) {
                let body = json!({
                    "error": {"code": code, "type": kind, "param": null, "message": message}
                });
                let error = call_with_safe_telemetry(model, too_many_requests(body), stream).await;
                assert_throttle(
                    error,
                    Some(2_000),
                    &format!("{model}, HTTP 429, stream={stream}, code={code:?}, type={kind}"),
                );
            }
        }
    }

    #[cfg(feature = "openai")]
    fn openai_sse_error_payload(kind: &str, details: serde_json::Value) -> serde_json::Value {
        if kind == "error" {
            json!({
                "type": kind, "code": details["code"], "message": details["message"],
                "param": null, "sequence_number": 1
            })
        } else {
            json!({
                "type": kind, "sequence_number": 1,
                "response": {
                    "id": "resp_test", "object": "response", "status": "failed", "output": [],
                    "error": details
                }
            })
        }
    }

    #[cfg(feature = "openai")]
    async fn openai_sse_failure(kind: &str, details: serde_json::Value) -> ProviderError {
        let event = openai_sse_error_payload(kind, details);
        let response =
            CannedResponse::sse(format!("event: {kind}\ndata: {event}\n\n").into_bytes());
        call_with_safe_telemetry(OPENAI, response, true).await
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn openai_sse_data_only_errors_classify_as_hard_quota() {
        let message = format!("{RAW} {KEY}");
        let flat = json!({"code": "insufficient_quota", "message": message});
        let nested = json!({
            "code": "insufficient_quota", "type": "rate_limit_error", "message": message
        });
        for (kind, details) in [("error", flat), ("response.failed", nested)] {
            let event = openai_sse_error_payload(kind, details);
            let response = CannedResponse::sse(format!("data: {event}\n\n").into_bytes());
            let error = call_with_safe_telemetry(OPENAI, response, true).await;
            assert_hard_quota(error, &format!("data-only {kind}"));
        }
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn openai_sse_hard_quota_requires_an_exact_code() {
        let message = format!("{} {RAW} {KEY}", HARD_QUOTA_CODES.join(" "));
        let private_detail = format!("{RAW} {KEY}");
        for &code in HARD_QUOTA_CODES {
            let flat = json!({"code": code, "message": private_detail});
            let nested =
                json!({"code": code, "type": "rate_limit_error", "message": private_detail});
            for (kind, details) in [("error", flat), ("response.failed", nested)] {
                let error = openai_sse_failure(kind, details).await;
                assert_hard_quota(error, &format!("{kind}, code={code}"));
            }

            let type_only = json!({"type": code, "message": RAW});
            let error = openai_sse_failure("response.failed", type_only).await;
            assert_category(&error, Failure::Other, false);
        }

        for kind in ["error", "response.failed"] {
            for code in [
                None,
                Some("insufficient_quota_extra"),
                Some("Credit_balance_exhausted"),
            ] {
                let error =
                    openai_sse_failure(kind, json!({"code": code, "message": message})).await;
                assert_category(&error, Failure::Other, false);
            }
        }
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn openai_sse_throttles_and_overload_are_retryable_but_invalid_keys_are_permanent() {
        let message = format!("insufficient_quota {RAW} {KEY}");
        for kind in ["error", "response.failed"] {
            for code in ["rate_limit_exceeded", "slow_down", "rate_limit_error"] {
                let error =
                    openai_sse_failure(kind, json!({"code": code, "message": message})).await;
                assert_throttle(error, None, &format!("{kind}, code={code}"));
            }
        }

        for (details, case) in [
            (
                json!({"type": "rate_limit_error", "message": message}),
                "type=rate_limit_error, no code",
            ),
            (
                json!({"code": "rate_limit_exceeded", "type": "insufficient_quota", "message": message}),
                "code=rate_limit_exceeded, type=insufficient_quota",
            ),
        ] {
            let error = openai_sse_failure("response.failed", details).await;
            assert_throttle(error, None, &format!("response.failed, {case}"));
        }

        for (kind, details) in [
            (
                "error",
                json!({"code": "service_unavailable_error", "message": message}),
            ),
            (
                "response.failed",
                json!({"type": "service_unavailable_error", "message": message}),
            ),
        ] {
            let error = openai_sse_failure(kind, details).await;
            assert!(
                matches!(error, ProviderError::Overloaded(_)),
                "{kind}: {error:?}"
            );
            assert_category(&error, Failure::Overloaded, true);
        }

        for (kind, details) in [
            (
                "error",
                json!({"code": "invalid_api_key", "message": message}),
            ),
            (
                "response.failed",
                json!({"code": "invalid_api_key", "type": "rate_limit_error", "message": message}),
            ),
        ] {
            let error = openai_sse_failure(kind, details).await;
            assert!(
                matches!(error, ProviderError::AuthError(_)),
                "{kind}: {error:?}"
            );
            assert_category(&error, Failure::Auth, false);
        }
    }

    #[cfg(feature = "openai")]
    pub(super) fn assert_hard_quota(error: ProviderError, case: &str) {
        assert!(
            matches!(error, ProviderError::UsageLimit),
            "{case}: {error:?}"
        );
        let failure = provider_failure(&error);
        let usage_limit = matches!(failure, Failure::UsageLimit { resumes_at: None });
        assert!(usage_limit && !error.is_retryable(), "{case}: {error}");
        assert_safe_explanation(&failure);
        assert!(!failure.to_string().contains(KEY));
        assert!(!error.to_string().contains(KEY));
    }

    #[cfg(feature = "gemini")]
    #[tokio::test]
    async fn gemini_resource_exhausted_preserves_retry_after() {
        let message = format!(
            "You exceeded your current quota, please check your plan and billing details. {RAW}"
        );
        for stream in [false, true] {
            let body = json!({
                "error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": message}
            });
            let error = call_with_safe_telemetry(GEMINI, too_many_requests(body), stream).await;
            assert_throttle(
                error,
                Some(2_000),
                &format!("{GEMINI}, HTTP 429, stream={stream}"),
            );
        }
    }
}
