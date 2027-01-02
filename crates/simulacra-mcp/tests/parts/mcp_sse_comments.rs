async fn assert_call_after(prefix: &str) {
    let body = format!("{prefix}{RESULT}");
    let result = call(fixed_response(&body), None).await.unwrap();
    assert_eq!(result, json!({"ok": true}));
}

#[tokio::test]
async fn tool_call_skips_a_comment_before_the_result() {
    let _guard = test_guard().await;
    assert_call_after(": ping\n\n").await;
}

#[tokio::test]
async fn tool_call_skips_several_comments() {
    let _guard = test_guard().await;
    assert_call_after(": one\r\n\r\n: two\r\n\r\n: three\r\n\r\n").await;
}

#[tokio::test]
async fn tool_call_ignores_a_comment_between_data_lines() {
    let _guard = test_guard().await;
    let body = concat!(
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\n",
        ": ping\n",
        "data: \"result\":{\"ok\":true}}\n\n",
    );
    assert_eq!(
        call(fixed_response(body), None).await.unwrap(),
        json!({"ok": true})
    );
}

#[tokio::test]
async fn tool_call_skips_an_event_type_without_data() {
    let _guard = test_guard().await;
    assert_call_after("event: keepalive\n\n").await;
}

#[tokio::test]
async fn tool_call_skips_an_id_without_data() {
    let _guard = test_guard().await;
    assert_call_after("id: 42\n\n").await;
}

#[tokio::test]
async fn tool_call_skips_extra_blank_lines() {
    let _guard = test_guard().await;
    assert_call_after("\n\n\n").await;
}

#[tokio::test]
async fn tool_call_reads_the_chunk_after_a_comment() {
    let _guard = test_guard().await;
    let response = chunked_response([": ping\n\n", RESULT]);
    assert_eq!(call(response, None).await.unwrap(), json!({"ok": true}));
}

#[tokio::test]
async fn tool_call_reads_an_event_split_after_a_comment() {
    let _guard = test_guard().await;
    let (start, end) = RESULT.split_at(2);
    let with_comment = format!("data:x\n\n: ping\n\n{start}");
    for chunks in [
        vec![with_comment.as_str(), end],
        vec!["data:x\n\n: ping\n", "\r", "\n", RESULT],
    ] {
        let result = call(chunked_response(chunks.iter().copied()), None).await;
        assert_eq!(result.unwrap(), json!({"ok": true}), "{chunks:?}");
    }
}

#[tokio::test]
async fn tool_call_reports_protocol_error_for_comments_only() {
    let _guard = test_guard().await;
    let error = call(fixed_response(": ping\n\n: pong\n\n"), None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpError::ProtocolError(message)
            if message == "SSE stream closed without delivering a JSON-RPC response"
    ));
}

async fn list_from_sse(body: &str) -> Result<Vec<simulacra_mcp::ToolDefinition>, McpError> {
    let (url, server) = serve("tools/list", fixed_response(body));
    let mut manager = McpManager::new();
    manager.connect(&url, Some("http")).await.unwrap();
    let result = manager.list_tools_for_server("127.0.0.1").await;
    server.join().unwrap();
    result
}

#[tokio::test]
async fn tools_list_reads_the_result_after_many_comments_promptly() {
    let _guard = test_guard().await;
    promptly(|| async {
        let response = json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{
            "name":"test_tool","description":"test","inputSchema":{"type":"object"}
        }]}});
        let body = format!("{}data: {response}\n\n", ": ping\n\n".repeat(131_072));
        let tools = list_from_sse(&body).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "test_tool");
    });
}

#[tokio::test]
async fn tools_list_reports_handshake_failure_for_comments_only() {
    let _guard = test_guard().await;
    let result = list_from_sse(": ping\n\n: pong\n\n").await;
    assert!(matches!(
        result,
        Err(McpError::ConnectionFailed(message))
            if message == "MCP handshake failed for server 127.0.0.1"
    ));
}
