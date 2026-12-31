//! Gemini Interactions v1. Streamed calls and buffered calls use the same
//! step decoder and the same terminal checks before exposing tool calls.

mod request;
mod response;
mod stream;

use reqwest::RequestBuilder;
use serde::de::DeserializeOwned;
use serde_json::Value;
use simulacra_types::{ProviderError, ProviderResponse, ProviderStreamSink};

use crate::native::{Request, Wire, malformed};

const PROVIDER: &str = "gemini";

#[derive(Default)]
pub(crate) struct Gemini(stream::Stream);

impl Wire for Gemini {
    const BASE_URL: &'static str = "https://generativelanguage.googleapis.com";
    const PATH: &'static str = "/v1/interactions";
    const MAX_OUTPUT_TOKENS: u64 = 65_536;

    fn authenticate(req: RequestBuilder, key: &str) -> RequestBuilder {
        req.header("x-goog-api-key", key)
    }

    fn encode(req: Request<'_>) -> Result<Value, ProviderError> {
        request::encode(req)
    }

    fn decode(value: Value) -> Result<ProviderResponse, ProviderError> {
        response::finish(parse(value)?)
    }

    fn event(
        &mut self,
        event: Value,
        sink: &dyn ProviderStreamSink,
    ) -> Result<Option<ProviderResponse>, ProviderError> {
        self.0.event(event, sink)
    }
}

// Serde's message can include raw content and arguments.
fn parse<T: DeserializeOwned>(value: Value) -> Result<T, ProviderError> {
    serde_json::from_value(value).map_err(|_| malformed())
}
