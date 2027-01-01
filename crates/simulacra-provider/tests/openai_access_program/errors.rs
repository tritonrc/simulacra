use std::mem::discriminant;

use super::*;
use native_telemetry::{Capture, capture};

const PROSE: &str = "upstream-private-prose";
const UNSUPPORTED: &str = "unsupported_access_program";
const NOT_ENABLED: &str = "access_program_not_enabled";

fn coded(code: Value) -> Value {
    json!({"error":{"code":code,"type":"invalid_request_error",
                    "message":format!("{PROSE} {KEY}")}})
}

/// The text this crate gives any rejection it has no particular words for.
fn generic(status: u16) -> ProviderError {
    ProviderError::classify(status, format!("provider rejected request (HTTP {status})"))
}

async fn rejected(
    mode: &str,
    asked: bool,
    status: u16,
    body: CannedResponse,
) -> (ProviderError, Capture) {
    let server = FakeHttpClient::new(body);
    let mut model = at(plain(MODEL), &server);
    if asked {
        model = blue(model);
    }
    let (result, recorded) = capture(call(mode, &model)).await;
    let error = result.expect_err("a rejected request");
    assert_eq!(server.requests.lock().unwrap().len(), 1, "{mode} {status}");
    (error, recorded)
}

async fn assert_explained(status: u16, code: &str, words: &[&str]) {
    for (asked, mode) in [false, true]
        .into_iter()
        .flat_map(|asked| MODES.map(|mode| (asked, mode)))
    {
        let body = CannedResponse::json(status, coded(json!(code)));
        let (error, recorded) = rejected(mode, asked, status, body).await;
        assert_eq!(
            discriminant(&error),
            discriminant(&generic(status)),
            "{mode}, asked={asked}: {error:?}"
        );
        assert!(!error.is_retryable(), "{mode}");
        let text = error.to_string().to_lowercase();
        for word in words {
            assert!(
                text.contains(word),
                "{mode}, asked={asked}: {word:?} missing in {text:?}"
            );
        }
        let surfaced = format!("{error} {error:?}");
        for private in [PROSE, KEY] {
            assert!(!surfaced.contains(private), "{mode}: {surfaced}");
        }
        recorded.assert_response_metadata_private(&[PROSE, KEY], mode);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_unsupported_model_is_explained_in_our_words() {
    assert_explained(
        400,
        UNSUPPORTED,
        &["model", "does not support", "daybreak blue"],
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_unapproved_project_is_explained_in_our_words() {
    assert_explained(
        403,
        NOT_ENABLED,
        &["project", "not approved", "daybreak blue"],
    )
    .await;
}

async fn assert_unchanged(status: u16, body: CannedResponse) {
    let sent = String::from_utf8_lossy(&body.body).into_owned();
    for mode in ["agent", "side streamed"] {
        let (error, _) = rejected(mode, true, status, body.clone()).await;
        let expected = generic(status);
        assert_eq!(discriminant(&error), discriminant(&expected), "{sent}");
        assert_eq!(error.to_string(), expected.to_string(), "{mode} {sent}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn other_rejections_keep_their_existing_text() {
    for status in [400, 403] {
        for body in [
            json!({"error":{"message":PROSE}}),
            coded(json!("some_other_code")),
            coded(Value::Null),
            coded(json!(7)),
            json!({"error":PROSE}),
        ] {
            assert_unchanged(status, CannedResponse::json(status, body)).await;
        }
        let mut page = CannedResponse::json(status, Value::Null);
        page.body = format!("<html>{PROSE}</html>").into_bytes();
        assert_unchanged(status, page).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn each_access_code_counts_only_at_its_own_status() {
    for (status, code) in [
        (403, UNSUPPORTED),
        (400, NOT_ENABLED),
        (401, UNSUPPORTED),
        (401, NOT_ENABLED),
        (404, UNSUPPORTED),
        (500, NOT_ENABLED),
    ] {
        let body = CannedResponse::json(status, coded(json!(code)));
        assert_unchanged(status, body).await;
    }
}
