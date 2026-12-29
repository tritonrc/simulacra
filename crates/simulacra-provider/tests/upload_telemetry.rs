#![cfg(feature = "anthropic")]

#[allow(dead_code)]
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
mod support;

use std::time::Duration;

use native_telemetry::{capture, install_with_trace_target};
use serde_json::json;
use simulacra_provider::{ModelRef, ProviderFileError::*};
use support::{CannedResponse, FakeHttpClient};
use tokio::net::TcpSocket;

#[tokio::test(flavor = "current_thread")]
async fn upload_signals_report_bounded_outcomes_without_private_data() {
    const KEY: &str = "s078-telemetry-private-key";
    const NAME: &str = "s078-telemetry-private.png";
    const IMAGE: &str = "s078-telemetry-private-image-data";
    const ECHO: &str = "s078-telemetry-private-upstream-echo";
    const PREFIX: &str = "/s078-telemetry-private-base";
    const QUERY_VALUE: &str = "s078-telemetry-private-query";
    const ID: &str = "file_s078_telemetry_private";

    install_with_trace_target(Some("simulacra_provider"));
    let refused = TcpSocket::new_v4().unwrap();
    refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let invalid_name = format!("{NAME}\n");
    let success = || CannedResponse::json(200, json!({"id": ID}));
    let echo = |status| {
        CannedResponse::json(
            status,
            json!({"error": format!("{ECHO} {NAME} {KEY} {IMAGE}")}),
        )
    };
    for (filename, response, expected, error_type, request_count) in [
        (NAME, Some(success()), Ok(ID.to_owned()), None, 1),
        (NAME, Some(echo(503)), Err(Status(503)), Some("status"), 1),
        (
            NAME,
            Some(echo(200)),
            Err(MalformedResponse),
            Some("malformed_response"),
            1,
        ),
        (NAME, None, Err(Transport), Some("transport"), 0),
        (
            &invalid_name,
            Some(success()),
            Err(InvalidInput),
            Some("invalid_input"),
            0,
        ),
    ] {
        let fake = response.map(FakeHttpClient::new);
        let addr = fake
            .as_ref()
            .map_or_else(|| refused.local_addr().unwrap(), |fake| fake.addr);
        let endpoint = format!("http://{addr}{PREFIX}?token={QUERY_VALUE}");
        let store = "anthropic/claude-sonnet-5"
            .parse::<ModelRef>()
            .unwrap()
            .bind(KEY)
            .unwrap()
            .with_base_url(&endpoint)
            .unwrap()
            .file_store()
            .unwrap();
        let (result, recorded) = capture(store.upload(
            filename,
            "image/png",
            IMAGE.as_bytes().to_vec(),
            Duration::from_secs(3600),
        ))
        .await;

        let logs = recorded.logs();
        for private in [
            KEY,
            NAME,
            IMAGE,
            ECHO,
            ID,
            PREFIX,
            QUERY_VALUE,
            &addr.to_string(),
        ] {
            assert!(
                !logs.contains(private),
                "upload telemetry disclosed private data"
            );
        }
        if let Some(fake) = fake {
            assert_eq!(fake.requests.lock().unwrap().len(), request_count);
        }
        assert_eq!(result, expected);

        let (outcome, level, message) = if error_type.is_some() {
            ("error", "WARN", "provider file upload failed")
        } else {
            ("success", "INFO", "provider file uploaded")
        };
        let mut closes = logs.lines().filter(|line| {
            line.contains("provider_file_upload{")
                && line.split_ascii_whitespace().any(|word| word == "close")
        });
        let span = closes.next().expect("upload span close");
        assert!(closes.next().is_none(), "one upload span per call");
        let (_, fields) = span.split_once("provider_file_upload{").unwrap();
        assert_eq!(field(fields, "gen_ai.provider.name"), Some("anthropic"));
        assert_eq!(field(fields, "outcome"), Some(outcome));
        assert_eq!(field(fields, "error.type"), error_type);

        let mut events = logs.lines().filter(|line| {
            line.contains("provider file upload failed") || line.contains("provider file uploaded")
        });
        let event = events.next().expect("upload result log");
        assert!(events.next().is_none(), "one result log per call");
        assert!(event.contains(message));
        assert_eq!(event.split_whitespace().next(), Some(level));
        assert_eq!(field(event, "error_type"), error_type);

        let mut durations = recorded.measurements("simulacra.provider.file_upload.duration");
        let (elapsed, labels) = durations.next().expect("upload duration");
        assert!(elapsed.is_finite() && elapsed >= 0.0);
        assert!(durations.next().is_none(), "one duration per call");
        assert_eq!(labels.len(), 2);
        for (key, value) in [("gen_ai.provider.name", "anthropic"), ("outcome", outcome)] {
            assert!(
                labels
                    .iter()
                    .any(|attr| attr.key.as_str() == key && attr.value.as_str() == value)
            );
        }
    }
}

fn field<'a>(fields: &'a str, name: &str) -> Option<&'a str> {
    fields
        .split_ascii_whitespace()
        .filter_map(|word| word.trim_end_matches(['}', ':']).split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value.trim_matches('"')))
}
