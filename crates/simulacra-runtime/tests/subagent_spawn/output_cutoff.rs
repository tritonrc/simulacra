use super::*;
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};

const S085_AGENT_ID: &str = "s085-cutoff";
const S085_PARTIAL_TEXT: &str = "private draft prefix";
const S085_TOOL_ARGUMENT: &str = "private unfinished argument";

fn s085_response(content: &str, finish_reason: FinishReason) -> ProviderResponse {
    ProviderResponse {
        message: Message {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_content: vec![],
        },
        token_usage: TokenUsage {
            input_tokens: 19,
            output_tokens: 7,
            cache_read_input_tokens: 11,
            cache_write_input_tokens: 3,
        },
        finish_reason,
        provider_response_id: None,
        model: "test-model".into(),
    }
}

fn s085_opted_in_loop(
    responses: Vec<ProviderResponse>,
    tools: ToolRegistry,
    journal: Arc<InMemoryJournalStorage>,
    pipeline: Option<Arc<HookPipeline>>,
) -> AgentLoop {
    let mut agent = AgentLoop::new(
        AgentLoopConfig {
            agent_id: AgentId(S085_AGENT_ID.into()),
            system_prompt: "You are a parent.".into(),
            model: "test-model".into(),
            max_turns: 10,
            capability: default_capability(),
            context_token_limit: None,
        },
        Box::new(FakeProvider::new(responses)),
        tools,
        Box::new(PassthroughContext),
        journal,
        ResourceBudget::new(1_000_000, 10, Decimal::ZERO, 0),
        None,
        pipeline,
    );
    agent.set_fail_on_output_cutoff(true);
    agent
}

#[test]
fn s085_opt_in_output_cutoff_is_an_incomplete_run_live_and_on_replay() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let task = "Delegate the work";
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let make_loop = |responses, journal: Arc<InMemoryJournalStorage>| {
        let mut tools = ToolRegistry::new();
        tools
            .register(Box::new(SummarySpawnTool {
                live_calls: Arc::clone(&tool_calls),
            }))
            .unwrap();
        s085_opted_in_loop(responses, tools, journal, None)
    };
    let mut response = s085_response(S085_PARTIAL_TEXT, FinishReason::MaxTokens);
    let expected_usage = serde_json::to_value(&response.token_usage).unwrap();
    let expected_message = response.message.clone();
    response.message.tool_calls.push(ToolCallMessage {
        id: "unfinished".into(),
        name: "spawn_agent".into(),
        arguments: serde_json::json!({ "task": S085_TOOL_ARGUMENT }),
    });
    let journal = Arc::new(InMemoryJournalStorage::new());
    // The fake has exactly one reply, so a retry would fail the fixture.
    let mut live = make_loop(vec![response], Arc::clone(&journal));
    let (output, spans, events) = capture_trace(|| runtime.block_on(live.run(task)).unwrap());

    let entries = journal.read_all(&AgentId(S085_AGENT_ID.into())).unwrap();
    let kinds: Vec<_> = entries.iter().map(|entry| &entry.entry).collect();
    let [
        JournalEntryKind::TurnStart,
        JournalEntryKind::LlmRequest { .. },
        JournalEntryKind::LlmResponse {
            finish_reason,
            token_usage,
            assistant_message,
            ..
        },
    ] = kinds.as_slice()
    else {
        panic!("expected one journaled request and response without tool work");
    };
    assert_eq!(finish_reason, "MaxTokens");
    assert_eq!(assistant_message.as_ref(), Some(&expected_message));
    assert_eq!(serde_json::to_value(token_usage).unwrap(), expected_usage);

    // Any model call on replay would fail the empty fake.
    let mut replay = make_loop(vec![], Arc::new(InMemoryJournalStorage::new()));
    replay.set_replay_journal(entries);
    let replayed = runtime.block_on(replay.run(task)).unwrap();
    for (result, budget) in [(&output, live.budget()), (&replayed, replay.budget())] {
        assert_eq!(result.messages.last(), Some(&expected_message));
        assert_eq!(
            serde_json::to_value(&result.token_usage).unwrap(),
            expected_usage
        );
        assert_eq!(result.used_turns, 1);
        assert_eq!(budget.used_tokens, 26);
    }
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(replayed.messages, output.messages);
    assert_eq!(replayed.exit_reason, output.exit_reason);
    let ExitReason::Error(diagnostic) = &output.exit_reason else {
        panic!(
            "output cutoff must be an error, got {:?}",
            output.exit_reason
        );
    };
    assert!(diagnostic.to_lowercase().contains("output limit"));
    for private in [S085_PARTIAL_TEXT, S085_TOOL_ARGUMENT] {
        assert!(!diagnostic.contains(private));
    }

    // Some providers drop the unfinished call before the runtime sees it.
    let mut text_only = make_loop(
        vec![s085_response(
            "different draft prefix",
            FinishReason::MaxTokens,
        )],
        Arc::new(InMemoryJournalStorage::new()),
    );
    let text_only = runtime.block_on(text_only.run(task)).unwrap();
    assert_eq!(text_only.exit_reason, output.exit_reason);

    assert!(spans.iter().any(|span| span.name == "invoke_agent"));
    let completion = events
        .iter()
        .find(|event| event.fields.contains_key("simulacra.agent.exit_reason"))
        .expect("S009 completion log");
    assert_eq!(completion.level, "INFO");
    assert_eq!(completion._current_span.as_deref(), Some("invoke_agent"));
    assert_eq!(completion.fields["gen_ai.agent.name"], S085_AGENT_ID);
    assert_eq!(completion.fields["simulacra.agent.token_total"], "26");
    assert!(
        completion.fields["simulacra.agent.exit_reason"]
            .to_lowercase()
            .contains("error")
    );
    for value in completion.fields.values() {
        assert!(!value.contains(S085_PARTIAL_TEXT));
        assert!(!value.contains(S085_TOOL_ARGUMENT));
    }
}

