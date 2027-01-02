use crate::error::McpError;
use crate::manager::McpManager;
use crate::transport::jsonrpc::jsonrpc_error_from_value;

impl McpManager {
    /// Parse an SSE streaming response from a tool call.
    ///
    /// Buffers SSE events, logs progress notifications via `tracing::debug!`,
    /// and extracts the final JSON-RPC result. Returns `ProtocolError` if the
    /// stream closes without delivering a result, or `TransportError` on 60s
    /// idle timeout.
    pub(crate) async fn parse_sse_tool_response(
        &self,
        mut response: reqwest::Response,
        server: &str,
    ) -> Result<serde_json::Value, McpError> {
        let mut buffer = SseBuffer::default();
        let mut received_bytes = 0usize;
        let idle_timeout = std::time::Duration::from_secs(60);
        let mut deadline = tokio::time::Instant::now() + idle_timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(McpError::TransportError(
                    "SSE stream idle timeout (60s)".to_string(),
                ));
            }

            match tokio::time::timeout(remaining, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    received_bytes = received_bytes.saturating_add(chunk.len());
                    if let Some(limit_bytes) = self.max_response_bytes
                        && received_bytes > limit_bytes
                    {
                        return Err(McpError::ResponseTooLarge { limit_bytes });
                    }
                    // Reset idle timeout on each received chunk.
                    deadline = tokio::time::Instant::now() + idle_timeout;
                    buffer.push(&String::from_utf8_lossy(&chunk));
                    // Try to parse complete SSE events from the accumulated buffer.
                    while let Some((_event_type, event_data)) = buffer.next_event() {
                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&event_data) {
                            // WARNING 1: JSON-RPC error envelopes must surface
                            // as Err, not be silently returned as Ok.
                            if let Some(err) = json.get("error") {
                                return Err(jsonrpc_error_from_value(err));
                            }
                            if let Some(result) = json.get("result") {
                                return Ok(result.clone());
                            } else if json.get("method").is_some() {
                                tracing::debug!(
                                    server = %server,
                                    method = json["method"].as_str().unwrap_or("unknown"),
                                    "MCP SSE progress notification"
                                );
                            }
                        }
                    }
                }
                Ok(Ok(None)) => {
                    // Stream closed — check if there's a final event in the buffer.
                    return Err(McpError::ProtocolError(
                        "SSE stream closed without delivering a JSON-RPC response".to_string(),
                    ));
                }
                Ok(Err(e)) => return Err(McpError::TransportError(e.to_string())),
                Err(_) => {
                    return Err(McpError::TransportError(
                        "SSE stream idle timeout (60s)".to_string(),
                    ));
                }
            }
        }
    }
}

/// SSE text received so far, read one event at a time.
///
/// An untrusted server controls how the text splits into events and chunks, so
/// no byte may be searched or moved again for each later event or chunk.
#[derive(Default)]
pub(crate) struct SseBuffer {
    text: String,
    /// Where the next event starts.
    start: usize,
    /// No event boundary begins between `start` and here.
    searched: usize,
    /// A block without data was reached, which ends parsing for good.
    stopped: bool,
}

impl SseBuffer {
    pub(crate) fn push(&mut self, chunk: &str) {
        if self.stopped {
            return;
        }
        self.text.drain(..self.start);
        self.searched -= self.start;
        self.start = 0;
        self.text.push_str(chunk);
    }

    /// Return the type and data of the next complete event, or `None` if no
    /// complete event is available.
    pub(crate) fn next_event(&mut self) -> Option<(Option<String>, String)> {
        if self.stopped {
            return None;
        }
        let (block_end, next_start) = self.find_boundary()?;
        let Some(event) = parse_sse_block(&self.text[self.start..block_end]) else {
            self.stopped = true;
            self.text = String::new();
            return None;
        };
        self.start = next_start;
        self.searched = next_start;
        Some(event)
    }

    /// Find the next blank line: LF followed by LF or CRLF. Returns where the
    /// block before it ends and where the text after it starts.
    fn find_boundary(&mut self) -> Option<(usize, usize)> {
        while let Some(offset) = self.text[self.searched..].find('\n') {
            let line_end = self.searched + offset;
            match &self.text.as_bytes()[line_end + 1..] {
                [b'\n', ..] => return Some((line_end, line_end + 2)),
                [b'\r', b'\n', ..] => return Some((line_end, line_end + 3)),
                // The next chunk may complete the blank line.
                [] | [b'\r'] => {
                    self.searched = line_end;
                    return None;
                }
                _ => self.searched = line_end + 1,
            }
        }
        self.searched = self.text.len();
        None
    }
}

/// Read the event type and data of one event block. Returns `None` if the block
/// has no data.
fn parse_sse_block(block: &str) -> Option<(Option<String>, String)> {
    let mut event_type = None;
    let mut data_lines = Vec::new();

    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            event_type = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.trim().to_string());
        }
    }

    if data_lines.is_empty() {
        return None;
    }

    Some((event_type, data_lines.join("\n")))
}

/// Parse SSE event stream text to find the `endpoint` event and extract its data.
///
/// SSE format:
/// ```text
/// event: endpoint
/// data: /mcp-rpc
///
/// ```
pub(crate) fn parse_sse_endpoint(text: &str) -> Option<String> {
    let mut current_event: Option<String> = None;
    let mut current_data: Option<String> = None;
    for line in text.lines() {
        if let Some(event_type) = line.strip_prefix("event:") {
            current_event = Some(event_type.trim().to_string());
        } else if let Some(data) = line.strip_prefix("data:") {
            current_data = Some(data.trim().to_string());
        } else if line.is_empty() {
            // Blank line terminates an SSE event block.
            if current_event.as_deref() == Some("endpoint")
                && let Some(data) = current_data.take()
            {
                return Some(data);
            }
            current_event = None;
            current_data = None;
        }
    }
    // Handle case where stream ends without a trailing blank line.
    if current_event.as_deref() == Some("endpoint") {
        return current_data;
    }
    None
}
