use super::*;

pub(super) struct Edit(pub usize, pub fn(&mut Vec<Message>));

impl ContextStrategy for Edit {
    fn compact(&self, messages: &[Message], _: u64) -> Vec<Message> {
        let mut request = messages.to_vec();
        if request.len() == self.0 {
            (self.1)(&mut request);
        }
        request
    }
}

#[derive(Default)]
struct Before(Mutex<Vec<Value>>);

impl HookModule for Before {
    fn name(&self) -> &str {
        "record-llm-before"
    }

    fn invoke(
        &self,
        phase: simulacra_hooks::Phase,
        _: Operation,
        raw: &str,
    ) -> Result<simulacra_hooks::Verdict, simulacra_hooks::HookError> {
        if phase == simulacra_hooks::Phase::Before {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::from_str(raw).unwrap());
        }
        Ok(simulacra_hooks::Verdict::continue_unchanged())
    }
}

async fn live(streaming: bool, edit: fn(&mut Vec<Message>)) -> Run {
    let before = Arc::new(Before::default());
    let run = Scenario {
        policy: Some(before.clone()),
        streaming,
        strategy: Box::new(Edit(4, edit)),
        ..Scenario::default()
    }
    .run()
    .await;
    assert_eq!(run.output.exit_reason, ExitReason::Complete);
    assert_eq!(run.requests.len(), 2);
    assert_eq!(run.after.len(), 2);
    let history = &run.output.messages[..4];
    assert_eq!(json!(run.requests[0]), json!(history[..2]));
    assert_eq!(history[1].content, TASK);
    assert_eq!(
        history[2].provider_content,
        lookup().message.provider_content
    );
    assert_eq!(history[3].content, r#"{"query":"alpha"}"#);
    let mut expected = history.to_vec();
    edit(&mut expected);
    assert_eq!(json!(run.requests[1]), json!(expected));
    assert_eq!(
        *before.0.lock().unwrap(),
        [
            json!({"model":"test-model","message_count":2}),
            json!({"model":"test-model","message_count":expected.len()}),
        ]
    );
    // Check the existing payload separately so both steps run before checking flags.
    for (mut payload, reply) in run
        .after
        .clone()
        .into_iter()
        .zip([lookup(), text_response("done")])
    {
        payload.as_object_mut().unwrap().remove("request_complete");
        assert_eq!(
            payload,
            json!({
                "agent_id":"test-agent", "request_model":"test-model", "model":"test-model",
                "content":reply.message.content, "tool_calls":reply.message.tool_calls,
                "finish_reason":reply.finish_reason, "usage":reply.token_usage
            })
        );
    }
    run
}

#[tokio::test]
async fn unchanged_requests_report_true_without_exposing_history() {
    let mut flags = Vec::new();
    for streaming in [false, true] {
        let run = live(streaming, |_| {}).await;
        flags.push(run.flags());
    }
    assert_eq!(flags, vec![vec![json!(true), json!(true)]; 2]);
}

async fn changed(edit: fn(&mut Vec<Message>), removal: bool) {
    let mut flags = Vec::new();
    for streaming in [false, true] {
        let run = live(streaming, edit).await;
        let original = json!(run.output.messages[..4]);
        let sent = json!(run.requests[1]);
        assert_ne!(sent, original);
        if removal {
            assert_eq!(run.requests[1].len(), 3);
        } else {
            assert_eq!(run.requests[1].len(), 4);
            assert_eq!(sent.to_string().len(), original.to_string().len());
        }
        flags.push(run.flags());
    }
    assert_eq!(flags, vec![vec![json!(true), json!(false)]; 2]);
}

macro_rules! replacement {
    ($name:ident, $edit:expr) => {
        #[tokio::test]
        async fn $name() {
            changed($edit, false).await;
        }
    };
}

replacement!(role, |m| m[1].role = Role::Tool);
replacement!(user_text, |m| m[1].content = "inspect renamed.txt".into());
replacement!(call_id, |m| m[2].tool_calls[0].id = "tc-2".into());
replacement!(call_name, |m| m[2].tool_calls[0].name = "read".into());
replacement!(call_arguments, |m| m[2].tool_calls[0].arguments["query"] =
    json!("bravo"));
replacement!(reply_id, |m| m[3].tool_call_id = Some("tc-2".into()));
replacement!(observation, |m| m[3].content =
    r#"{"query":"bravo"}"#.into());
replacement!(block_provider, |m| m[2].provider_content[0].provider =
    "alternate".into());
replacement!(block_value, |m| m[2].provider_content[0].value["data"] =
    json!("opaque-B"));
replacement!(reordered, |m| m.swap(0, 1));

#[tokio::test]
async fn removed() {
    changed(
        |m| {
            m.remove(1);
        },
        true,
    )
    .await;
}

#[tokio::test]
async fn unchanged_live_step_recovers_after_a_changed_request() {
    let mut flags = Vec::new();
    for streaming in [false, true] {
        let run = Scenario {
            streaming,
            responses: vec![
                lookup(),
                hitl_response("tc-2", "echo", json!({"query": "next"})),
                text_response("done"),
            ],
            strategy: Box::new(Edit(4, |m| m[3].content = r#"{"query":"bravo"}"#.into())),
            ..Scenario::default()
        }
        .run()
        .await;
        assert_eq!(run.output.exit_reason, ExitReason::Complete);
        assert_eq!(run.requests[1][3].content, r#"{"query":"bravo"}"#);
        assert_eq!(run.requests[2][3].content, r#"{"query":"alpha"}"#);
        assert_eq!(json!(run.requests[2]), json!(run.output.messages[..6]));
        flags.push(run.flags());
    }
    assert_eq!(
        json!(flags),
        json!([[true, false, true], [true, false, true]])
    );
}
