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
                    buffer.push(&chunk);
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

/// SSE bytes received so far, read one event at a time.
///
/// An untrusted server controls how the bytes split into events and chunks, so
/// no byte may be searched or moved again for each later event or chunk.
#[derive(Default)]
pub(crate) struct SseBuffer {
    bytes: Vec<u8>,
    /// Where the next event starts.
    start: usize,
    /// No event boundary begins between `start` and here.
    searched: usize,
}

impl SseBuffer {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.bytes.drain(..self.start);
        self.searched -= self.start;
        self.start = 0;
        self.bytes.extend_from_slice(chunk);
    }

    /// Return the type and data of the next complete event that has data, or
    /// `None` if no such event is available. Blocks without data, such as
    /// keep-alive comments, are skipped.
    pub(crate) fn next_event(&mut self) -> Option<(Option<String>, String)> {
        loop {
            let (block_end, next_start) = self.find_boundary()?;
            // Decode whole blocks only: a chunk can end inside a character.
            let block = String::from_utf8_lossy(&self.bytes[self.start..block_end]);
            let event = parse_sse_block(&block);
            self.start = next_start;
            self.searched = next_start;
            if event.is_some() {
                return event;
            }
        }
    }

    /// Find the next blank line: LF followed by LF or CRLF. Returns where the
    /// block before it ends and where the bytes after it start.
    fn find_boundary(&mut self) -> Option<(usize, usize)> {
        while let Some(offset) = self.bytes[self.searched..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let line_end = self.searched + offset;
            match &self.bytes[line_end + 1..] {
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
        self.searched = self.bytes.len();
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