#[tokio::test]
async fn s085_preserves_default_cutoff_completion_and_other_finish_reasons() {
    for (finish_reason, opt_in, expected_exit) in [
        (FinishReason::MaxTokens, false, ExitReason::Complete),
        (FinishReason::EndTurn, true, ExitReason::Complete),
        (FinishReason::Refusal, true, ExitReason::Refusal),
    ] {
        let response = s085_response("Provider reply", finish_reason.clone());
        let expected_message = response.message.clone();
        let mut agent = build_loop(FakeProvider::new(vec![response]), ToolRegistry::new(), None);
        if opt_in {
            agent.set_fail_on_output_cutoff(true);
        }

        let output = agent.run("Answer the question").await.unwrap();
        assert_eq!(output.exit_reason, expected_exit, "{finish_reason:?}");
        assert_eq!(output.messages.last(), Some(&expected_message));
    }
}

struct CutoffStopHook(Verdict);

impl HookModule for CutoffStopHook {
    fn name(&self) -> &str {
        "review-cutoff"
    }

    fn invoke(
        &self,
        phase: Phase,
        operation: Operation,
        context: &str,
    ) -> Result<Verdict, HookError> {
        assert_eq!(phase, Phase::Before);
        assert_eq!(operation, Operation::Stop);
        let context: serde_json::Value = serde_json::from_str(context).unwrap();
        if context["finish_reason"] == "max_tokens" {
            Ok(self.0.clone())
        } else {
            Ok(Verdict::continue_unchanged())
        }
    }
}

