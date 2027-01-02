mod sse_utf8 {
    use super::sse_responses::{call, chunked_response};
    use super::*;

    const PREFIX: &[u8] = b"data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"text\":\"";
    const SUFFIX: &[u8] = b"\"}}\n\n";

    fn event(text: &[u8]) -> Vec<u8> {
        [PREFIX, text, SUFFIX].concat()
    }

    #[tokio::test]
    async fn tool_call_preserves_utf8_at_every_split() {
        let _guard = test_guard().await;
        for character in ["é", "€", "🦀"] {
            let text = format!("a{character}b");
            let body = event(text.as_bytes());
            for split in 1..character.len() {
                let (left, right) = body.split_at(PREFIX.len() + 1 + split);
                let result = call(chunked_response([left, right]), None).await.unwrap();
                assert_eq!(result["text"], text, "{character} split after byte {split}");
            }
        }
    }

    #[tokio::test]
    async fn tool_call_preserves_utf8_one_byte_per_chunk() {
        let _guard = test_guard().await;
        let text = "aé€🦀b";
        let body = event(text.as_bytes());
        let result = call(chunked_response(body.chunks(1)), None).await.unwrap();
        assert_eq!(result["text"], text);
    }

    #[tokio::test]
    async fn tool_call_replaces_invalid_utf8_across_chunks_once() {
        let _guard = test_guard().await;
        let text = b"a\xe2\x82Xb";
        let body = event(text);
        let (left, right) = body.split_at(PREFIX.len() + 2);
        let result = call(chunked_response([left, right]), None).await.unwrap();
        assert_eq!(result["text"], String::from_utf8_lossy(text).as_ref());
    }

    #[tokio::test]
    async fn tool_call_replaces_invalid_and_incomplete_utf8() {
        let _guard = test_guard().await;
        let text = b"a\xffb\xf0\x9f";
        // An SSE comment puts a second incomplete sequence right before the blank line.
        let response = chunked_response([PREFIX, text, b"\"}}\n: \xe2\x82", b"\n\n"]);
        let result = call(response, None).await.unwrap();
        assert_eq!(result["text"], String::from_utf8_lossy(text).as_ref());
    }

    #[tokio::test]
    async fn tool_call_counts_body_bytes_before_utf8_replacement() {
        let _guard = test_guard().await;
        let text = b"a\xffb\xc3\xa9";
        let size = PREFIX.len() + text.len() + SUFFIX.len();
        let response = || chunked_response([PREFIX, text, SUFFIX]);
        let result = call(response(), Some(size)).await.unwrap();
        assert_eq!(result["text"], String::from_utf8_lossy(text).as_ref());
        let error = call(response(), Some(size - 1)).await.unwrap_err();
        assert!(
            matches!(error, McpError::ResponseTooLarge { limit_bytes } if limit_bytes == size - 1)
        );
    }
}
