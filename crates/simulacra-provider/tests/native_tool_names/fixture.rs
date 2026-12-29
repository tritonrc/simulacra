use std::{future::Future, time::Duration};

use serde_json::{Value, json};
use simulacra_provider::{ModelRef, Provider};
use tokio::net::TcpListener;

use super::support::{CannedResponse, read_http_request, write_http_response};
use super::{call_arguments, call_id, native_telemetry};

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) enum Native {
    Responses,
    Interactions,
}

impl Native {
    pub(super) fn fixtures() -> impl Iterator<Item = (Self, &'static str)> {
        [
            #[cfg(feature = "openai")]
            (Self::Responses, "openai/gpt-5"),
            #[cfg(feature = "gemini")]
            (Self::Interactions, "gemini/gemini-2.5-flash"),
        ]
        .into_iter()
    }

    pub(super) fn reply(self, names: &[&str], delivery: Delivery) -> CannedResponse {
        self.reply_with_arguments(names, delivery, call_arguments)
    }

    pub(super) fn reply_with_malformed_arguments(
        self,
        name: &str,
        delivery: Delivery,
    ) -> CannedResponse {
        // The payload stays valid JSON with valid usage, but a call needs an argument object.
        self.reply_with_arguments(&[name], delivery, |_| json!(["invalid"]))
    }

    fn reply_with_arguments(
        self,
        names: &[&str],
        delivery: Delivery,
        arguments: impl Fn(usize) -> Value,
    ) -> CannedResponse {
        let streamed = delivery.streamed();
        let mut calls = Vec::new();
        let mut events = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let id = call_id(index, streamed);
            let args = arguments(index);
            let raw = args.to_string();
            let (first, last) = raw.split_at(5);
            match self {
                Self::Responses => {
                    let item_id = format!("item-{index}");
                    let mut item = json!({"type":"function_call","id":item_id,"call_id":id,
                        "name":name,"status":"in_progress","arguments":""});
                    events.push(
                        json!({"type":"response.output_item.added","output_index":index,
                        "item":item}),
                    );
                    for delta in [first, last] {
                        events.push(json!({"type":"response.function_call_arguments.delta",
                            "output_index":index,"item_id":item_id,"delta":delta}));
                    }
                    item["arguments"] = json!(raw);
                    item["status"] = json!("completed");
                    calls.push(item);
                }
                Self::Interactions => {
                    let mut step =
                        json!({"type":"function_call","id":id,"name":name,"arguments":{}});
                    events.push(json!({"event_type":"step.start","index":index,"step":step}));
                    events.push(json!({"event_type":"step.delta","index":index,
                        "delta":{"type":"arguments_delta","arguments":raw}}));
                    events.push(json!({"event_type":"step.stop","index":index}));
                    step["arguments"] = args;
                    calls.push(step);
                }
            }
        }
        let body = match self {
            Self::Responses => json!({"id":"resp-1","model":"gpt-5","status":"completed",
                "output":calls,"usage":{"input_tokens":5,"output_tokens":3}}),
            Self::Interactions => {
                let mut body = json!({"id":"interaction-1","model":"gemini-2.5-flash",
                    "status":"requires_action","usage":{"total_input_tokens":5,"total_output_tokens":3}});
                if !matches!(delivery, Delivery::StreamWithoutSteps) {
                    body["steps"] = json!(calls);
                }
                body
            }
        };
        if !streamed {
            return CannedResponse::json(200, body);
        }
        events.push(match self {
            Self::Responses => json!({"type":"response.completed","response":body}),
            Self::Interactions => json!({"event_type":"interaction.completed","interaction":body}),
        });
        let frames: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        CannedResponse::sse(frames.into_bytes())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Delivery {
    Buffered,
    Stream,
    StreamWithoutSteps,
}

impl Delivery {
    pub(super) fn streamed(self) -> bool {
        !matches!(self, Self::Buffered)
    }
}

pub(super) async fn fixture(model: &str) -> (TcpListener, Box<dyn Provider>) {
    // The first fixture installs the collector for the whole test binary.
    native_telemetry::install_with_trace_target(Some("simulacra_provider"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model: ModelRef = model.parse().unwrap();
    let agent = model
        .bind("fixture-key")
        .unwrap()
        .with_base_url(&format!("http://{}", listener.local_addr().unwrap()))
        .unwrap()
        .agent();
    (listener, agent)
}

pub(super) async fn exchange<T>(
    listener: &TcpListener,
    client: impl Future<Output = T>,
    reply: impl FnOnce(&Value) -> CannedResponse + Send + 'static,
) -> (Value, T) {
    let limit = Duration::from_secs(5);
    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = socket.into_std().unwrap();
        tokio::task::spawn_blocking(move || {
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(limit)).unwrap();
            socket.set_write_timeout(Some(limit)).unwrap();
            let captured = read_http_request(&mut socket).unwrap();
            let body = serde_json::from_slice(&captured.body).unwrap();
            write_http_response(&mut socket, &reply(&body)).unwrap();
            body
        })
        .await
        .unwrap()
    };
    tokio::time::timeout(limit * 2, async { tokio::join!(server, client) })
        .await
        .unwrap()
}

pub(super) async fn without_connection<T>(
    listener: TcpListener,
    client: impl Future<Output = T>,
) -> T {
    let output = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            accepted = listener.accept() => {
                accepted.expect("loopback listener should accept connections");
                panic!("a locally invalid request reached the loopback listener");
            }
            output = client => output,
        }
    })
    .await
    .expect("locally invalid request should complete promptly");

    // Check for a connection queued during the client's final poll.
    let pending = listener.into_std().unwrap().accept();
    assert!(matches!(pending, Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
    output
}
