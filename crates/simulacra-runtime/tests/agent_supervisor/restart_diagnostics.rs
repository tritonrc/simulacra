use simulacra_runtime::{ChildTerminalResult, SpawnResult};
use simulacra_types::ActivityEvent;
use tokio::{sync::oneshot, time::timeout};

const PRIVATE_PROVIDER_MESSAGE: &str = "private-child-provider-message";
const PRIVATE_CREDENTIAL: &str = "private-child-credential";
const PRIVATE_TASK: &str = "private-child-task";
const PRIVATE_RUNTIME_MESSAGE: &str = "provider error: authentication error: private-child-runtime";
const DIAGNOSTICS_CHILD: &str = "diagnostics-child";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiagnosticSpawnPath {
    DirectImmediate,
    DirectAsync,
    Actor,
}

struct DiagnosticTaskFactory {
    pending: bool,
    failures: Mutex<VecDeque<RuntimeError>>,
    attempts: AtomicUsize,
    after_spawn_errors: Mutex<Vec<String>>,
}

impl TaskFactory for DiagnosticTaskFactory {
    fn validate_spawn_config(&self, config: &SpawnConfig) -> Result<(), RuntimeError> {
        NoopTaskFactory.validate_spawn_config(config)
    }

    fn create_task(&self, _: SpawnConfig, _: CancellationToken) -> BoxTaskFuture {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let failure = self.failures.lock().unwrap().pop_front();
        let pending = self.pending;
        Box::pin(async move {
            if pending {
                // Direct spawn polls once inline. Yield to reach its async retry loop.
                tokio::task::yield_now().await;
            }
            failure.map_or_else(|| Ok(completed_output()), Err)
        })
    }

    fn after_spawn(&self, _: &SpawnConfig, result: &SpawnResult) -> Result<(), RuntimeError> {
        if let Err(error) = result {
            // Capture the exact variants and payloads, including the boxed ACP source.
            self.after_spawn_errors
                .lock()
                .unwrap()
                .push(format!("{error:?}"));
        }
        Ok(())
    }
}

struct DiagnosticChildRun {
    immediate_error: Option<RuntimeError>,
    terminal: ChildTerminalResult,
    activities: Vec<ActivityEvent>,
    attempts: usize,
    after_spawn_errors: Vec<String>,
}

async fn run_diagnostic_child(
    path: DiagnosticSpawnPath,
    strategy: RestartStrategy,
    failures: impl IntoIterator<Item = RuntimeError>,
) -> DiagnosticChildRun {
    let factory = Arc::new(DiagnosticTaskFactory {
        pending: path != DiagnosticSpawnPath::DirectImmediate,
        failures: Mutex::new(failures.into_iter().collect()),
        attempts: AtomicUsize::new(0),
        after_spawn_errors: Mutex::new(Vec::new()),
    });
    let mut supervisor = AgentSupervisor::with_task_factory(
        worker_parent_capability(),
        default_budget(),
        factory.clone(),
    );
    install_test_journal(&mut supervisor);
    let activity = S060SecurityActivitySink::default();
    supervisor.set_activity_sink(Arc::new(activity.clone()));

    let parent = AgentId("parent-agent".into());
    let mut config = spawn_config(
        DIAGNOSTICS_CHILD,
        &parent.0,
        CapabilityToken::default(),
        leaf_child_budget(),
        strategy,
    );
    config.task = PRIVATE_TASK.into();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let deadline = Duration::from_secs(1);
    let (immediate_error, ack) = if path == DiagnosticSpawnPath::Actor {
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.try_send(SupervisorMessage {
            priority: MessagePriority::Command,
            agent_id: parent.clone(),
            payload: SupervisorPayload::Spawn(Box::new(config), ack_tx),
        })
        .unwrap();
        (None, Some(ack_rx))
    } else {
        (supervisor.spawn_agent(config).err(), None)
    };

    let actor = tokio::spawn(async move { supervisor.run_actor_loop(rx).await });
    if let Some(ack) = ack {
        timeout(deadline, ack).await.unwrap().unwrap().unwrap();
    }
    let (join_tx, join_rx) = oneshot::channel();
    tx.try_send(SupervisorMessage {
        priority: MessagePriority::Command,
        agent_id: parent,
        payload: SupervisorPayload::JoinChild(AgentId(DIAGNOSTICS_CHILD.into()), join_tx),
    })
    .unwrap();
    let terminal = timeout(deadline, join_rx).await.unwrap().unwrap().unwrap();
    drop(tx);
    timeout(deadline, actor).await.unwrap().unwrap();

    DiagnosticChildRun {
        immediate_error,
        terminal,
        activities: std::mem::take(&mut *activity.0.lock().unwrap()),
        attempts: factory.attempts.load(Ordering::SeqCst),
        after_spawn_errors: std::mem::take(&mut *factory.after_spawn_errors.lock().unwrap()),
    }
}

