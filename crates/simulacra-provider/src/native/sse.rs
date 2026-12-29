//! Parse each SSE event as soon as its blank line arrives. Network chunks
//! may divide a UTF-8 scalar, a line delimiter, or the JSON event itself.

use reqwest::{Response, header::CONTENT_TYPE};
use serde_json::Value;
use simulacra_types::{ProviderError, ProviderStreamSink};

use super::{Reply, Wire, malformed};
use crate::transport;

pub(super) async fn read<W: Wire>(mut response: Response, sink: &dyn ProviderStreamSink) -> Reply {
    let is_sse = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"));
    if !is_sse {
        return Err(ProviderError::Other(
            "expected an SSE stream; check the provider endpoint".into(),
        ));
    }

    let mut state = W::default();
    let mut frame = Frame::default();
    let mut line = Vec::new();
    let mut after_cr = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(transport::read_error("response chunk"))?
    {
        for &byte in &chunk {
            if !(after_cr && byte == b'\n') {
                if byte == b'\n' || byte == b'\r' {
                    if let Some(event) = frame.line(&line)?
                        && let Some(reply) = state.event(event, sink)?
                    {
                        return Ok(reply);
                    }
                    line.clear();
                } else {
                    line.push(byte);
                }
            }
            after_cr = byte == b'\r';
        }
    }
    Err(ProviderError::Other(
        "provider stream ended without a terminal event".into(),
    ))
}

#[derive(Default)]
struct Frame {
    event: Option<String>,
    data: Vec<u8>,
}

impl Frame {
    fn line(&mut self, line: &[u8]) -> Result<Option<Value>, ProviderError> {
        if line.is_empty() {
            let name = self.event.take();
            if self.data.is_empty() {
                return Ok(None);
            }
            let mut event: Value = serde_json::from_slice(&self.data).map_err(|_| malformed())?;
            self.data.clear();
            let fields = event.as_object_mut().ok_or_else(malformed)?;
            if let Some(name) = name {
                // An SSE error cannot declare itself a successful terminal
                // event in its data. Preserve any error subtype for the wire.
                if name == "error" && fields.get("error").is_none_or(Value::is_null) {
                    let payload = std::mem::take(fields);
                    fields.insert("error".into(), Value::Object(payload));
                }
                if name == "error" || !fields.contains_key("type") {
                    fields.insert("type".into(), Value::String(name));
                }
            }
            return Ok(Some(event));
        }

        let line = std::str::from_utf8(line).map_err(|_| malformed())?;
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => {
                self.data.extend_from_slice(value.as_bytes());
                self.data.push(b'\n');
            }
            _ => {}
        }
        Ok(None)
    }
}
