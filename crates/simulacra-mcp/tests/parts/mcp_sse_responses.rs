mod sse_responses {
    use super::*;
    use std::fmt::Write as _;
    use std::sync::mpsc;

    const RESULT: &str = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";

    fn tiny_events() -> String {
        "data:x\n\n".repeat(131_072)
    }

    fn fixed_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    // HTTP chunks preserve the splits even when TCP combines writes.
    fn chunked_response<'a>(chunks: impl IntoIterator<Item = &'a str>) -> String {
        let mut wire = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        );
        for chunk in chunks {
            write!(wire, "{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
        }
        wire.push_str("0\r\n\r\n");
        wire
    }

    fn serve(method: &'static str, response: String) -> (String, thread::JoinHandle<()>) {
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
                    stream.write_all(response.as_bytes()).unwrap();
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

    async fn call(response: String, limit: Option<usize>) -> Result<serde_json::Value, McpError> {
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

    #[tokio::test]
    async fn tools_list_rejects_many_non_json_events_promptly() {
        let _guard = test_guard().await;
        promptly(|| async {
            let (url, server) = serve("tools/list", fixed_response(&tiny_events()));
            let mut manager = McpManager::new();
            manager.connect(&url, Some("http")).await.unwrap();
            let result = manager.list_tools_for_server("127.0.0.1").await;
            server.join().unwrap();
            assert!(matches!(result, Err(McpError::ConnectionFailed(_))));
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
    async fn tool_call_handles_split_event_boundary_and_split_crlf() {
        let _guard = test_guard().await;
        let body = RESULT.trim_end();
        for (left, right) in [("\n", "\n"), ("\r", "\n\r\n"), ("\r\n\r", "\n")] {
            let first = format!("{body}{left}");
            let response = chunked_response([first.as_str(), right]);
            assert_eq!(call(response, None).await.unwrap(), json!({"ok":true}));
        }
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