fn private_auth_error() -> ProviderError {
    ProviderError::AuthError(format!(
        "{PRIVATE_PROVIDER_MESSAGE} credential={PRIVATE_CREDENTIAL} task={PRIVATE_TASK}"
    ))
}

fn acp_diagnostic_error(source: RuntimeError) -> RuntimeError {
    RuntimeError::AcpChildRuntime {
        source: Box::new(source),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn direct_retry_once_logs_bounded_provider_diagnostics() {
    assert_automatic_retry_diagnostics(
        DiagnosticSpawnPath::DirectAsync,
        RestartStrategy::RetryOnce,
        "retry_once",
        [("provider", private_auth_error().into())],
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn actor_retries_twice_and_classifies_the_outer_error_boundary() {
    assert_automatic_retry_diagnostics(
        DiagnosticSpawnPath::Actor,
        RestartStrategy::RetryTwiceThenFail,
        "retry_twice_then_fail",
        [
            (
                "acp_runtime",
                acp_diagnostic_error(private_auth_error().into()),
            ),
            (
                "runtime",
                RuntimeError::Session(PRIVATE_RUNTIME_MESSAGE.into()),
            ),
        ],
    )
    .await;
}

async fn assert_automatic_retry_diagnostics(
    path: DiagnosticSpawnPath,
    strategy: RestartStrategy,
    strategy_name: &str,
    failures: impl IntoIterator<Item = (&'static str, RuntimeError)>,
) {
    let (categories, mut errors): (Vec<_>, Vec<_>) = failures.into_iter().unzip();
    let final_error = RuntimeError::Provider(ProviderError::BadRequest(
        "private-child-final-error".into(),
    ));
    let original = format!("{final_error:?}");
    errors.push(final_error);

    let (subscriber, spans, events) = setup_capture();
    let (_capture_guard, _default_guard) = install_capture(subscriber).await;
    let run = run_diagnostic_child(path, strategy, errors).await;
    assert_eq!(run.attempts, categories.len() + 1);
    assert_eq!(run.terminal.status, "failed");

    let (events, spans) = (events.lock().unwrap(), spans.lock().unwrap());
    assert!(spans.iter().any(|span| span.name == "create_agent"));
    assert!(
        !format!("{events:?}{spans:?}").contains("private-child-"),
        "private child diagnostics leaked into tracing: {events:?}{spans:?}"
    );
    assert!(
        !spans
            .iter()
            .any(|span| span.fields.contains_key("error_category"))
    );
    let retries: Vec<_> = events
        .iter()
        .filter(|event| {
            event.fields.get("message").map(String::as_str) == Some("agent restart triggered")
        })
        .collect();
    assert_eq!(retries.len(), categories.len());
    for (index, (event, category)) in retries.into_iter().zip(categories).enumerate() {
        let field = |name| event.fields.get(name).map(String::as_str);
        assert_eq!(event.level, "WARN");
        assert_eq!(field("gen_ai.agent.name"), Some(DIAGNOSTICS_CHILD));
        assert_eq!(field("strategy"), Some(strategy_name));
        let retry_count = (index + 1).to_string();
        assert_eq!(field("retry_count"), Some(retry_count.as_str()));
        assert_eq!(field("error_category"), Some(category));
        assert_eq!(event.fields.len(), 5, "{event:?}");
    }
    assert_eq!(run.after_spawn_errors, [original]);
}

#[tokio::test]
async fn direct_provider_failure_uses_safe_description() {
    for path in [
        DiagnosticSpawnPath::DirectImmediate,
        DiagnosticSpawnPath::DirectAsync,
    ] {
        assert_public_child_failure(
            path,
            private_auth_error().into(),
            "Authentication failed. Check the configured provider key.",
        )
        .await;
    }
}

#[tokio::test]
async fn acp_wrapped_provider_failure_uses_only_the_safe_description() {
    let quota_error = || {
        ProviderError::BadRequest(format!(
            "You have reached your specified workspace API usage limits. {PRIVATE_PROVIDER_MESSAGE}"
        ))
    };
    let expected = simulacra_provider::provider_failure(&quota_error()).to_string();
    for path in [
        DiagnosticSpawnPath::DirectImmediate,
        DiagnosticSpawnPath::Actor,
    ] {
        for error in [
            acp_diagnostic_error(quota_error().into()),
            acp_diagnostic_error(acp_diagnostic_error(quota_error().into())),
        ] {
            assert_public_child_failure(path, error, &expected).await;
        }
    }
}

async fn assert_public_child_failure(
    path: DiagnosticSpawnPath,
    error: RuntimeError,
    expected: &str,
) {
    let original = format!("{error:?}");
    let run = run_diagnostic_child(path, RestartStrategy::LetCrash, [error]).await;
    assert_eq!(run.attempts, 1);
    assert_eq!(run.after_spawn_errors, [original]);
    assert_eq!(run.terminal.status, "failed");
    if path == DiagnosticSpawnPath::DirectImmediate {
        let Some(RuntimeError::Session(message)) = run.immediate_error.as_ref() else {
            panic!(
                "expected immediate child failure, got {:?}",
                run.immediate_error
            );
        };
        assert_eq!(
            message.as_str(),
            format!("child {DIAGNOSTICS_CHILD} (placement=worker) failed immediately: {expected}")
        );
    } else {
        assert!(run.immediate_error.is_none());
    }
    assert_eq!(run.terminal.result.unwrap_err(), expected, "{path:?}");

    let finished: Vec<_> = run
        .activities
        .iter()
        .filter_map(|event| match event {
            ActivityEvent::ChildFinished {
                child_id,
                placement,
                exit_reason,
                ..
            } => Some((child_id.as_str(), placement.as_str(), exit_reason.as_str())),
            _ => None,
        })
        .collect();
    let exit_reason = format!("Error: {expected}");
    assert_eq!(
        finished,
        [(DIAGNOSTICS_CHILD, "worker", exit_reason.as_str())]
    );
}

// Regression guards for behaviors already supported before S087.

#[tokio::test]
async fn non_provider_errors_keep_their_messages_even_with_provider_like_text() {
    let session_error = || RuntimeError::Session(PRIVATE_RUNTIME_MESSAGE.into());
    for (path, error) in [
        (DiagnosticSpawnPath::DirectAsync, session_error()),
        (
            DiagnosticSpawnPath::Actor,
            acp_diagnostic_error(session_error()),
        ),
    ] {
        let expected = error.to_string();
        assert_public_child_failure(path, error, &expected).await;
    }
}

#[tokio::test]
async fn direct_retry_success_reaches_the_original_parent_join() {
    let run = run_diagnostic_child(
        DiagnosticSpawnPath::DirectAsync,
        RestartStrategy::RetryOnce,
        [private_auth_error().into()],
    )
    .await;
    assert!(run.immediate_error.is_none());
    assert_eq!(run.attempts, 2);
    assert!(run.after_spawn_errors.is_empty());
    assert_eq!(run.terminal.status, "completed");
    assert_eq!(
        run.terminal.result.unwrap().exit_reason,
        ExitReason::Complete
    );
}
