//! HTTP 429 policy shared by OpenAI Responses and Chat Completions gateways.

use std::time::Duration;

use simulacra_types::ProviderError;

const MAX_BYTES: usize = 16 * 1024;

// Only an explicit error code can turn a throttle into a permanent usage limit.
pub(crate) fn is_hard_quota_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_quota"
            | "credit_balance_exhausted"
            | "organization_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "api_key_spend_limit_exceeded"
            | "organization_usage_limit_exceeded"
    )
}

/// Only a complete 429 body can identify a hard limit. Discard the entire
/// prefix on interruption, overflow or timeout and keep the 429 headers.
pub(crate) async fn read_body(mut response: reqwest::Response) -> Vec<u8> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BYTES as u64)
    {
        return Vec::new();
    }

    let read = async {
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if chunk.len() <= MAX_BYTES - body.len() => {
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => return body,
                _ => return Vec::new(),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(2), read)
        .await
        .unwrap_or_default()
}

pub(crate) fn classify(body: &[u8], retry_after_ms: Option<u64>) -> ProviderError {
    // Serde also accepts positional arrays for ordinary structs. Flattening
    // ignored metadata requires objects and keeps duplicate-field checks.
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: ErrorCode,
        #[serde(flatten)]
        _metadata: serde::de::IgnoredAny,
    }
    #[derive(serde::Deserialize)]
    struct ErrorCode {
        code: String,
        #[serde(flatten)]
        _metadata: serde::de::IgnoredAny,
    }

    if body.len() <= MAX_BYTES
        && serde_json::from_slice::<Envelope>(body)
            .is_ok_and(|value| is_hard_quota_code(&value.error.code))
    {
        ProviderError::UsageLimit
    } else {
        ProviderError::RateLimit { retry_after_ms }
    }
}
