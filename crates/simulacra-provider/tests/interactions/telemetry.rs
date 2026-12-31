use super::*;
use native_telemetry::capture;
use simulacra_types::{ProviderContentBlock, Role, ToolCallMessage};

const TELEMETRY_MODEL: &str = "gemini-2.5-flash-telemetry";

#[tokio::test(flavor = "current_thread")]
async fn each_unsendable_tool_image_becomes_safe_text_and_one_warning() {
    let tools = [tool("lookup")];
    let mut assistant = user_message("");
    assistant.role = Role::Assistant;
    assistant.tool_calls.push(ToolCallMessage {
        id: "a".into(),
        name: "lookup".into(),
        arguments: json!({"q":"screenshot"}),
    });
    let url = json!({"type":"url","url":"https://example.test/private-image.png"});
    for (case, source, count) in [
        ("URL", url.clone(), 1),
        (
            "file",
            json!({"type":"file","file_id":"file_s077_private"}),
            1,
        ),
        (
            "invalid base64",
            json!({"type":"base64","media_type":"image/png","data":"s077-private!invalid-base64"}),
            1,
        ),
        (
            "missing data",
            json!({"type":"base64","media_type":"image/png"}),
            1,
        ),
        (
            "missing media type",
            json!({"type":"base64","data":"U1BSSVZBVEU="}),
            1,
        ),
        (
            "image block with text/html MIME type",
            json!({"type":"base64","media_type":"text/html","data":"PHA+cHJpdmF0ZTwvcD4="}),
            1,
        ),
        (
            "unsupported SVG image",
            json!({"type":"base64","media_type":"image/svg+xml","data":"PHN2Zy8+"}),
            1,
        ),
        ("repeated URL", url, 2),
    ] {
        let fake = text_upstream();
        let agent = resolved(&fake.base_url()).agent();
        let mut answer = history::result("a", "Screenshot result");
        answer.provider_content = vec![
            ProviderContentBlock {
                provider: "anthropic".into(),
                value: json!({"type":"image","source":source}),
            };
            count
        ];
        let messages = [user_message("Take a screenshot"), assistant.clone(), answer];
        let (reply, recorded) = capture(agent.chat(&messages, &tools, &mut fresh_budget())).await;
        assert!(reply.is_ok(), "{case} prevented a response");
        assert_eq!(fake.requests.lock().unwrap().len(), 1, "{case}");
        let body = wire(&fake, 0);
        let encoded = body.to_string();
        let logs = recorded.logs();
        for private in ["url", "file_id", "data"]
            .into_iter()
            .filter_map(|key| source[key].as_str())
        {
            assert!(!encoded.contains(private), "{case} leaked on wire");
            assert!(!logs.contains(private), "{case} leaked in telemetry");
        }
        let result = history::steps(&body)
            .iter()
            .find(|step| step["type"] == "function_result" && step["call_id"] == "a")
            .expect("tool result");
        let parts = result["result"].as_array().expect("tool result parts");
        assert!(parts.contains(&json!({"type":"text","text":"Screenshot result"})));
        let notices = parts
            .iter()
            .map(|part| {
                assert_eq!(part["type"], "text", "{case}");
                part["text"].as_str().expect("tool result text")
            })
            .filter(|text| text.contains("unavailable"));
        assert_eq!(notices.count(), count, "{case}");
        let warnings = logs
            .lines()
            .filter(|line| line.trim_start().starts_with("WARN "));
        assert_eq!(warnings.count(), count, "{case}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn buffered_forced_and_streamed_calls_record_final_telemetry() {
    const ID_MARKER: &str = "s088-private-interaction-id";
    const MODEL_MARKER: &str = "s088-private-gemini-model";
    let id = format!("v1_{ID_MARKER}_{KEY}");
    let actual_model = format!("gemini-sk-{MODEL_MARKER}");
    let private_metadata = |mut interaction: Value| {
        interaction["id"] = json!(id);
        interaction["model"] = json!(actual_model);
        interaction
    };
    native_telemetry::install();
    let response = private_metadata(interaction(
        "completed",
        vec![text_step("model_output", "hello")],
    ));
    let fake = upstream(response.clone());
    let forced = upstream(private_metadata(interaction(
        "requires_action",
        vec![call("a", "lookup", json!({"q":"one"}))],
    )));
    let created = json!({
        "event_type": "interaction.created",
        "interaction": {"id": id, "model": actual_model, "status": "in_progress"}
    });
    let mut sse = format!("event: interaction.created\ndata: {created}\n\n").into_bytes();
    sse.extend(stream::canned_turn(response).body);
    let streamed = FakeHttpClient::new(CannedResponse::sse(sse));
    let rejected = FakeHttpClient::new(CannedResponse::json(
        503,
        json!({"error":{"message":KEY},"usage":usage()}),
    ));
    let reference: ModelRef = format!("gemini/{TELEMETRY_MODEL}").parse().unwrap();
    let model = reference.bind(KEY).unwrap();

    let messages = [user_message("hi")];
    for (mode, fake) in [
        ("buffered", &fake),
        ("forced", &forced),
        ("streamed", &streamed),
        ("error", &rejected),
    ] {
        let agent = model
            .clone()
            .with_base_url(&fake.base_url())
            .unwrap()
            .agent();
        let mut budget = fresh_budget();
        budget.used_tokens = budget.max_tokens - 19;
        let before = spent(&budget);
        let (result, recorded) = capture(async {
            match mode {
                "forced" => {
                    agent
                        .chat_forcing_tool(&messages, &[tool("lookup")], &mut budget, "lookup")
                        .await
                }
                "streamed" => chat_stream(&*agent, &mut budget).await,
                _ => chat(&*agent, &mut budget).await,
            }
        })
        .await;
        let request = fake.first_request();
        assert_eq!(fake.requests.lock().unwrap().len(), 1, "{mode}");
        assert_eq!(request.path, "/v1/interactions");
        assert_eq!(request.headers["x-goog-api-key"], KEY);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], TELEMETRY_MODEL, "{mode}");
        assert_eq!(body["stream"] == true, mode == "streamed", "{mode}");
        assert_eq!(body["generation_config"]["max_output_tokens"], 19, "{mode}");
        assert_eq!(spent(&budget), before, "{mode}");
        if mode == "error" {
            let logs = recorded.logs();
            assert!(!logs.contains(KEY), "{mode}");
            let error = result.unwrap_err();
            assert!(matches!(&error, ProviderError::ServerError(_)));
            assert!(error.rejected_usage().is_none());
            assert!(
                logs.contains("error.type") || logs.contains("error_type"),
                "{logs}"
            );
            continue;
        }
        let reply = result.unwrap();
        assert_eq!(
            reply.provider_response_id.as_deref(),
            Some(id.as_str()),
            "{mode}"
        );
        assert_eq!(reply.model, actual_model, "{mode}");
        assert_eq!(reply.token_usage.total(), 27, "{mode}");
        let finish = if mode == "forced" {
            assert_eq!(
                body["generation_config"]["tool_choice"],
                json!({"allowed_tools":{"mode":"any","tools":["lookup"]}})
            );
            let [tool] = reply.message.tool_calls.as_slice() else {
                panic!("expected one forced lookup call");
            };
            assert_eq!(tool.name, "lookup");
            assert_eq!(tool.arguments, json!({"q":"one"}));
            FinishReason::ToolUse
        } else {
            assert_eq!(reply.message.content, "hello", "{mode}");
            FinishReason::EndTurn
        };
        assert_eq!(reply.finish_reason, finish, "{mode}");
        recorded.assert_usage("gemini", TELEMETRY_MODEL, [20, 7, 7], finish.as_raw());
        recorded.assert_response_metadata_private(&[KEY, ID_MARKER, MODEL_MARKER], mode);
    }
}