#[tokio::test]
async fn s085_stop_denial_and_policy_kill_take_precedence_over_output_cutoff() {
    let reason = "The draft needs review";
    let final_reply = "Finished answer";
    for (verdict, expected_exit, expected_reply) in [
        (
            Verdict::Deny(reason.into()),
            ExitReason::Complete,
            final_reply,
        ),
        (
            Verdict::Kill(reason.into()),
            ExitReason::PolicyKill {
                hook: "review-cutoff".into(),
                reason: reason.into(),
            },
            S085_PARTIAL_TEXT,
        ),
    ] {
        let mut pipeline = HookPipeline::new();
        pipeline.add(Operation::Stop, Arc::new(CutoffStopHook(verdict)));
        let mut agent = s085_opted_in_loop(
            // The fake pops replies from the end.
            vec![
                s085_response(final_reply, FinishReason::EndTurn),
                s085_response(S085_PARTIAL_TEXT, FinishReason::MaxTokens),
            ],
            ToolRegistry::new(),
            Arc::new(InMemoryJournalStorage::new()),
            Some(Arc::new(pipeline)),
        );

        let output = agent.run("Answer the question").await.unwrap();
        assert_eq!(output.exit_reason, expected_exit);
        assert_eq!(output.messages.last().unwrap().content, expected_reply);
        if expected_exit == ExitReason::Complete {
            assert!(
                output
                    .messages
                    .iter()
                    .any(|message| { message.role == Role::User && message.content == reason })
            );
        }
    }
}

#[tokio::test]
async fn s085_single_step_preserves_the_provider_finish_reason() {
    let response = s085_response(S085_PARTIAL_TEXT, FinishReason::MaxTokens);
    let expected_message = response.message.clone();
    let mut agent = build_loop(FakeProvider::new(vec![response]), ToolRegistry::new(), None);
    agent.set_fail_on_output_cutoff(true);
    let mut messages = vec![];

    let result = agent.run_single_turn(&mut messages).await.unwrap();
    assert!(matches!(
        result,
        TurnResult::Complete { finish_reason: FinishReason::MaxTokens, message }
            if message == expected_message
    ));
    assert_eq!(messages.last(), Some(&expected_message));
}

#[tokio::test(flavor = "current_thread")]
async fn s085_supervisor_reports_cutoff_as_failed_only_for_configured_native_children() {
    let placement = "workspace";
    for (provider_kind, status, exit_reason, success) in [
        (ProviderKind::Configured, "failed", "error", false),
        (ProviderKind::Anthropic, "completed", "completed", true),
        (ProviderKind::OpenAI, "completed", "completed", true),
    ] {
        let capability = s060_capability(&[placement]);
        let journal = Arc::new(InMemoryJournalStorage::new());
        let mut factory = s060_real_task_factory(s060_a30_config());
        factory.provider_kind = provider_kind.clone();
        factory.journal = journal.clone();
        factory.parent_capability = capability.clone();
        factory.child_provider_factory = Some(Arc::new(|_, _, _| {
            Ok(Box::new(FakeProvider::new(vec![s085_response(
                S085_PARTIAL_TEXT,
                FinishReason::MaxTokens,
            )])))
        }));

        let (spawn, receiver, budget) = s060_spawn_tool_with_budget_handle(
            &[placement],
            ResourceBudget::new(1_024, 16, Decimal::new(10, 0), 1),
            None,
        );
        let mut supervisor = AgentSupervisor::with_task_factory_and_shared_budget(
            capability.clone(),
            Arc::clone(&budget),
            Arc::new(factory),
        );
        let parent_id = spawn.parent_id.clone();
        supervisor.set_root_agent_id(parent_id.clone());
        supervisor.set_journal_storage(journal.clone());
        let actor = tokio::spawn(async move { supervisor.run_actor_loop(receiver).await });
        let join = JoinChildAgentTool {
            sender: spawn.sender.clone(),
            caller_id: spawn.parent_id.clone(),
        };
        let (child_id, terminal) = tokio::time::timeout(Duration::from_secs(10), async {
            let ack = spawn
                .call(s060_slice2_spawn_arguments(placement), &capability)
                .await
                .expect("native child should be accepted");
            let child_id = ack["child_id"].as_str().expect("accepted child ID");
            let terminal = join
                .call(serde_json::json!({ "child_id": child_id }), &capability)
                .await
                .expect("join should return the terminal child summary");
            (child_id.to_owned(), terminal)
        })
        .await
        .expect("supervisor should settle the native child");
        drop(join);
        drop(spawn);
        actor.await.expect("supervisor actor should stop");

        assert_eq!(terminal["status"], status);
        assert_eq!(terminal["exit_reason"], exit_reason);
        assert_eq!(terminal["message"], S085_PARTIAL_TEXT);
        assert_eq!(terminal["token_usage"]["output_tokens"], 7);

        let budget = budget.lock().unwrap();
        assert_eq!(budget.used_tokens, 26, "{provider_kind:?}");
        assert_eq!(budget.used_turns, 1, "{provider_kind:?}");

        let entries = journal.read_all(&parent_id).unwrap();
        let completions: Vec<_> = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                JournalEntryKind::SubAgentCompleted { child_id, success } => {
                    Some((child_id.0.as_str(), *success))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            completions,
            [(child_id.as_str(), success)],
            "{provider_kind:?}"
        );
    }
}

