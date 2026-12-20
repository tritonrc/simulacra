mod native_child_context {
    use super::*;

    const PRIVATE: &str = "/private.txt";
    const SENTINEL: &str = "parent-only-secret";

    fn contents(index: usize, large_files: usize) -> String {
        if index < large_files {
            format!("old-{index}{}", " payload".repeat(12_000))
        } else {
            format!("evidence-{index}")
        }
    }

    async fn run(
        batches: &[usize],
        large_files: usize,
        tokens: u64,
        probe_private: bool,
    ) -> (Vec<Vec<Message>>, Result<AgentLoopOutput, RuntimeError>) {
        let vfs: Arc<dyn VirtualFs> = Arc::new(MemoryFs::new());
        vfs.mkdir("/workspace").unwrap();
        let mut parent_capability = child_cell_identity_capability();
        if probe_private {
            parent_capability
                .paths_read
                .push(PathPattern(PRIVATE.into()));
            vfs.write(PRIVATE, SENTINEL.as_bytes()).unwrap();
        }
        let mut index = 0;
        let mut script = Vec::new();
        for &size in batches {
            let mut calls = Vec::new();
            for _ in 0..size {
                let path = format!("/workspace/{index}.txt");
                vfs.write(&path, contents(index, large_files).as_bytes())
                    .unwrap();
                calls.push(ToolCallMessage {
                    id: format!("read-{index}"),
                    name: "file_read".into(),
                    arguments: serde_json::json!({"path": path}),
                });
                index += 1;
            }
            if probe_private && script.is_empty() {
                calls.push(ToolCallMessage {
                    id: "private".into(),
                    name: "file_read".into(),
                    arguments: serde_json::json!({"path": PRIVATE}),
                });
            }
            let mut response = child_env_assistant("", calls, FinishReason::ToolUse);
            response.token_usage.input_tokens = 10;
            script.push(response);
        }
        script.push(child_env_assistant("done", vec![], FinishReason::EndTurn));
        script.reverse();

        let seen = ChildEnvRequests::default();
        let requests = Arc::clone(&seen);
        let factory = AgentTaskFactory {
            config: child_cell_identity_config(),
            provider_kind: ProviderKind::OpenAI,
            vfs,
            journal: Arc::new(InMemoryJournalStorage::new()),
            activity_sink: Arc::new(NoopActivitySink),
            parent_capability,
            allowed_mcp_servers: None,
            supervisor_sender: None,
            pipeline: None,
            script_executor: None,
            child_cell_configurator: None,
            child_tool_registrar: None,
            child_environment_provider: None,
            child_provider_factory: Some(Arc::new(move |_, _, _| {
                Ok(Box::new(ChildEnvScriptedProvider {
                    responses: Mutex::new(script.clone()),
                    seen: Arc::clone(&requests),
                    tools: ChildEnvTools::default(),
                }))
            })),
            acp_child_runtime: None,
        };
        let spawn = spawn_config_with_placement(
            "child",
            "parent",
            "workspace",
            child_budget(tokens, 12, 0),
        );
        let output = factory
            .create_task(spawn, CancellationToken::new(Duration::from_secs(30)))
            .await;
        let inputs = std::mem::take(&mut *seen.lock().unwrap());
        (inputs, output)
    }

    fn assert_exchanges(messages: &[Message]) {
        assert!(
            messages
                .iter()
                .any(|m| m.role == Role::User && m.content == "delegate task")
        );
        let mut pending = BTreeSet::new();
        for m in messages {
            if m.role == Role::Assistant {
                assert!(
                    pending.is_empty(),
                    "unanswered before next turn: {pending:?}"
                );
                for call in &m.tool_calls {
                    assert_eq!(call.name, "file_read");
                    if call.id == "private" {
                        assert_eq!(call.arguments["path"], PRIVATE);
                    } else {
                        let index = call.id.strip_prefix("read-").unwrap();
                        assert_eq!(call.arguments["path"], format!("/workspace/{index}.txt"));
                    }
                    assert!(pending.insert(call.id.as_str()));
                }
            }
            if m.role == Role::Tool {
                let id = m.tool_call_id.as_deref().unwrap();
                assert!(pending.remove(id), "orphan or duplicate reply {id}");
            }
        }
        assert!(pending.is_empty(), "unanswered at end: {pending:?}");
    }

    fn original(messages: &[Message], index: usize, large_files: usize) {
        let id = format!("read-{index}");
        let reply = messages
            .iter()
            .find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(&id))
            .unwrap_or_else(|| panic!("missing {id}"));
        assert!(
            reply.content == contents(index, large_files),
            "{id} changed to {:.60}",
            reply.content
        );
    }

    async fn small_reads(batches: &[usize]) {
        let (inputs, output) = run(batches, 0, 32_768, false).await;
        let output = output.unwrap();
        assert_eq!(output.exit_reason, ExitReason::Complete);
        assert_eq!(inputs.len(), batches.len() + 1);
        assert_exchanges(&output.messages);
        for i in 0..batches.iter().sum() {
            original(&output.messages, i, 0);
        }
        for (turn, input) in inputs.iter().enumerate() {
            assert_exchanges(input);
            for i in 0..batches[..turn].iter().sum() {
                original(input, i, 0);
            }
        }
    }

    #[tokio::test]
    async fn seven_reads_survive_the_next_request_and_a_later_exchange() {
        small_reads(&[7, 1]).await;
    }

    #[tokio::test]
    async fn consecutive_reads_survive_through_the_final_request() {
        small_reads(&[1; 7]).await;
    }

    #[tokio::test]
    async fn denied_read_stays_private_alongside_retained_replies() {
        let (inputs, output) = run(&[7, 1], 0, 32_768, true).await;
        let output = output.unwrap();
        assert_eq!(output.exit_reason, ExitReason::Complete);
        assert_eq!(inputs.len(), 3);
        for messages in inputs.iter().chain([&output.messages]) {
            assert!(!serde_json::to_string(messages).unwrap().contains(SENTINEL));
            assert_exchanges(messages);
        }
        for messages in inputs[1..].iter().chain([&output.messages]) {
            assert!(messages.iter().any(|m| m.role == Role::Tool
                && m.tool_call_id.as_deref() == Some("private")
                && m.content.contains("read access denied for /private.txt")));
            for i in 0..7 {
                original(messages, i, 0);
            }
        }
    }

    #[tokio::test]
    async fn pressure_compacts_large_history_and_preserves_fitting_recent_reads() {
        // The same script must stop before another request when usage exhausts the grant.
        let (limited, stopped) = run(&[3, 5], 2, 10, false).await;
        assert!(matches!(stopped, Err(RuntimeError::BudgetExhausted(e)) if e.resource == "tokens"));
        assert_eq!(limited.len(), 1);

        let (inputs, output) = run(&[3, 5], 2, 8192, false).await;
        let output = output.unwrap();
        assert_eq!(output.exit_reason, ExitReason::Complete);
        assert_eq!(inputs.len(), 3);
        assert_exchanges(&output.messages);
        for i in 0..8 {
            original(&output.messages, i, 2);
        }
        for input in &inputs {
            assert_exchanges(input);
        }
        for (turn, end) in [(1, 3), (2, 8)] {
            let input = &inputs[turn];
            // Serialized bytes conservatively bound text tokens for this ASCII fixture.
            let serialized = serde_json::to_string(input).unwrap();
            let remaining = 8192 - 10 * turn;
            assert!(
                serialized.len() <= remaining,
                "turn {turn}: {} bytes exceed {remaining}",
                serialized.len()
            );
            for i in 0..2 {
                assert!(!serialized.contains(&contents(i, 2)));
            }
            for i in 2..end {
                original(input, i, 2);
            }
        }
    }
}
