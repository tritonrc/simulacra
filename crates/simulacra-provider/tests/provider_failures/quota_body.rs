use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::ProviderError;
use super::native::{OPENAI, assert_hard_quota, assert_throttle, call};

pub(super) const CAP: usize = 16 * 1024;
pub(super) const QUOTA: &[u8] = br#"{"error":{"code":"insufficient_quota"}}"#;
pub(super) const RETRY_AFTER: Option<u64> = Some(2_000);
pub(super) const POSITIONAL_ENVELOPE: &str = r#"[{"code":"insufficient_quota"}]"#;
pub(super) const POSITIONAL_ERROR: &str = r#"{"error":["insufficient_quota"]}"#;
pub(super) const CONFLICTING_FIELDS: [&str; 4] = [
    r#"{"error":{"code":"insufficient_quota","code":"rate_limit_exceeded"}}"#,
    r#"{"error":{"code":"rate_limit_exceeded","code":"insufficient_quota"}}"#,
    r#"{"error":{"code":"insufficient_quota"},"error":{"code":"rate_limit_exceeded"}}"#,
    r#"{"error":{"code":"rate_limit_exceeded"},"error":{"code":"insufficient_quota"}}"#,
];
const WATCHDOG: Duration = Duration::from_secs(10);

async fn http_429(
    framing: &str,
    body: &[u8],
    eof: bool,
    stream: bool,
    drip: &[u8],
) -> (ProviderError, Duration) {
    with_429_body(framing, body, eof, drip, |url| async move {
        call(OPENAI, &url, stream).await
    })
    .await
}

pub(super) async fn with_429_body<F: Future<Output = ProviderError>>(
    framing: &str,
    body: &[u8],
    eof: bool,
    drip: &[u8],
    request: impl FnOnce(String) -> F,
) -> (ProviderError, Duration) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut sent_at = None;
    let serve = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut request = BufReader::new(socket);
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap();
            }
        }
        request
            .read_exact(&mut vec![0; content_length])
            .await
            .unwrap();

        let mut socket = request.into_inner();
        let mut response = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 2\r\n{framing}\r\n\r\n"
        )
        .into_bytes();
        response.extend_from_slice(body);
        sent_at = Some(Instant::now());
        socket.write_all(&response).await.unwrap();
        for &byte in drip {
            tokio::time::sleep(Duration::from_millis(700)).await;
            socket.write_all(&[byte]).await.unwrap();
        }
        if eof {
            socket.shutdown().await.unwrap();
        }
        // Hold the socket open until the provider returns unless we sent EOF.
        std::future::pending::<()>().await;
    };
    let error = tokio::time::timeout(WATCHDOG, async {
        tokio::select! {
            biased;
            error = request(url) => error,
            () = serve => unreachable!("the server holds the socket until the provider returns"),
        }
    })
    .await
    .expect("provider must finish inspecting the 429 within the watchdog");
    (error, sent_at.expect("server must send the 429").elapsed())
}

pub(super) fn padded_quota(size: usize) -> Vec<u8> {
    let mut body = QUOTA.to_vec();
    body.resize(size, b' ');
    body
}

pub(super) fn chunked_quota(size: usize) -> Vec<u8> {
    let mut wire = Vec::new();
    for chunk in padded_quota(size).chunks(CAP / 2) {
        wire.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        wire.extend_from_slice(chunk);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\n\r\n");
    wire
}

#[tokio::test]
async fn openai_429_content_length_has_an_inclusive_16_kib_cap() {
    for size in [CAP, CAP + 1] {
        let body = padded_quota(size);
        let (error, _) =
            http_429(&format!("Content-Length: {size}"), &body, true, false, b"").await;
        if size == CAP {
            assert_hard_quota(error, "declared body at cap");
        } else {
            assert_throttle(error, RETRY_AFTER, "declared body one byte over cap");
        }
    }
}

#[tokio::test]
async fn openai_429_chunked_body_caps_accumulated_bytes() {
    for size in [CAP, CAP + 1] {
        let wire = chunked_quota(size);
        let (error, _) = http_429("Transfer-Encoding: chunked", &wire, true, true, b"").await;
        if size == CAP {
            assert_hard_quota(error, "chunked body at cap");
        } else {
            assert_throttle(error, RETRY_AFTER, "chunked body one byte over cap");
        }
    }
}

#[tokio::test]
async fn openai_429_rejects_oversized_declaration_without_waiting_for_body() {
    let framing = format!("Content-Length: {}", CAP + 1);
    let (error, elapsed) = http_429(&framing, b"", false, false, b"").await;
    assert_throttle(error, RETRY_AFTER, "oversized declaration with no body");
    assert!(
        elapsed < Duration::from_secs(2),
        "oversized declaration waited for the body deadline: {elapsed:?}"
    );
}

#[tokio::test]
async fn openai_429_truncated_body_preserves_retry_after() {
    // The JSON itself parses, but HTTP framing declares one more byte.
    let framing = format!("Content-Length: {}", QUOTA.len() + 1);
    let (error, _) = http_429(&framing, QUOTA, true, false, b"").await;
    assert_throttle(error, RETRY_AFTER, "truncated quota response");
}

#[tokio::test]
async fn openai_429_complete_json_with_trailing_junk_preserves_retry_after() {
    let body = [QUOTA, b" junk"].concat();
    let framing = format!("Content-Length: {}", body.len());
    let (error, _) = http_429(&framing, &body, true, false, b"").await;
    assert_throttle(error, RETRY_AFTER, "quota JSON followed by trailing junk");
}

async fn assert_quota_body_throttles(case: &str, body: &[u8]) {
    let framing = format!("Content-Length: {}", body.len());
    let (error, _) = http_429(&framing, body, true, false, b"").await;
    assert_throttle(error, RETRY_AFTER, case);
}

#[tokio::test]
async fn openai_429_requires_object_envelope_for_quota_code() {
    assert_quota_body_throttles("array envelope", POSITIONAL_ENVELOPE.as_bytes()).await;
}

#[tokio::test]
async fn openai_429_requires_error_object_for_quota_code() {
    assert_quota_body_throttles("array error", POSITIONAL_ERROR.as_bytes()).await;
}

#[tokio::test]
async fn openai_429_ignores_quota_code_with_duplicate_fields() {
    for body in CONFLICTING_FIELDS {
        assert_quota_body_throttles(body, body.as_bytes()).await;
    }
}

pub(super) fn assert_body_deadline(elapsed: Duration) {
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(5)).contains(&elapsed),
        "expected the two-second body deadline with scheduler headroom, elapsed {elapsed:?}"
    );
}

#[tokio::test]
async fn openai_429_hung_body_times_out_before_eof_and_preserves_retry_after() {
    let framing = format!("Content-Length: {}", QUOTA.len() + 1);
    let (error, elapsed) = http_429(&framing, QUOTA, false, true, b"").await;
    assert_throttle(error, RETRY_AFTER, "hung quota response");
    assert_body_deadline(elapsed);
}

#[tokio::test]
async fn openai_429_dripping_body_does_not_renew_the_deadline() {
    // The full body is valid JSON after five 700 ms gaps.
    let prefix = &QUOTA[..QUOTA.len() - 1];
    let tail = b"    }";
    let framing = format!("Content-Length: {}", prefix.len() + tail.len());
    let (error, _) = http_429(&framing, prefix, false, false, tail).await;
    assert_throttle(
        error,
        RETRY_AFTER,
        "quota response past the whole-body deadline",
    );
}
