use super::*;
use simulacra_provider::ResolvedModel;
use simulacra_types::ToolCallMessage;
use support::NullStreamSink;

const ASTRA: &str = "gpt-6.3-astra";

fn marked(text: &str) -> Value {
    json!([{"type":"input_text","text":text,"prompt_cache_breakpoint":{"mode":"explicit"}}])
}

fn responses(output: Value) -> FakeHttpClient {
    let reply = json!({"id":"resp","status":"completed","model":ASTRA,"output":output,
        "usage":{"input_tokens":12,"output_tokens":5}});
    FakeHttpClient::responding(move |request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        if body["stream"] == true {
            let event = json!({"type":"response.completed","response":reply});
            CannedResponse::sse(format!("data: {event}\n\n").into_bytes())
        } else {
            CannedResponse::json(200, reply.clone())
        }
    })
}

fn call(id: &str) -> Value {
    json!({"type":"function_call","name":"lookup","call_id":id,"arguments":r#"{"id":7}"#})
}

fn result(id: &str, text: &str) -> Message {
    Message {
        role: Role::Tool,
        tool_call_id: Some(id.into()),
        ..user_message(text)
    }
}

#[tokio::test]
async fn only_exact_verified_direct_models_get_lookup_locations() {
    let history = [
        user_message("task"),
        Message {
            role: Role::Assistant,
            provider_content: vec![cache_breakpoint_before()],
            tool_calls: vec![ToolCallMessage {
                id: "a".into(),
                name: "lookup".into(),
                arguments: json!({"id":7}),
            }],
            ..user_message("reply")
        },
        result("a", "record"),
        user_message("wake"),
    ];
    let gateway = upstream(support::success_response_json("stop"));
    let model = ResolvedModel::gateway(ASTRA, "fixture", &gateway.base_url(), None, None).unwrap();
    send(&*model.agent(), &history).await;
    assert!(!body(&gateway, 0).to_string().contains("cache"));
    #[cfg(feature = "gemini")]
    for model in ["gemini-2.5-flash", "gemini-4-carbon"] {
        let server = upstream(json!({
            "id":"interaction","status":"completed","model":model,
            "steps":[{"type":"model_output","content":[{"type":"text","text":"hi"}]}],
            "usage":{"total_input_tokens":4,"total_output_tokens":2}
        }));
        send(&*direct(&server, &format!("gemini/{model}")), &history).await;
        let sent = body(&server, 0);
        assert_eq!(sent["model"], model);
        assert!(!sent.to_string().contains("cache"), "{model}");
    }
    let server = responses(json!([]));
    let unknown = [
        "gpt-6.3-astra-preview",
        "gpt-6",
        "vendor.gpt-6-sol",
        "GPT-6-LUNA",
    ];
    let verified = [
        ASTRA,
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6-sol",
        "gpt-6-luna",
        "gpt-5.6-sol",
    ];
    for model in unknown.iter().chain(&verified) {
        send(&*direct(&server, &format!("openai/{model}")), &history).await;
    }
    for (i, model) in unknown.iter().chain(&verified).enumerate() {
        let sent = body(&server, i);
        assert_eq!(sent["model"], *model);
        if unknown.contains(model) {
            assert!(!sent.to_string().contains("cache"), "{model}");
        }
        let text = |value: &str| {
            if verified.contains(model) {
                marked(value)
            } else {
                json!(value)
            }
        };
        let expected = json!([
            {"role":"user","content":text("task")},
            {"role":"assistant","content":text("reply")},
            call("a"),
            {"type":"function_call_output","call_id":"a","output":text("record")},
            {"role":"user","content":"wake"}
        ]);
        assert_eq!(sent["input"], expected, "{model}");
    }
}

#[tokio::test]
async fn only_a_host_boundary_marks_immediately_preceding_nonempty_system_or_user_text() {
    let server = responses(json!([]));
    let boundary = |role, text: &str, block| Message {
        role,
        provider_content: vec![block],
        ..user_message(text)
    };
    let messages = [
        Message {
            role: Role::System,
            ..user_message("policy")
        },
        boundary(Role::User, "task", cache_breakpoint_before()),
        boundary(Role::Assistant, "answer", marker("anthropic")),
        boundary(Role::User, "suffix", cache_breakpoint_before()),
        boundary(Role::User, "foreign", marker("gemini")),
        boundary(Role::System, "ignored mark", cache_breakpoint_before()),
        user_message(""),
        boundary(Role::User, "wake", cache_breakpoint_before()),
    ];
    let agent = direct(&server, &format!("openai/{ASTRA}"));
    send(&*agent, &messages).await;
    assert_eq!(
        body(&server, 0)["input"],
        json!([
            {"role":"system","content":marked("policy")},
            {"role":"user","content":marked("task")},
            {"role":"assistant","content":marked("answer")},
            {"role":"user","content":"suffix"},
            {"role":"user","content":"foreign"},
            {"role":"system","content":"ignored mark"},
            {"role":"user","content":""},
            {"role":"user","content":"wake"}
        ])
    );
}

#[tokio::test]
async fn last_tool_result_or_assistant_reply_remains_marked_with_or_without_a_hint() {
    let server = responses(json!([call("last")]));
    let agent = direct(&server, &format!("openai/{ASTRA}"));
    let mut history = vec![user_message("inspect")];
    let reply = send(&*agent, &history).await;
    history.extend([reply, result("last", "record")]);
    let answer = Message {
        role: Role::Assistant,
        ..user_message("answer")
    };
    for extra in [None, Some(answer)] {
        history.extend(extra);
        send(&*agent, &history).await;
        let mut hinted = history.clone();
        hinted.push(Message::request_hint("current"));
        send(&*agent, &hinted).await;
    }

    let question = json!({"role":"user","content":"inspect"});
    let tool = json!({"type":"function_call_output","call_id":"last","output":marked("record")});
    let assistant = json!({"role":"assistant","content":marked("answer")});
    let hint = json!({"role":"system","content":"current"});
    let inputs = [1, 2, 3, 4].map(|index| body(&server, index)["input"].take());
    assert_eq!(
        inputs,
        [
            json!([question, call("last"), tool]),
            json!([question, call("last"), tool, hint]),
            json!([question, call("last"), tool, assistant]),
            json!([question, call("last"), tool, assistant, hint]),
        ]
    );
}

#[tokio::test]
async fn changing_suffix_and_growing_history_keep_all_earlier_lookup_locations() {
    let server = responses(json!([call("start")]));
    let agent = direct(&server, &format!("openai/{ASTRA}"));
    let mut history = vec![user_message("question"), Message::request_hint("obsolete")];
    let reply = send(&*agent, &history).await;
    history.extend([reply, result("start", "record")]);
    let mut prefix = vec![
        json!({"role":"user","content":"question"}),
        call("start"),
        json!({"type":"function_call_output","call_id":"start","output":marked("record")}),
    ];

    // Compare two suffixes at every length, even past four lookup locations.
    let mut expected_wakes = Vec::new();
    for index in 0..=5 {
        if index > 0 {
            let prompt = format!("follow-up {index}");
            history.push(user_message(&prompt));
            prefix.push(json!({"role":"user","content":prompt}));
            let text = format!("reply {index}");
            history.push(Message {
                role: Role::Assistant,
                ..user_message(&text)
            });
            prefix.push(json!({"role":"assistant","content":marked(&text)}));
        }
        for suffix in ["morning", "evening"] {
            let tail = format!("wake {index} {suffix}");
            let hint = format!("hint {index} {suffix}");
            let mut wake = history.clone();
            wake.extend([user_message(&tail), Message::request_hint(&hint)]);
            send(&*agent, &wake).await;
            let mut expected = prefix.clone();
            expected.push(json!({"role":"user","content":tail}));
            expected.push(json!({"role":"system","content":hint}));
            expected_wakes.push(Value::Array(expected));
        }
    }
    for (index, expected) in expected_wakes.iter().enumerate() {
        assert_eq!(
            &body(&server, index + 1)["input"],
            expected,
            "wake {}",
            index + 1
        );
    }
}

#[tokio::test]
async fn replay_marks_each_assistant_item_and_plain_tool_output_on_every_delivery_path() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
    let reasoning = json!({"type":"reasoning","id":"rs","encrypted_content":"opaque","summary":[]});
    let text = |phase: &str, text: &str| {
        json!({"type":"message","role":"assistant","phase":phase,
        "content":[{"type":"output_text","text":text}]})
    };
    let server = responses(json!([
        reasoning,
        text("commentary", "checking"),
        text("final_answer", "done"),
        call("a"),
        call("b"),
        call("c")
    ]));
    let agent = direct(&server, &format!("openai/{ASTRA}"));
    let tools = [lookup()];
    let mut budget = fresh_budget();
    let mut history = vec![user_message("inspect")];
    let reply = agent.chat(&history, &tools, &mut budget).await.unwrap();
    history.extend([
        reply.message,
        result("a", ""),
        Message {
            provider_content: vec![ProviderContentBlock::inline_image("image/png", PNG)],
            ..result("b", "photo")
        },
        Message {
            provider_content: vec![cache_breakpoint_before()],
            ..result("c", "plain")
        },
        user_message("wake"),
    ]);
    agent.chat(&history, &tools, &mut budget).await.unwrap();
    agent
        .chat_forcing_tool(&history, &tools, &mut budget, "lookup")
        .await
        .unwrap();
    agent
        .as_streaming()
        .unwrap()
        .chat_stream(&history, &tools, &mut budget, &NullStreamSink)
        .await
        .unwrap();
    let [sent, mut forced, mut streamed] = [1, 2, 3].map(|index| body(&server, index));
    assert_eq!(
        forced.as_object_mut().unwrap().remove("tool_choice"),
        Some(json!({"type":"function","name":"lookup"}))
    );
    assert_eq!(
        streamed.as_object_mut().unwrap().remove("stream"),
        Some(json!(true))
    );
    assert_eq!(sent, forced);
    assert_eq!(sent, streamed);
    assert_eq!(sent["store"], false);
    assert_eq!(
        sent["tools"],
        json!([{"type":"function","name":"lookup","description":"Read","parameters":{"type":"object"},"strict":false}])
    );
    assert_eq!(
        sent["input"],
        json!([
            {"role":"user","content":"inspect"}, reasoning,
            {"role":"assistant","phase":"commentary","content":marked("checking")},
            {"role":"assistant","phase":"final_answer","content":marked("done")},
            call("a"),call("b"),call("c"),
            {"type":"function_call_output","call_id":"a","output":""},
            {"type":"function_call_output","call_id":"b","output":[
                {"type":"input_text","text":"photo"},
                {"type":"input_image","image_url":format!("data:image/png;base64,{PNG}"),"detail":"high"}
            ]},
            {"type":"function_call_output","call_id":"c","output":marked("plain")},
            {"role":"user","content":"wake"}
        ])
    );
}

// S104: only items actually sent can separate text from a host boundary.
fn at_boundary(mut message: Message) -> Message {
    message.provider_content.push(cache_breakpoint_before());
    message
}

#[tokio::test]
async fn omitted_replies_leave_system_and_user_boundary_requests_identical() {
    let server = responses(json!([]));
    let agent = direct(&server, &format!("openai/{ASTRA}"));
    let empty = send(&*agent, &[user_message("task")]).await;
    assert_eq!(empty.role, Role::Assistant);
    assert!(empty.content.is_empty() && empty.tool_calls.is_empty());

    // Editing away decoded text leaves private replay metadata behind.
    let original = responses(json!([
        {"type":"reasoning","id":"rs","encrypted_content":"opaque","summary":[]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}
    ]));
    let source = direct(&original, &format!("openai/{ASTRA}"));
    let mut edited = send(&*source, &[user_message("task")]).await;
    assert_eq!(edited.content, "answer");
    edited.content.clear();
    assert!(!edited.provider_content.is_empty());

    for omitted in [vec![], vec![empty.clone()], vec![empty; 3], vec![edited]] {
        let mut history = vec![Message {
            role: Role::System,
            ..user_message("policy")
        }];
        for text in ["task", "wake"] {
            history.extend_from_slice(&omitted);
            history.push(at_boundary(user_message(text)));
        }
        history.push(Message::request_hint("current"));
        let mut budget = fresh_budget();
        let reply = agent
            .chat(&history, &[lookup()], &mut budget)
            .await
            .unwrap();
        assert_eq!(reply.token_usage.total(), 17);
        assert_eq!(budget.used_tokens, 0);
    }

    let [baseline, one, several, erased] = [1, 2, 3, 4].map(|index| body(&server, index));
    assert_eq!(
        baseline["input"],
        json!([
            {"role":"system","content":marked("policy")},
            {"role":"user","content":marked("task")},
            {"role":"user","content":"wake"},
            {"role":"system","content":"current"}
        ])
    );
    assert_eq!(one, baseline);
    assert_eq!(several, baseline);
    assert_eq!(erased, baseline);
}

#[tokio::test]
async fn omitted_reply_boundaries_apply_once_and_stop_at_encoded_items() {
    let server = responses(json!([call("a")]));
    let agent = direct(&server, &format!("openai/{ASTRA}"));
    let assistant = |text: &str| Message {
        role: Role::Assistant,
        ..user_message(text)
    };
    let first = [
        at_boundary(assistant("")),
        at_boundary(user_message("first")),
    ];
    let invocation = send(&*agent, &first).await;
    assert_eq!(
        body(&server, 0)["input"],
        json!([{"role":"user","content":"first"}])
    );

    // Even an omitted assistant ends the window for pairing a tool result.
    let late = [
        user_message("inspect"),
        invocation.clone(),
        assistant(""),
        result("a", "late"),
        at_boundary(user_message("wake")),
    ];
    send(&*agent, &late).await;
    assert_eq!(
        body(&server, 1)["input"],
        json!([
            {"role":"user","content":"inspect"},
            call("a"),
            {"role":"user","content":"wake"}
        ])
    );

    let history = [
        user_message("before empty"),
        user_message(""),
        assistant(""),
        at_boundary(user_message("inspect")),
        invocation,
        at_boundary(result("a", "record")),
        assistant(""),
        at_boundary(user_message("question")),
        assistant("answer"),
        assistant(""),
        at_boundary(user_message("twice")),
        at_boundary(assistant("")),
        at_boundary(user_message("once")),
        assistant(""),
        at_boundary(assistant("")),
        Message::request_hint("current"),
    ];
    send(&*agent, &history).await;
    assert_eq!(
        body(&server, 2)["input"],
        json!([
            {"role":"user","content":"before empty"},
            {"role":"user","content":""},
            {"role":"user","content":"inspect"},
            call("a"),
            {"type":"function_call_output","call_id":"a","output":marked("record")},
            {"role":"user","content":"question"},
            {"role":"assistant","content":marked("answer")},
            {"role":"user","content":marked("twice")},
            {"role":"user","content":marked("once")},
            {"role":"system","content":"current"}
        ])
    );
}

#[tokio::test]
async fn omitted_replies_respect_the_model_gate_and_legacy_marker_origin() {
    let server = responses(json!([]));
    for (index, (model, block, expected)) in [
        (
            "gpt-6.3-astra-preview",
            Some(cache_breakpoint_before()),
            json!("stable"),
        ),
        (ASTRA, None, json!("stable")),
        (ASTRA, Some(marker("gemini")), json!("stable")),
        (ASTRA, Some(marker("anthropic")), marked("stable")),
    ]
    .into_iter()
    .enumerate()
    {
        let agent = direct(&server, &format!("openai/{model}"));
        let mut wake = user_message("wake");
        wake.provider_content.extend(block);
        let empty = Message {
            role: Role::Assistant,
            ..user_message("")
        };
        send(&*agent, &[user_message("stable"), empty, wake]).await;
        let sent = body(&server, index);
        assert_eq!(sent["model"], model);
        assert_eq!(
            sent["input"],
            json!([
                {"role":"user","content":expected},
                {"role":"user","content":"wake"}
            ])
        );
    }
}
