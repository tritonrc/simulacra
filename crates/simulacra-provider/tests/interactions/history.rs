use super::*;
use simulacra_types::{Message, ProviderContentBlock, Role};

#[path = "../support/hydrated_text.rs"]
mod hydrated_text;
use hydrated_text::{HydratedText, use_legacy_text_positions};

pub(super) fn result(id: &str, content: &str) -> Message {
    Message {
        role: Role::Tool,
        tool_call_id: Some(id.into()),
        ..user_message(content)
    }
}

fn system(content: &str) -> Message {
    Message {
        role: Role::System,
        ..user_message(content)
    }
}

pub(super) fn steps(body: &Value) -> &[Value] {
    body["input"].as_array().expect("ordered input steps")
}

pub(super) fn assert_calls(reply: &ProviderResponse) {
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    let calls: Vec<_> = reply
        .message
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call.name.as_str(), &call.arguments))
        .collect();
    assert_eq!(
        calls,
        [
            ("a", "lookup", &json!({"q":"one"})),
            ("b", "other", &json!({"q":"two"}))
        ]
    );
}

#[tokio::test]
async fn forced_parallel_turn_replays_native_and_hydrated_history_without_leaks() {
    let call_a = call("a", "lookup", json!({"q":"one"}));
    let call_b = call("b", "other", json!({"q":"two"}));
    let thoughts = ["c2lnbmF0dXJlLUE=", "c2lnbmF0dXJlLUI="];
    let text = text_step("model_output", "Looking up both.");
    let native = vec![
        json!({"type":"thought","signature":thoughts[0],"summary":[{"type":"text","text":"private-thought"}]}),
        text.clone(),
        call_a.clone(),
        json!({"type":"thought","signature":thoughts[1]}),
        call_b.clone(),
    ];
    let tools = [tool("lookup"), tool("other")];
    let messages = [
        system("Leading guidance"),
        user_message("Find both"),
        Message::request_hint("current hint"),
    ];
    let fake = upstream(interaction("requires_action", vec![call_a.clone()]));
    let agent = resolved(&fake.base_url()).agent();
    let reply = agent
        .chat_forcing_tool(&messages, &tools, &mut fresh_budget(), "lookup")
        .await
        .unwrap();
    assert_eq!(reply.finish_reason, FinishReason::ToolUse);
    assert_eq!(reply.message.tool_calls.len(), 1);
    assert_eq!(reply.message.tool_calls[0].name, "lookup");
    let body = wire(&fake, 0);
    assert_eq!(
        body["generation_config"]["tool_choice"]["allowed_tools"],
        json!({"mode":"any","tools":["lookup"]})
    );
    let definitions = body["tools"].as_array().unwrap();
    assert_eq!(definitions.len(), tools.len());
    for tool in &tools {
        let def = definitions
            .iter()
            .find(|def| def["name"] == tool.name)
            .unwrap();
        assert_eq!(def["type"], "function");
        assert_eq!(def["description"], tool.description);
        assert_eq!(def["parameters"], tool.input_schema);
    }

    for status in ["requires_action", "completed"] {
        let fake = upstream(interaction(status, native.clone()));
        let reply = resolved(&fake.base_url())
            .agent()
            .chat(&messages, &tools, &mut fresh_budget())
            .await
            .unwrap();
        assert_calls(&reply);
        assert_eq!(reply.message.content, "Looking up both.");
        assert_eq!(reply.message.role, Role::Assistant);
        assert_usage(&reply);
        if status == "requires_action" {
            continue;
        }

        let image_types = [
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/heic",
            "image/heif",
            "image/gif",
        ];
        let mut screenshot = result("a", "first result");
        for mime_type in image_types {
            screenshot.provider_content.push(ProviderContentBlock {
                provider: "anthropic".into(),
                value: json!({"type":"image","source":{"type":"base64","media_type":mime_type,"data":"QUJD"}}),
            });
        }
        let mut history = vec![
            messages[0].clone(),
            messages[1].clone(),
            Message::request_hint("obsolete hint"),
            reply.message,
            result("a", "superseded result"),
            result("b", "second result"),
            screenshot,
            result("orphan", "orphan result"),
            system("Later guidance"),
            user_message("Continue"),
            messages[2].clone(),
        ];
        history[3].provider_content.push(ProviderContentBlock {
            provider: "anthropic".into(),
            value: json!({"type":"thinking","thinking":"foreign-private-block"}),
        });

        let follow_up = text_upstream();
        let agent = resolved(&follow_up.base_url()).agent();
        agent
            .chat(&history, &tools, &mut fresh_budget())
            .await
            .unwrap();
        let body = wire(&follow_up, 0);
        assert!(
            body["system_instruction"]
                .to_string()
                .contains("Leading guidance")
        );
        let encoded = body.to_string();
        for text in ["Later guidance", "current hint"] {
            assert_eq!(encoded.matches(text).count(), 1, "{text}");
        }
        let label = "[Note from the agent runtime for this step only, not from the user]";
        assert_eq!(
            steps(&body).last(),
            Some(&text_step("user_input", &format!("{label}\ncurrent hint")))
        );
        assert_eq!(encoded.matches("for this step only").count(), 1);
        let guidance_label = steps(&body)
            .iter()
            .flat_map(|step| step["content"].as_array().into_iter().flatten())
            .filter_map(|part| part["text"].as_str())
            .find_map(|text| text.strip_suffix("Later guidance"))
            .expect("later guidance in the input");
        assert!(guidance_label.to_ascii_lowercase().contains("runtime"));
        for private in [
            "obsolete hint",
            "foreign-private-block",
            "orphan result",
            "superseded result",
        ] {
            assert!(!encoded.contains(private), "{private}");
        }
        assert_replayed_turn(&body, &native);
        let input = steps(&body);
        let results = [(&call_a, "first result"), (&call_b, "second result")];
        assert_results(input, &results);
        let first = input
            .iter()
            .find(|step| step["type"] == "function_result" && step["call_id"] == "a")
            .unwrap();
        let parts = first["result"].as_array().unwrap();
        for mime_type in image_types {
            assert!(
                parts.contains(&json!({"type":"image","mime_type":mime_type,"data":"QUJD"})),
                "{mime_type}"
            );
        }

        #[cfg(feature = "openai")]
        {
            let other = FakeHttpClient::new(CannedResponse::json(
                200,
                support::success_response_json("stop"),
            ));
            let gateway =
                ResolvedModel::gateway("vendor/model", KEY, &other.base_url(), None, None).unwrap();
            gateway
                .agent()
                .chat(&history, &tools, &mut fresh_budget())
                .await
                .unwrap();
            let outbound = String::from_utf8(other.first_request().body).unwrap();
            for private in [thoughts[0], thoughts[1], "private-thought"] {
                assert!(!outbound.contains(private), "{private}");
            }
        }

        let native_content = std::mem::take(&mut history[3].provider_content);
        agent
            .chat(&history, &tools, &mut fresh_budget())
            .await
            .unwrap();
        let hydrated = wire(&follow_up, 1);
        assert_replayed_turn(&hydrated, &[text.clone(), call_a.clone(), call_b.clone()]);
        assert_results(steps(&hydrated), &results);

        history[3].provider_content = native_content;
        history[3].tool_calls.truncate(1);
        agent
            .chat(&history, &tools, &mut fresh_budget())
            .await
            .unwrap();
        let trimmed = wire(&follow_up, 2);
        // The removed call must stay removed even while its wire metadata is retained.
        assert_replayed_turn(&trimmed, &native[..4]);
        assert_results(steps(&trimmed), &results[..1]);
    }
}

