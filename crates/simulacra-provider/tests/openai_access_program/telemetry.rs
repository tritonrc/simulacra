use super::*;
use native_telemetry::{Capture, capture};

const ATTRIBUTE: &str = "openai.response.cyber_access_program";
const MARKER: &str = "private-program-marker";

fn recorded_program(recorded: &Capture) -> Option<&str> {
    recorded
        .chat_span(MODEL)
        .split_ascii_whitespace()
        .filter_map(|word| word.trim_end_matches(['}', ':']).split_once('='))
        .find_map(|(key, value)| (key == ATTRIBUTE).then_some(value.trim_matches('"')))
}

/// Serve one reply naming `access_programs`, and capture the call's signals.
async fn observe(mode: &str, asked: bool, access_programs: Option<Value>) -> Capture {
    let server = upstream(reply(access_programs.clone()));
    let mut model = at(plain(MODEL), &server);
    if asked {
        model = blue(model);
    }
    let (result, recorded) = capture(call(mode, &model)).await;
    let response =
        result.unwrap_or_else(|error| panic!("{mode} {access_programs:?}: reply failed: {error}"));
    assert_eq!(response.message.content, "hi");
    recorded
}

#[tokio::test(flavor = "current_thread")]
async fn the_chat_span_records_a_recognised_program_asked_for_or_not() {
    for program in ["standard", "daybreak_blue"] {
        for asked in [false, true] {
            for mode in MODES {
                let recorded = observe(mode, asked, Some(json!({"cyber":program}))).await;
                assert_eq!(
                    recorded_program(&recorded),
                    Some(program),
                    "{mode}, asked={asked}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_unrecognised_program_is_recorded_as_other_without_its_text() {
    let suffixed = format!("daybreak_blue-{MARKER}");
    for program in [MARKER, &suffixed, "Daybreak_Blue", " standard", ""] {
        for mode in ["agent", "side streamed"] {
            let recorded = observe(mode, true, Some(json!({"cyber":program}))).await;
            assert_eq!(
                recorded_program(&recorded),
                Some("other"),
                "{mode} {program:?}"
            );
            recorded.assert_response_metadata_private(&[MARKER, "Daybreak_Blue"], mode);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_missing_or_non_string_program_records_nothing() {
    for mode in ["agent", "agent streamed"] {
        // Without this the absence checks below would hold with no recording at all.
        let control = observe(mode, true, Some(json!({"cyber":"standard"}))).await;
        assert_eq!(recorded_program(&control), Some("standard"), "{mode}");
        for value in [
            None,
            Some(Value::Null),
            Some(json!({})),
            Some(json!("daybreak_blue")),
            Some(json!({"bio":"daybreak_blue"})),
            Some(json!({"cyber":null})),
            Some(json!({"cyber":7})),
            Some(json!({"cyber":true})),
            Some(json!({"cyber":[MARKER]})),
            Some(json!({"cyber":{"name":MARKER}})),
        ] {
            let recorded = observe(mode, true, value.clone()).await;
            assert_eq!(recorded_program(&recorded), None, "{mode} {value:?}");
            recorded.assert_response_metadata_private(&[MARKER], mode);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_reply_rejected_after_decoding_records_no_program() {
    for mode in ["agent", "agent streamed"] {
        for (tool, accepted) in [("lookup", true), ("unoffered", false)] {
            let mut output = reply(Some(json!({"cyber":"standard"})));
            output["output"] = json!([{"type":"function_call","call_id":"call_access",
                                       "name":tool,"arguments":"{}","status":"completed"}]);
            let server = upstream(output);
            let model = at(plain(MODEL), &server);
            let (result, recorded) = capture(call(mode, &model)).await;
            if accepted {
                result.unwrap();
                assert_eq!(recorded_program(&recorded), Some("standard"), "{mode}");
            } else {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, ProviderError::UnofferedTool { .. }),
                    "{mode}: {error:?}"
                );
                assert_eq!(recorded_program(&recorded), None, "{mode}");
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_client_does_not_carry_a_program_into_its_next_call() {
    for streamed in [false, true] {
        let named = reply(Some(json!({"cyber":"standard"})));
        let server = upstream_in_turn(vec![named, reply(None)]);
        let client = at(plain(MODEL), &server).agent();
        for expected in [Some("standard"), None] {
            let messages = [user_message("inspect")];
            let mut budget = fresh_budget();
            let (result, recorded) = capture(async {
                if streamed {
                    let streaming = client.as_streaming().unwrap();
                    streaming
                        .chat_stream(&messages, &[], &mut budget, &NullStreamSink)
                        .await
                } else {
                    client.chat(&messages, &[], &mut budget).await
                }
            })
            .await;
            result.unwrap();
            assert_eq!(recorded_program(&recorded), expected, "streamed={streamed}");
        }
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }
}
