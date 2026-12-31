use super::*;
use serde_json::{Value, json};
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use simulacra_runtime::{ChildFsEnvironment, ChildProviderFactory};
use simulacra_types::{
    ProviderContentBlock, ProviderProfile, ProviderStreamSink, StreamingProvider, ToolOutput,
};

const ROUTES: [(&str, &str, &str, u64, Option<u64>); 3] = [
    (
        "workspace",
        "claude-sonnet-5",
        "openai_gateway",
        1024,
        Some(32),
    ),
    ("direct", "claude-sonnet-5", "openai", 1024, Some(800)),
    // With the 4,800-token default, 5,000 fits the image but not the full text.
    ("alternate", "another-model", "anthropic", 5000, None),
];

mod context_limits {
    include!("s080/context_limits.rs");
}

type ReplyFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
>;

struct ProfiledScript {
    profile: Option<ProviderProfile>,
    script: ChildEnvScriptedProvider,
    cancel_during_call: Option<CancellationToken>,
}

impl ProfiledScript {
    fn new(
        profile: Option<ProviderProfile>,
        responses: Vec<ProviderResponse>,
        seen: ChildEnvRequests,
    ) -> Self {
        Self {
            profile,
            script: ChildEnvScriptedProvider {
                responses: Mutex::new(responses),
                seen,
                tools: ChildEnvTools::default(),
            },
            cancel_during_call: None,
        }
    }
}

impl Provider for ProfiledScript {
    fn profile(&self) -> Option<ProviderProfile> {
        self.profile
    }

    fn chat<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
    ) -> ReplyFuture<'a> {
        self.script.chat(messages, tools, budget)
    }

    fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
        self.cancel_during_call
            .as_ref()
            .map(|_| self as &dyn StreamingProvider)
    }
}

impl StreamingProvider for ProfiledScript {
    fn chat_stream<'a>(
        &'a self,
        messages: &'a [Message],
        _: &'a [ToolDefinition],
        _: &'a mut ResourceBudget,
        _: &'a dyn ProviderStreamSink,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            self.script.seen.lock().unwrap().push(messages.to_vec());
            self.cancel_during_call.as_ref().unwrap().signal();
            std::future::pending().await
        })
    }
}

#[derive(Default)]
struct AfterContexts(Mutex<Vec<Value>>);

impl HookModule for AfterContexts {
    fn name(&self) -> &str {
        "s080-after-contexts"
    }

    fn invoke(&self, phase: Phase, _: Operation, context: &str) -> Result<Verdict, HookError> {
        if phase == Phase::After {
            let value = serde_json::from_str(context).unwrap();
            self.0.lock().unwrap().push(value);
        }
        Ok(Verdict::continue_unchanged())
    }
}

impl AfterContexts {
    fn pipeline(self: &Arc<Self>) -> Arc<HookPipeline> {
        let mut pipeline = HookPipeline::new();
        pipeline.add(Operation::Llm, self.clone());
        Arc::new(pipeline)
    }
}

fn configured_factory(providers: Option<ChildProviderFactory>) -> AgentTaskFactory {
    let mut config = child_cell_identity_config();
    let template = config.child_placements["workspace"].clone();
    let mut capability = child_cell_identity_capability();
    capability.spawn_placements.clear();
    for (placement, model, ..) in ROUTES {
        let mut child = template.clone();
        child.model = Some(model.into());
        config.child_placements.insert(placement.into(), child);
        capability.spawn_placements.push(placement.into());
    }
    capability
        .paths_read
        .push(PathPattern("/private.txt".into()));
    AgentTaskFactory {
        config,
        provider_kind: ProviderKind::Configured,
        vfs: child_env_vfs_with_marker("factory image"),
        journal: Arc::new(InMemoryJournalStorage::new()),
        activity_sink: Arc::new(NoopActivitySink),
        parent_capability: capability,
        allowed_mcp_servers: None,
        supervisor_sender: None,
        pipeline: None,
        script_executor: None,
        child_cell_configurator: None,
        child_tool_registrar: None,
        child_environment_provider: None,
        child_provider_factory: providers,
        acp_child_runtime: None,
    }
}

