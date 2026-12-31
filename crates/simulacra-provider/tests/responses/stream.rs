use super::*;
use simulacra_types::{ProviderStreamEvent, ProviderStreamSink};
use std::{
    collections::HashMap,
    io::Write,
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub(super) fn event(kind: &str, sequence: usize, mut data: Value) -> String {
    data["type"] = json!(kind);
    data["sequence_number"] = json!(sequence);
    format!("event: {kind}\ndata: {data}\n\n")
}

pub(super) fn terminal(kind: &str, response: Value) -> Vec<u8> {
    event(kind, 99, json!({"response":response})).into_bytes()
}

struct Sink(mpsc::Sender<ProviderStreamEvent>);

impl ProviderStreamSink for Sink {
    fn emit(&self, event: ProviderStreamEvent) {
        self.0.send(event).unwrap();
    }
}

#[derive(Default)]
struct Deltas {
    text: String,
    calls: HashMap<u64, (Option<String>, String)>,
}

impl Deltas {
    fn record(&mut self, event: ProviderStreamEvent) {
        match event {
            ProviderStreamEvent::TextDelta { text } => self.text.push_str(&text),
            ProviderStreamEvent::ToolCallDelta {
                index,
                tool_call_id,
                arguments_delta,
                ..
            } => {
                let (id, arguments) = self.calls.entry(index).or_default();
                if let Some(next_id) = tool_call_id {
                    assert!(
                        id.as_ref().is_none_or(|id| id == &next_id),
                        "call ID changed"
                    );
                    *id = Some(next_id);
                }
                arguments.push_str(&arguments_delta);
            }
            _ => {}
        }
    }

    fn assert_content(&self, text: &str, first: &str, second: &str) {
        assert_eq!(self.text, text);
        let by_id: HashMap<_, _> = self
            .calls
            .values()
            .map(|(id, arguments)| (id.as_deref().unwrap(), arguments.as_str()))
            .collect();
        assert_eq!(self.calls.len(), 2);
        assert_eq!(
            by_id,
            HashMap::from([("call_a", first), ("call_b", second)])
        );
    }
}

#[tokio::test]
async fn split_sse_delivers_live_correlated_deltas_before_authoritative_completion() {
    for newline in ["\n", "\r\n"] {
        check_split_stream(newline).await;
    }
}

async fn check_split_stream(newline: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let agent = model_at(&format!("http://{}", listener.local_addr().unwrap())).agent();
    let (tx, rx) = mpsc::channel();
    let output = [
        text_item("café final"),
        function("fc_a", "call_a", r#"{"id":1}"#),
        function("fc_b", "call_b", r#"{"id":2}"#),
    ];
    let newline = newline.to_owned();
    let upstream = thread::spawn(move || {
        let mut sequence = 0;
        let mut frame = |kind, data| {
            let bytes = event(kind, sequence, data).replace('\n', &newline);
            sequence += 1;
            bytes
        };
        let part = |kind: &str, field: Value| {
            let mut data = json!({"output_index":0,"item_id":"msg_s076","content_index":0});
            data[kind] = field;
            data
        };
        let mut created = response(json!([]));
        created["status"] = json!("in_progress");
        created["usage"] = Value::Null;
        let mut bytes = format!(": keepalive{newline}{newline}");
        bytes += &frame("response.created", json!({"response":created}));
        for (index, item) in output.iter().enumerate() {
            let mut started = item.clone();
            started["status"] = json!("in_progress");
            if index == 0 {
                started["content"] = json!([]);
            } else {
                started["arguments"] = json!("");
            }
            bytes += &frame(
                "response.output_item.added",
                json!({"output_index":index,"item":started}),
            );
            if index == 0 {
                bytes += &frame(
                    "response.content_part.added",
                    part("part", text_item("")["content"][0].clone()),
                );
            }
        }
        for (index, delta) in [(0, "café"), (2, r#"{"id":2"#), (1, r#"{"id":1"#)] {
            let (kind, data) = if index == 0 {
                let mut data = part("delta", json!(delta));
                data["logprobs"] = json!([]);
                ("response.output_text.delta", data)
            } else {
                (
                    "response.function_call_arguments.delta",
                    json!({"output_index":index,"item_id":output[index]["id"],"delta":delta}),
                )
            };
            bytes += &frame(kind, data);
        }

        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = support::read_http_request(&mut socket).unwrap();
        assert_eq!(body(&request)["stream"], true);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
        let mut chunk = |bytes: &[u8]| {
            write!(socket, "{:x}\r\n", bytes.len()).unwrap();
            socket.write_all(bytes).unwrap();
            socket.write_all(b"\r\n").unwrap();
        };
        let utf8_split = bytes.find('é').unwrap() + 1;
        let delimiter_split = bytes.len() - 1;
        let bytes = bytes.as_bytes();
        chunk(&bytes[..utf8_split]);
        chunk(&bytes[utf8_split..delimiter_split]);
        chunk(&bytes[delimiter_split..]);

        let mut deltas = Deltas::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while deltas.text.len() < "café".len()
            || deltas
                .calls
                .values()
                .filter(|(_, args)| args.len() >= r#"{"id":1"#.len())
                .count()
                < 2
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            deltas.record(
                rx.recv_timeout(remaining)
                    .expect("delta before terminal event"),
            );
        }
        deltas.assert_content("café", r#"{"id":1"#, r#"{"id":2"#);

        let mut next = part("delta", json!(" final"));
        next["logprobs"] = json!([]);
        let mut bytes = frame("response.output_text.delta", next);
        let content = &output[0]["content"][0];
        let mut done = part("text", content["text"].clone());
        done["logprobs"] = json!([]);
        bytes += &frame("response.output_text.done", done);
        bytes += &frame("response.content_part.done", part("part", content.clone()));
        for (index, item) in output.iter().enumerate() {
            if index > 0 {
                let args = json!({"output_index":index,"item_id":item["id"]});
                let mut delta = args.clone();
                delta["delta"] = json!("}");
                bytes += &frame("response.function_call_arguments.delta", delta);
                let mut done = args;
                done["arguments"] = item["arguments"].clone();
                done["name"] = item["name"].clone();
                bytes += &frame("response.function_call_arguments.done", done);
            }
            bytes += &frame(
                "response.output_item.done",
                json!({"output_index":index,"item":item}),
            );
        }
        bytes += &frame(
            "response.completed",
            json!({"response":response(json!(output))}),
        );
        chunk(bytes.as_bytes());
        let _ = socket.write_all(b"0\r\n\r\n");
        (deltas, rx)
    });
    let reply = streaming(&*agent, &Sink(tx)).await.unwrap();
    let (mut deltas, remaining) = upstream.join().unwrap();
    for event in remaining.try_iter() {
        deltas.record(event);
    }
    deltas.assert_content("café final", r#"{"id":1}"#, r#"{"id":2}"#);
    assert_eq!(reply.message.content, "café final");
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_usage(&reply);
    let calls: Vec<_> = reply
        .message
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call.arguments["id"].as_i64()))
        .collect();
    assert_eq!(calls, [("call_a", Some(1)), ("call_b", Some(2))]);
}

pub(super) fn after_call_delta(end: Vec<u8>) -> CannedResponse {
    let mut call = function("fc_a", "call_a", "");
    call["status"] = json!("in_progress");
    let mut prefix = event(
        "response.output_item.added",
        0,
        json!({"output_index":0,"item":call}),
    );
    prefix += &event(
        "response.function_call_arguments.delta",
        1,
        json!({"output_index":0,"item_id":"fc_a","delta":r#"{"id":1}"#}),
    );
    let mut bytes = prefix.into_bytes();
    bytes.extend(end);
    CannedResponse::sse(bytes)
}

#[tokio::test]
async fn streaming_requires_a_successful_terminal_event_and_honors_incomplete() {
    let mut incomplete = response(json!([function("fc_a", "call_a", r#"{"id":1}"#)]));
    incomplete["status"] = json!("incomplete");
    incomplete["incomplete_details"] = json!({"reason":"max_output_tokens"});
    for (bytes, success) in [
        (terminal("response.incomplete", incomplete), true),
        (Vec::new(), false),
    ] {
        let server = FakeHttpClient::new(after_call_delta(bytes));
        let result = streaming(
            &*model_at(&server.base_url()).agent(),
            &support::NullStreamSink,
        )
        .await;
        if success {
            let reply = result.unwrap();
            assert_eq!(reply.finish_reason, FinishReason::MaxTokens);
            assert!(reply.message.tool_calls.is_empty());
        } else {
            let error = result.unwrap_err();
            assert!(error.rejected_usage().is_none());
            assert_private(&format!("{error} {error:?}"));
        }
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}
