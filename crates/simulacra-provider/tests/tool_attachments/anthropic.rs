use super::*;
use simulacra_provider::{ProviderFileError, ProviderFileStore};
use std::time::Duration;
use support::CapturedRequest;

const NAME: &str = "private-s078.png";
const QUOTED_NAME: &str = r#"private-"s078".png"#;
const PAYLOAD: &[u8] = b"\x89PNG\0private-s078-bytes";
const MIN_TTL: u64 = 3600;
const MAX_TTL: u64 = 7_776_000;
const PREFIX: &str = "/binding-prefix";
const QUERY: &str = "token=s078-private-query%2F&mode=files";

fn store_at(endpoint: &str) -> ProviderFileStore {
    bind("anthropic/claude-sonnet-5", KEY, endpoint)
        .file_store()
        .unwrap()
}

async fn upload(store: &ProviderFileStore, ttl: u64) -> Result<String, ProviderFileError> {
    store
        .upload(NAME, MEDIA, PAYLOAD.to_vec(), Duration::from_secs(ttl))
        .await
}

#[tokio::test]
async fn cloned_stores_upload_to_their_bound_origin_and_the_file_id_replays() {
    // Both calls share an origin. Each decoder reads its own fields from the fixture.
    let upstream = FakeHttpClient::new(CannedResponse::json(
        200,
        json!({
            "id":FILE_ID, "type":"file", "filename":NAME, "mime_type":MEDIA,
            "size_bytes":PAYLOAD.len(), "created_at":"2026-06-01T00:00:00Z", "downloadable":false,
            "model":"claude-sonnet-5", "stop_reason":"end_turn",
            "content":[{"type":"text","text":"ok"}], "usage":{"input_tokens":5,"output_tokens":1}
        }),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = format!("http://{}", listener.local_addr().unwrap());
    let second_request = tokio::spawn(async move {
        let (mut stream, request) = read_post(listener).await;
        let response = CannedResponse::json(201, json!({"id":"file_second"}));
        support::write_http_response(&mut stream, &response).unwrap();
        request
    });
    let port = upstream.addr.port().to_string();
    let endpoint = format!("http://localhost:{port}{PREFIX}?{QUERY}");
    let model = bind("anthropic/claude-sonnet-5", KEY, &endpoint);
    let store = model.file_store().unwrap().clone();
    let other_key = "s078-other-key";
    let other = bind("anthropic/claude-sonnet-5", other_key, &second);
    let other_store = other.file_store().unwrap();
    let debug = format!("{store:?}");
    for secret in [
        KEY,
        "localhost",
        port.as_str(),
        PREFIX,
        "s078-private-query",
    ] {
        assert!(
            !debug.contains(secret),
            "store Debug disclosed binding data"
        );
    }

    let id = upload(&store, MIN_TTL).await.unwrap();
    assert_eq!(id, FILE_ID);
    let other_id = other_store
        .upload(
            QUOTED_NAME,
            MEDIA,
            PAYLOAD.to_vec(),
            Duration::from_secs(MAX_TTL),
        )
        .await
        .unwrap();
    assert_eq!(other_id, "file_second");
    let request = upstream.first_request();
    assert_eq!(request.path, format!("{PREFIX}/v1/files?{QUERY}"));
    assert_multipart(&request, KEY, MIN_TTL, &[r#""private-s078.png""#]);
    let request = second_request.await.unwrap();
    assert_eq!(request.path, "/v1/files");
    assert_multipart(
        &request,
        other_key,
        MAX_TTL,
        &[r#""private-\"s078\".png""#, r#""private-%22s078%22.png""#],
    );

    model
        .agent()
        .chat(&replay_history(&id), &[], &mut fresh_budget())
        .await
        .unwrap();
    let requests = upstream.requests.lock().unwrap();
    let [_, chat] = requests.as_slice() else {
        panic!("expected one upload and one chat")
    };
    assert_eq!(chat.path, format!("{PREFIX}/v1/messages?{QUERY}"));
    let body: serde_json::Value = serde_json::from_slice(&chat.body).unwrap();
    let result = &body["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "shot_1");
    assert_eq!(
        result["content"],
        json!([
            {"type":"text","text":"Screenshot captured"},
            {"type":"image","source":{"type":"base64","media_type":MEDIA,"data":INLINE}},
            {"type":"image","source":{"type":"file","file_id":id}}
        ])
    );
    assert!(!body.to_string().contains(PRIVATE_IMAGE));
}

// The shared fixture records path, headers and body but discards the method.
async fn read_post(listener: tokio::net::TcpListener) -> (std::net::TcpStream, CapturedRequest) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut prefix = [0; 5];
    loop {
        let bytes = stream.peek(&mut prefix).await.unwrap();
        assert_ne!(bytes, 0, "connection closed before the request line");
        if bytes == prefix.len() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(&prefix, b"POST ");
    let mut stream = stream.into_std().unwrap();
    tokio::task::spawn_blocking(move || {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = support::read_http_request(&mut stream).unwrap();
        (stream, request)
    })
    .await
    .unwrap()
}

fn assert_multipart(request: &CapturedRequest, key: &str, ttl: u64, filenames: &[&str]) {
    assert_eq!(request.headers["x-api-key"], key);
    assert!(!request.headers.contains_key("authorization"));
    assert_eq!(request.headers["anthropic-version"], "2023-06-01");
    let boundary = request.headers["content-type"]
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let delimiter = format!("--{}", boundary.trim_matches('"'));
    let body = String::from_utf8_lossy(&request.body);
    let file = body
        .split(&delimiter)
        .find(|part| part.contains(r#"name="file""#))
        .unwrap();
    let (headers, _) = file.split_once("\r\n\r\n").unwrap();
    let filename = headers
        .lines()
        .find_map(|line| line.split_once("; filename=").map(|(_, value)| value))
        .unwrap();
    assert!(filenames.contains(&filename), "unexpected filename quoting");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: image/png")
    );
    let payload = [b"\r\n\r\n".as_slice(), PAYLOAD, b"\r\n"].concat();
    assert!(
        request
            .body
            .windows(payload.len())
            .any(|part| part == payload)
    );
    let expires = r#"name="expires_in_seconds""#;
    let value = format!("\r\n\r\n{ttl}\r\n");
    assert!(
        body.split(&delimiter)
            .any(|part| part.contains(expires) && part.ends_with(&value))
    );
}

#[tokio::test]
async fn rejects_invalid_upload_metadata_before_http() {
    let fake = FakeHttpClient::new(CannedResponse::json(200, json!({"id":FILE_ID})));
    let store = store_at(&fake.base_url());
    for (name, media, ttl) in [
        ("", MEDIA, MIN_TTL),
        ("private-control-name\rs078.png", MEDIA, MIN_TTL),
        ("private-control-name\ns078.png", MEDIA, MIN_TTL),
        ("private-control-name\0s078.png", MEDIA, MIN_TTL),
        (NAME, "invalid-s078-media", MIN_TTL),
        (NAME, "image/png\r\nX-S078: private-control-media", MIN_TTL),
        (NAME, MEDIA, MIN_TTL - 1),
        (NAME, MEDIA, MAX_TTL + 1),
    ] {
        let error = store
            .upload(name, media, PAYLOAD.to_vec(), Duration::from_secs(ttl))
            .await
            .unwrap_err();
        assert_private(
            &error,
            &[
                &fake.base_url(),
                name,
                media,
                "private-control-name",
                "private-control-media",
            ],
        );
        assert_eq!(
            error,
            ProviderFileError::InvalidInput,
            "{name:?}, {media:?}, {ttl}"
        );
    }
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stalled_upload_has_a_sixty_second_deadline() {
    use tokio::time::{Instant, advance, timeout_at};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let store = store_at(&format!("http://{}", listener.local_addr().unwrap()));
    // A blocking task keeps Tokio from auto-advancing during the socket handshake.
    let (release, guard) = std::sync::mpsc::channel::<()>();
    let mut clock_guard =
        tokio::task::spawn_blocking(move || guard.recv_timeout(Duration::from_secs(5)));
    let start = Instant::now();
    let pending = upload(&store, MIN_TTL);
    tokio::pin!(pending);
    let (_stalled_stream, request) = tokio::select! {
        request = read_post(listener) => request,
        result = &mut pending => panic!("upload ended before the request arrived: {result:?}"),
        _ = &mut clock_guard => panic!("loopback server did not receive the request"),
    };
    assert_eq!(request.path, "/v1/files");
    assert_eq!(start.elapsed(), Duration::ZERO);
    advance(Duration::from_secs(59)).await;
    tokio::select! {
        biased;
        result = &mut pending => panic!("upload ended before its deadline: {result:?}"),
        () = std::future::ready(()) => {}
    }
    let deadline = start + Duration::from_secs(60);
    drop(release);
    let result = timeout_at(deadline + Duration::from_millis(100), pending)
        .await
        .expect("upload exceeded its 60-second deadline");
    assert!(Instant::now() >= deadline);
    assert!(matches!(result, Err(ProviderFileError::Transport)));
    assert_eq!(
        clock_guard.await.unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
}

#[tokio::test]
async fn upload_errors_are_typed_and_private_without_redirects_or_retries() {
    let target = FakeHttpClient::new(CannedResponse::json(200, json!({"id":"file_redirect"})));
    let rejected = json!({"id":FILE_ID, "error":"private-response"}).to_string();
    let statuses = [307, 401, 429, 503].map(|status| (status, rejected.as_str()));
    let malformed = ["private-response", r#"{"id":""}"#, r#"{"id":42}"#, "{}"];
    for (status, body) in statuses
        .into_iter()
        .chain(malformed.map(|body| (200, body)))
    {
        let mut response = CannedResponse::json(status, json!({}));
        response.body = body.as_bytes().to_vec();
        if status == 307 {
            response
                .headers
                .push(("location".into(), target.base_url()));
        }
        let fake = FakeHttpClient::new(response);
        let error = upload(&store_at(&fake.base_url()), MIN_TTL)
            .await
            .unwrap_err();
        match status {
            200 => assert!(matches!(error, ProviderFileError::MalformedResponse)),
            _ => assert!(matches!(error, ProviderFileError::Status(code) if code == status)),
        }
        assert_private(&error, &[&fake.base_url(), &target.base_url()]);
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }
    assert!(target.requests.lock().unwrap().is_empty());

    // Reserve a port without listening so the connection is refused.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let store = store_at(&endpoint);
    let error = upload(&store, MIN_TTL).await.unwrap_err();
    assert!(matches!(error, ProviderFileError::Transport));
    assert_private(&error, &[&endpoint]);
}

fn upload_response_at_cap() -> CannedResponse {
    let mut response = CannedResponse::json(200, json!({"id": FILE_ID}));
    response.body.resize(64 * 1024, b' ');
    response
}

#[tokio::test]
async fn upload_response_body_cap_is_inclusive() {
    let fake = FakeHttpClient::new(upload_response_at_cap());
    assert_eq!(
        upload(&store_at(&fake.base_url()), MIN_TTL).await.unwrap(),
        FILE_ID
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn upload_rejects_oversized_chunked_response_before_body_ends() {
    use tokio::{io::AsyncWriteExt, net::TcpStream, time::timeout};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let store = store_at(&format!("http://{}", listener.local_addr().unwrap()));
    let serve = async {
        let (stream, request) = read_post(listener).await;
        assert_eq!(request.path, "/v1/files");
        stream.set_nonblocking(true).unwrap();
        let mut stream = TcpStream::from_std(stream).unwrap();
        let body = upload_response_at_cap().body;
        let mut wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            body.len()
        )
        .into_bytes();
        wire.extend_from_slice(&body);
        // One byte over the cap, with no terminating chunk.
        wire.extend_from_slice(b"\r\n1\r\n \r\n");
        stream.write_all(&wire).await.unwrap();
        stream
    };
    // join! retains the server socket until the upload resolves or the timeout drops it.
    let (result, _open_stream) = timeout(Duration::from_secs(4), async {
        tokio::join!(upload(&store, MIN_TTL), serve)
    })
    .await
    .expect("upload did not reject the oversized response while the body was still open");
    assert_eq!(result, Err(ProviderFileError::MalformedResponse));
}

fn assert_private(error: &ProviderFileError, private: &[&str]) {
    for text in [format!("{error:?}"), error.to_string()] {
        let sentinels = [KEY, NAME, FILE_ID, "private-response", "private-s078-bytes"];
        for secret in sentinels
            .into_iter()
            .chain(private.iter().copied())
            .filter(|secret| !secret.is_empty())
        {
            let disclosed = text.contains(secret);
            assert!(!disclosed, "upload error disclosed private data");
        }
    }
}