#[tokio::test]
async fn hydrated_multisegment_history_preserves_unchanged_step_order() {
    assert_hydrated_multisegment_history(HydratedText::Unchanged).await;
}

#[tokio::test]
async fn hydrated_multisegment_history_replays_edited_text_at_first_position() {
    assert_hydrated_multisegment_history(HydratedText::Edited("first edited")).await;
}

#[tokio::test]
async fn hydrated_byte_count_only_markers_replay_text_once_at_first_position() {
    assert_hydrated_multisegment_history(HydratedText::LegacyMarkers).await;
}

async fn assert_hydrated_multisegment_history(text: HydratedText<'_>) {
    let lookup = call("a", "lookup", json!({"q":"one"}));
    let mut native = vec![
        json!({"type":"thought","signature":"c2lnbmF0dXJlLUE="}),
        text_step("model_output", "first "),
        lookup.clone(),
        json!({"type":"thought","signature":"c2lnbmF0dXJlLUI="}),
        text_step("model_output", "second"),
    ];
    let tools = [tool("lookup")];
    let user = user_message("Find both");
    let fake = upstream(interaction("completed", native.clone()));
    let reply = resolved(&fake.base_url())
        .agent()
        .chat(std::slice::from_ref(&user), &tools, &mut fresh_budget())
        .await
        .unwrap();
    let mut assistant: Message =
        serde_json::from_slice(&serde_json::to_vec(&reply.message).unwrap()).unwrap();
    assert_eq!(assistant.content, "first second");

    match text {
        HydratedText::Unchanged => {}
        HydratedText::Edited(text) => assistant.content = text.into(),
        HydratedText::LegacyMarkers => use_legacy_text_positions(&mut assistant, 2),
    }
    if !matches!(text, HydratedText::Unchanged) {
        native[1] = text_step("model_output", &assistant.content);
        native.pop();
    }
    let history = [
        user,
        assistant,
        result("a", "found it"),
        user_message("Continue"),
    ];
    let follow_up = text_upstream();
    resolved(&follow_up.base_url())
        .agent()
        .chat(&history, &tools, &mut fresh_budget())
        .await
        .unwrap();
    let body = wire(&follow_up, 0);
    assert_replayed_turn(&body, &native);
    assert_results(steps(&body), &[(&lookup, "found it")]);
    assert_eq!(steps(&body).len(), native.len() + 3);
}