#[tokio::test]
async fn configured_native_siblings_keep_their_own_profiles_and_image_costs() {
    let requests: [ChildEnvRequests; ROUTES.len()] = Default::default();
    let sibling_requests = requests.clone();
    let mut factory = configured_factory(Some(Arc::new(move |spawn, kind, model| {
        assert_eq!(*kind, ProviderKind::Configured);
        let index = ROUTES
            .iter()
            .position(|route| route.0 == spawn.placement)
            .unwrap();
        let (_, expected_model, provider_name, limit, image_tokens) = ROUTES[index];
        assert_eq!(model, expected_model);
        let mut responses = child_env_read_marker(0);
        responses[1].message.tool_calls.push(ToolCallMessage {
            id: "denied-read".into(),
            name: "file_read".into(),
            arguments: json!({"path": "/private.txt"}),
        });
        Ok(Box::new(ProfiledScript::new(
            Some(ProviderProfile {
                provider_name,
                context_token_limit: Some(limit),
                image_tokens,
                max_output_tokens: None,
            }),
            responses,
            sibling_requests[index].clone(),
        )))
    })));
    let after = Arc::new(AfterContexts::default());
    factory.pipeline = Some(after.pipeline());
    let all_started = Arc::new(tokio::sync::Barrier::new(ROUTES.len()));
    factory.child_environment_provider = Some(Arc::new(move |spawn| {
        let gate = all_started.clone();
        let vfs = child_env_vfs_with_marker(&spawn.task);
        vfs.write("/private.txt", b"parent-only-data").unwrap();
        Box::pin(async move {
            gate.wait().await;
            Ok(ChildFsEnvironment {
                proc_files: Default::default(),
                vfs,
                skills: None,
                file_presenter: Some(ChildEnvPresenter::answering(ToolOutput {
                    provider_content: vec![ProviderContentBlock {
                        provider: "anthropic".into(),
                        value: json!({"type":"image","source":{
                            "type":"base64","media_type":"image/png","data":"AA=="
                        }}),
                    }],
                    ..ToolOutput::success(" pixel".repeat(512))
                })),
            })
        })
    }));

    let parent = AgentId("s080-parent".into());
    let capability = factory.parent_capability.clone();
    let journal = factory.journal.clone();
    let mut supervisor = AgentSupervisor::with_task_factory(
        capability.clone(),
        child_budget_with_cost(18_000, 16, Decimal::ZERO, 3),
        Arc::new(factory),
    );
    supervisor.set_journal_storage(journal);
    supervisor.set_root_agent_id(parent.clone());
    for (placement, ..) in ROUTES {
        let budget = child_budget_with_cost(6000, 4, Decimal::ZERO, 1);
        let mut spawn = spawn_config_with_placement(placement, &parent.0, placement, budget);
        spawn.instructions = Some("Keep the image evidence.".into());
        spawn.task = format!("task for {placement}");
        supervisor.spawn_agent(spawn).unwrap();
    }
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    let actor = tokio::spawn(async move { supervisor.run_actor_loop(receiver).await });
    let join = JoinChildAgentTool {
        sender,
        caller_id: parent,
    };
    for (placement, ..) in ROUTES {
        let joined = join.call(json!({"child_id": placement}), &capability);
        let result = tokio::time::timeout(Duration::from_secs(5), joined)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result["status"], "completed", "{result}");
    }
    drop(join);
    actor.await.unwrap();

    let hooks = after.0.lock().unwrap();
    for ((placement, model, provider_name, ..), requests) in ROUTES.into_iter().zip(requests) {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "{placement}");
        let sent = &requests[1];
        assert_eq!(sent[1].content, format!("task for {placement}"));
        let reply = |id| {
            sent.iter()
                .find(|m| m.tool_call_id.as_deref() == Some(id))
                .unwrap()
        };
        let denied = &reply("denied-read").content;
        assert!(denied.contains("read access denied"), "{denied}");
        let image = reply("call-file_read");
        assert_eq!(image.provider_content[0].value["type"], "image");
        let full_result = image.content == " pixel".repeat(512);
        assert_eq!(full_result, placement == "workspace", "{placement}");

        let child_hooks: Vec<_> = hooks
            .iter()
            .filter(|ctx| ctx["agent_id"] == placement)
            .collect();
        assert_eq!(child_hooks.len(), 2, "{placement}");
        for (ctx, complete) in child_hooks.into_iter().zip([true, full_result]) {
            assert_eq!(ctx["request_provider"], provider_name);
            assert_eq!(ctx["request_model"], model);
            assert_eq!(ctx["model"], "child-model");
            assert_eq!(ctx["request_complete"], complete);
        }
    }
}

#[tokio::test]
async fn configured_children_stop_on_token_exhaustion_and_in_flight_cancellation() {
    let seen = ChildEnvRequests::default();
    let timeout = Duration::from_secs(5);
    let token = CancellationToken::new(timeout);
    let factory = configured_factory(Some(Arc::new({
        let (seen, token) = (seen.clone(), token.clone());
        move |spawn, _, _| {
            let mut responses = child_env_read_marker(0);
            responses[1].token_usage.input_tokens = 10;
            let profile = ProviderProfile {
                provider_name: "openai_gateway",
                context_token_limit: None,
                image_tokens: None,
                max_output_tokens: None,
            };
            let mut provider = ProfiledScript::new(Some(profile), responses, seen.clone());
            if spawn.agent_id.0 == "cancelled" {
                provider.cancel_during_call = Some(token.clone());
            }
            Ok(Box::new(provider))
        }
    })));
    let run = |id, tokens, cancellation| {
        let spawn =
            spawn_config_with_placement(id, "parent", "workspace", child_budget(tokens, 4, 0));
        tokio::time::timeout(timeout, factory.create_task(spawn, cancellation))
    };

    let stopped = run("exhausted", 10, CancellationToken::new(timeout))
        .await
        .unwrap();
    assert!(matches!(stopped, Err(RuntimeError::BudgetExhausted(e)) if e.resource == "tokens"));
    assert_eq!(seen.lock().unwrap().len(), 1);

    let cancelled = run("cancelled", 4096, token).await.unwrap().unwrap();
    assert_eq!(cancelled.exit_reason, ExitReason::Cancelled);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn configured_native_child_without_factory_never_starts_its_environment() {
    let mut factory = configured_factory(None);
    factory.child_environment_provider = Some(Arc::new(|_| {
        panic!("a missing configured provider factory must fail before environment setup")
    }));
    let spawn =
        spawn_config_with_placement("child", "parent", "workspace", child_budget(4096, 4, 1));
    let result = factory
        .create_task(spawn, CancellationToken::new(Duration::from_secs(5)))
        .await;
    let error = result.expect_err("native child without a provider factory started");
    assert!(error.to_string().contains("factory"), "{error}");
    let entries = factory.journal.read_all(&AgentId("child".into())).unwrap();
    assert!(entries.is_empty());
}
