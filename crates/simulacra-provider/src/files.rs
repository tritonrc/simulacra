//! Tool image uploads. The host owns upload authorization, caching and reuse.

use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use opentelemetry::{KeyValue, metrics::Histogram};
use reqwest::{Client, Url, multipart};
use tracing::{Instrument, field::Empty};

/// Bound to a single provider and credential. Obtain one from a resolved model.
#[derive(Clone)]
pub struct ProviderFileStore {
    provider: &'static str,
    // If client construction fails, keep upload failures distinct from an
    // inline-only route. Never fall back to another delivery mechanism.
    service: Option<(Client, Url)>,
}

impl fmt::Debug for ProviderFileStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderFileStore")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

/// Never retain raw upstream bodies or errors that could contain upload data.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderFileError {
    #[error("invalid provider file metadata or expiry")]
    InvalidInput,
    #[error("the provider refused the upload (HTTP {0})")]
    Status(u16),
    #[error("could not upload the file, check provider connectivity")]
    Transport,
    #[error("the provider returned no usable file id")]
    MalformedResponse,
}

#[derive(serde::Deserialize)]
struct UploadResponse {
    id: String,
}

fn valid_field(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

impl ProviderFileStore {
    #[cfg(feature = "anthropic")]
    pub(crate) fn anthropic(key: &str, base_url: Option<&str>) -> Self {
        use reqwest::header::{HeaderMap, HeaderValue};

        let service = || {
            let url = crate::anthropic::endpoint::api_url(base_url, "files").ok()?;
            let mut key = HeaderValue::from_str(key).ok()?;
            key.set_sensitive(true);
            let mut headers = HeaderMap::new();
            headers.insert("x-api-key", key);
            headers.insert(
                "anthropic-version",
                HeaderValue::from_static(crate::anthropic::ANTHROPIC_VERSION),
            );
            let client = Client::builder()
                .default_headers(headers)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(60))
                .build()
                .ok()?;
            Some((client, url))
        };
        Self {
            provider: "anthropic",
            service: service(),
        }
    }

    /// Return a provider file id with the requested expiry in whole seconds.
    ///
    /// The embedding host must check upload authorization and budget before
    /// calling this method and journal the result before returning it to the
    /// agent. Reuse that result during replay to avoid duplicate uploads.
    pub async fn upload(
        &self,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
        ttl: Duration,
    ) -> Result<String, ProviderFileError> {
        let span = tracing::info_span!(
            "provider_file_upload",
            "gen_ai.provider.name" = self.provider,
            "outcome" = Empty,
            "error.type" = Empty,
        );
        async {
            let start = Instant::now();
            let result = self.send(filename, media_type, bytes, ttl).await;
            record(self.provider, start.elapsed(), result.as_ref().err());
            result
        }
        .instrument(span)
        .await
    }

    async fn send(
        &self,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
        ttl: Duration,
    ) -> Result<String, ProviderFileError> {
        use ProviderFileError::{InvalidInput, MalformedResponse, Status, Transport};
        const MAX_RESPONSE_BYTES: usize = 64 * 1024;

        if !valid_field(filename)
            || !valid_field(media_type)
            || !(Duration::from_secs(3600)..=Duration::from_secs(7_776_000)).contains(&ttl)
        {
            return Err(InvalidInput);
        }
        let file = multipart::Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str(media_type)
            .map_err(|_| InvalidInput)?;
        let (client, url) = self.service.as_ref().ok_or(Transport)?;
        let form = multipart::Form::new()
            .part("file", file)
            .text("expires_in_seconds", ttl.as_secs().to_string());
        let mut response = client
            .post(url.clone())
            .multipart(form)
            .send()
            .await
            .map_err(|_| Transport)?;
        if !response.status().is_success() {
            return Err(Status(response.status().as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
        {
            return Err(MalformedResponse);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Transport)? {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(MalformedResponse);
            }
            body.extend_from_slice(&chunk);
        }
        let file: UploadResponse = serde_json::from_slice(&body).map_err(|_| MalformedResponse)?;
        if !valid_field(&file.id) {
            return Err(MalformedResponse);
        }
        Ok(file.id)
    }
}

fn record(provider: &'static str, elapsed: Duration, error: Option<&ProviderFileError>) {
    static DURATION: OnceLock<Histogram<f64>> = OnceLock::new();
    let duration = DURATION.get_or_init(|| {
        opentelemetry::global::meter("simulacra-provider")
            .f64_histogram("simulacra.provider.file_upload.duration")
            .with_unit("s")
            .build()
    });
    let span = tracing::Span::current();
    let outcome = if let Some(error) = error {
        let reason = match error {
            ProviderFileError::Status(_) => "status",
            ProviderFileError::InvalidInput => "invalid_input",
            ProviderFileError::Transport => "transport",
            ProviderFileError::MalformedResponse => "malformed_response",
        };
        span.record("error.type", reason);
        tracing::warn!(error_type = reason, "provider file upload failed");
        "error"
    } else {
        tracing::info!("provider file uploaded");
        "success"
    };
    span.record("outcome", outcome);
    duration.record(
        elapsed.as_secs_f64(),
        &[
            KeyValue::new("gen_ai.provider.name", provider),
            KeyValue::new("outcome", outcome),
        ],
    );
}