pub(super) fn assert_replayed_turn(body: &Value, expected: &[Value]) {
    let assistant_steps: Vec<_> = steps(body)
        .iter()
        .filter(|step| {
            matches!(
                step["type"].as_str(),
                Some("thought" | "model_output" | "function_call")
            )
        })
        .collect();
    assert_eq!(assistant_steps.len(), expected.len());
    for (actual, expected) in assistant_steps.into_iter().zip(expected) {
        if expected["type"] == "thought" {
            assert_eq!(actual["type"], expected["type"]);
            assert_eq!(actual["signature"], expected["signature"]);
        } else {
            assert_eq!(actual, expected);
        }
    }
}

fn assert_results(input: &[Value], expected: &[(&Value, &str)]) {
    assert_eq!(input[0], text_step("user_input", "Find both"));
    let next_user = input
        .iter()
        .position(|step| {
            step["type"] == "user_input" && step["content"].to_string().contains("Continue")
        })
        .unwrap();
    let results: Vec<_> = input
        .iter()
        .enumerate()
        .filter(|(_, step)| step["type"] == "function_result")
        .collect();
    assert_eq!(results.len(), expected.len());
    for &(call, text) in expected {
        let call_pos = input.iter().position(|step| step == call).unwrap();
        let &(result_pos, result) = results
            .iter()
            .find(|(_, step)| step["call_id"] == call["id"])
            .unwrap();
        assert_eq!(result["name"], call["name"]);
        assert!(
            result["result"] == text
                || result["result"]
                    .as_array()
                    .is_some_and(|blocks| blocks.contains(&json!({"type":"text","text":text}))),
            "{result}"
        );
        assert!(call_pos < result_pos && result_pos < next_user);
    }
}
