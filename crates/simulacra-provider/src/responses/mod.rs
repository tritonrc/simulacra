//! OpenAI Responses, separate from the Chat Completions gateway.
//! Only the terminal response authorizes a tool call. Streamed arguments
//! are progress events, correlated by output index and item id.

use std::collections::HashMap;

use serde_json::Value;
use simulacra_types::ProviderStreamEvent;

use crate::{
    ProviderError, ProviderResponse,
    native::{Events, Request, Wire, malformed},
};

mod decode;
mod encode;

const PROVIDER: &str = "openai";

#[derive(Default)]
pub(crate) struct ModelCapabilities {
    pub context_token_limit: Option<u64>,
    pub explicit_cache_breakpoints: bool,
}

pub(crate) fn capabilities(model: &str) -> ModelCapabilities {
    match model {
        "gpt-6.3-astra" | "gpt-6.2-sol" | "gpt-6.1-terra" | "gpt-6-sol" | "gpt-6-luna"
        | "gpt-5.6-sol" => ModelCapabilities {
            context_token_limit: Some(400_000),
            explicit_cache_breakpoints: true,
        },
        _ => ModelCapabilities::default(),
    }
}

#[derive(Default)]
pub(crate) struct Responses {
    calls: HashMap<u64, PendingCall>,
}

struct PendingCall {
    item_id: String,
    call_id: String,
    name: String,
}

fn required(value: &Value) -> Result<&str, ProviderError> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(malformed)
}

impl Wire for Responses {
    const BASE_URL: &'static str = "https://api.openai.com";
    const PATH: &'static str = "/v1/responses";
    const MIN_OUTPUT_TOKENS: u64 = 16;
    const MAX_OUTPUT_TOKENS: u64 = 16_384;

    fn authenticate(req: reqwest::RequestBuilder, key: &str) -> reqwest::RequestBuilder {
        req.bearer_auth(key)
    }

    async fn throttle(response: reqwest::Response, retry_after_ms: Option<u64>) -> ProviderError {
        let body = crate::openai_quota::read_body(response).await;
        crate::openai_quota::classify(&body, retry_after_ms)
    }

    fn encode(req: Request<'_>) -> Result<Value, ProviderError> {
        encode::request(req)
    }

    fn decode(value: Value) -> Result<ProviderResponse, ProviderError> {
        decode::response(value)
    }

    fn event(
        &mut self,
        mut event: Value,
        sink: &mut Events<'_>,
    ) -> Result<Option<ProviderResponse>, ProviderError> {
        let index = || event["output_index"].as_u64().ok_or_else(malformed);
        let item = &event["item"];
        match required(&event["type"])? {
            "response.output_text.delta" => {
                let text = event["delta"].as_str().ok_or_else(malformed)?;
                sink.emit(ProviderStreamEvent::TextDelta {
                    text: text.to_owned(),
                });
            }
            "response.output_item.added" if item["type"] == "function_call" => {
                let index = index()?;
                let call = PendingCall {
                    item_id: required(&item["id"])?.to_owned(),
                    call_id: required(&item["call_id"])?.to_owned(),
                    name: required(&item["name"])?.to_owned(),
                };
                if self.calls.insert(index, call).is_some() {
                    return Err(malformed());
                }
            }
            "response.function_call_arguments.delta" => {
                let index = index()?;
                let call = self.calls.get(&index).ok_or_else(malformed)?;
                if required(&event["item_id"])? != call.item_id {
                    return Err(malformed());
                }
                sink.emit(ProviderStreamEvent::ToolCallDelta {
                    index,
                    tool_call_id: Some(call.call_id.clone()),
                    name: Some(call.name.clone()),
                    arguments_delta: event["delta"].as_str().ok_or_else(malformed)?.to_owned(),
                });
            }
            kind @ ("response.completed" | "response.incomplete") => {
                if event["response"]["status"].as_str() != kind.strip_prefix("response.") {
                    return Err(malformed());
                }
                return Self::decode(event["response"].take()).map(Some);
            }
            "response.failed" => return Err(decode::failure(&event["response"]["error"])),
            "error" => return Err(decode::failure(&event)),
            // Ignore lifecycle events, private reasoning deltas and the
            // *.done snapshots of text and arguments already delivered.
            _ => {}
        }
        Ok(None)
    }
}