struct RejectedReplyProvider(Arc<AtomicUsize>);

impl Provider for RejectedReplyProvider {
    fn chat<'a>(
        &'a self,
        _messages: &'a [Message],
        _tools: &'a [ToolDefinition],
        _budget: &'a mut ResourceBudget,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Err(ProviderError::UnofferedTool {
                usage: TokenUsage {
                    input_tokens: 19,
                    output_tokens: 7,
                    cache_read_input_tokens: 11,
                    cache_write_input_tokens: 3,
                },
            })
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn s095_configured_native_child_settles_rejected_reply_usage_before_join() {
    let placement = "workspace";
    let capability = s060_capability(&[placement]);
    let mut factory = s060_real_task_factory(s060_a30_config());
    factory.provider_kind = ProviderKind::Configured;
    factory.parent_capability = capability.clone();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let child_provider_calls = Arc::clone(&provider_calls);
    factory.child_provider_factory = Some(Arc::new(move |_, _, _| {
        Ok(Box::new(RejectedReplyProvider(Arc::clone(
            &child_provider_calls,
        ))))
    }));

    let mut parent_budget = ResourceBudget::new(1_024, 16, Decimal::new(10, 0), 1);
    parent_budget.used_tokens = 4;
    let (spawn, receiver, budget) =
        s060_spawn_tool_with_budget_handle(&[placement], parent_budget, None);
    let journal = Arc::clone(&factory.journal);
    let mut supervisor = AgentSupervisor::with_task_factory_and_shared_budget(
        capability.clone(),
        Arc::clone(&budget),
        Arc::new(factory),
    );
    supervisor.set_root_agent_id(spawn.parent_id.clone());
    supervisor.set_journal_storage(journal);
    let actor = tokio::spawn(async move { supervisor.run_actor_loop(receiver).await });
    let wait = WaitChildAgentTool {
        sender: spawn.sender.clone(),
        caller_id: spawn.parent_id.clone(),
    };
    let join = JoinChildAgentTool {
        sender: spawn.sender.clone(),
        caller_id: spawn.parent_id.clone(),
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let ack = spawn
            .call(s060_slice2_spawn_arguments(placement), &capability)
            .await
            .expect("native child should be accepted");
        let child_id = ack["child_id"].as_str().expect("accepted child ID");
        let terminal = wait
            .call(
                serde_json::json!({ "child_id": child_id, "timeout_ms": 5_000 }),
                &capability,
            )
            .await
            .expect("wait should return the terminal child summary");
        assert_eq!(terminal["status"], "failed");
        assert_eq!(terminal["tool_uses"], 0);
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        // Four existing tokens plus 19 input and 7 output. Cache counts are subsets.
        assert_eq!(budget.lock().unwrap().used_tokens, 30);

        let joined = join
            .call(serde_json::json!({ "child_id": child_id }), &capability)
            .await
            .expect("join should return the same terminal child summary");
        assert_eq!(joined, terminal);
        let budget = budget.lock().unwrap();
        assert_eq!(budget.used_tokens, 30);
        assert_eq!(budget.used_turns, 0);
    })
    .await
    .expect("supervisor should settle the native child");
    drop((join, wait, spawn));
    actor.await.expect("supervisor actor should stop");
}
