mod sse_responses {
    use super::*;
    use std::sync::mpsc;

    const RESULT: &str = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";

    fn tiny_events() -> String {
        "data:x\n\n".repeat(131_072)
    }

    fn fixed_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    // HTTP chunks preserve the splits even when TCP combines writes.
    pub(super) fn chunked_response(chunks: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Vec<u8> {
        let mut wire = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for chunk in chunks {
            let chunk = chunk.as_ref();
            write!(wire, "{:x}\r\n", chunk.len()).unwrap();
            wire.extend_from_slice(chunk);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n\r\n");
        wire
    }

    fn serve(method: &'static str, response: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            for expected in [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call",
            ] {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "missing {expected}");
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => panic!("accepting {expected}: {e}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(8)))
                    .unwrap();
                let request = read_http_request(&mut stream).unwrap();
                assert!(request.contains(&format!("\"method\":\"{expected}\"")));
                if expected == method {
                    stream.write_all(&response).unwrap();
                    return;
                }
                let body = match expected {
                    "initialize" => json!({"jsonrpc":"2.0","id":1,"result":{
                        "protocolVersion":"2025-03-26","capabilities":{},
                        "serverInfo":{"name":"test","version":"1"}
                    }}),
                    "notifications/initialized" => json!({}),
                    "tools/list" => json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{
                        "name":"test_tool","description":"test","inputSchema":{"type":"object"}
                    }]}}),
                    _ => unreachable!(),
                };
                stream
                    .write_all(json_http_response(&body.to_string()).as_bytes())
                    .unwrap();
            }
        });
        (url, handle)
    }

    pub(super) async fn call(
        response: Vec<u8>,
        limit: Option<usize>,
    ) -> Result<serde_json::Value, McpError> {
        let (url, server) = serve("tools/call", response);
        let mut manager = McpManager::new();
        connect_test_server(&mut manager, &url).await;
        manager.set_max_response_bytes(limit);
        let capability = capability_with_mcp_tools(&["mcp:*:*"]);
        let result = manager
            .call_tool("127.0.0.1", "test_tool", json!({}), &capability)
            .await;
        server.join().unwrap();
        result
    }

    // A Tokio timeout on the parser's own thread cannot interrupt synchronous work.
    fn promptly<F: Future<Output = ()>>(check: impl FnOnce() -> F + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(check());
            let _ = tx.send(());
        });
        if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(30)) {
            panic!("SSE response took longer than 30 seconds");
        }
        worker.join().unwrap();
    }

    include!("mcp_sse_comments.rs");

    #[tokio::test]
    async fn tools_list_skips_many_non_json_events_promptly() {
        let _guard = test_guard().await;
        promptly(|| async {
            let listed = json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{
                "name":"test_tool","description":"test","inputSchema":{"type":"object"}
            }]}});
            let body = format!("{}data:{listed}\n\n", tiny_events());
            let (url, server) = serve("tools/list", fixed_response(&body));
            let mut manager = McpManager::new();
            manager.connect(&url, Some("http")).await.unwrap();
            let tools = manager.list_tools_for_server("127.0.0.1").await.unwrap();
            server.join().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name, "test_tool");
        });
    }

    #[tokio::test]
    async fn tool_call_skips_many_non_json_events_promptly() {
        let _guard = test_guard().await;
        promptly(|| async {
            let response = fixed_response(&(tiny_events() + RESULT));
            assert_eq!(call(response, None).await.unwrap(), json!({"ok":true}));
        });
    }

    #[tokio::test]
    async fn tool_call_reads_one_event_in_many_small_chunks_promptly() {
        let _guard = test_guard().await;
        let chunks = std::iter::once("data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"text\":\"")
            .chain(std::iter::repeat_n("abcdefghijklmnop", 131_072))
            .chain(["\"}}\n\n"]);
        let response = chunked_response(chunks);
        promptly(move || async move {
            let result = call(response, None).await.unwrap();
            assert_eq!(result["text"], "abcdefghijklmnop".repeat(131_072));
        });
    }

    #[tokio::test]
    async fn tool_call_accepts_crlf_and_mixed_line_endings() {
        let _guard = test_guard().await;
        for ending in ["\r\n\r\n", "\r\n\n", "\n\r\n"] {
            let body = RESULT.replace("\n\n", ending);
            assert_eq!(
                call(fixed_response(&body), None).await.unwrap(),
                json!({"ok":true})
            );
        }
    }

    #[tokio::test]
    async fn tool_call_handles_every_split_of_an_event_boundary() {
        let _guard = test_guard().await;
        let event = RESULT.trim_end();
        for ending in ["\n\n", "\r\n\r\n", "\r\n\n", "\n\r\n"] {
            // Each bit of `splits` says whether a chunk ends after that byte.
            for splits in 0..1usize << (ending.len() - 1) {
                let mut chunks = vec![event];
                let mut from = 0;
                for to in 1..=ending.len() {
                    if to == ending.len() || splits & (1 << (to - 1)) != 0 {
                        chunks.push(&ending[from..to]);
                        from = to;
                    }
                }
                assert_eq!(
                    call(chunked_response(chunks.iter().copied()), None)
                        .await
                        .unwrap(),
                    json!({"ok":true}),
                    "{chunks:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn tool_call_reports_an_error_sent_before_a_result() {
        let _guard = test_guard().await;
        let body = format!(
            "data:{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32000,\"message\":\"refused\"}}}}\n\n{RESULT}"
        );
        let error = call(fixed_response(&body), None).await.unwrap_err();
        assert!(error.to_string().contains("refused"), "{error}");
    }

    #[tokio::test]
    async fn tool_call_joins_data_lines_with_a_newline() {
        let _guard = test_guard().await;
        // Joining without a newline would make the first event valid JSON.
        let body = concat!(
            "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"a\n",
            "data:b\"}\n\n",
            "data:{\"jsonrpc\":\"2.0\",\n",
            "data:\"id\":1,\"result\":{\"ok\":true}}\n\n",
        );
        assert_eq!(
            call(fixed_response(body), None).await.unwrap(),
            json!({"ok":true})
        );
    }

    #[tokio::test]
    async fn tool_call_finds_last_event_in_one_chunk() {
        let _guard = test_guard().await;
        let body = format!(
            "data:x\n\ndata:{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\n\n{RESULT}"
        );
        assert_eq!(
            call(chunked_response([body.as_str()]), None).await.unwrap(),
            json!({"ok":true})
        );
    }

    #[tokio::test]
    async fn tool_call_counts_all_event_bytes_against_response_limit() {
        let _guard = test_guard().await;
        let chunks = ["data:x\r\n\r\n", RESULT];
        let size = chunks.concat().len();
        assert_eq!(
            call(chunked_response(chunks), Some(size)).await.unwrap(),
            json!({"ok":true})
        );
        let error = call(chunked_response(chunks), Some(size - 1))
            .await
            .unwrap_err();
        assert!(
            matches!(error, McpError::ResponseTooLarge { limit_bytes } if limit_bytes == size - 1)
        );
    }
}
