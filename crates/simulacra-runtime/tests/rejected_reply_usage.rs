use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use rust_decimal::Decimal;
use simulacra_context::SlidingWindowStrategy;
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use simulacra_runtime::{
    AgentLoop, AgentLoopConfig, CancellationToken, InMemoryJournalStorage, RuntimeError, TurnResult,
};
use simulacra_tool::ToolRegistry;
use simulacra_types::{
    AgentId, FinishReason, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalEntryKind, JournalStorage,
    Message, Provider, ProviderError, ProviderProfile, ProviderResponse, ProviderStreamSink,
    ResourceBudget, Role, StreamingProvider, TokenUsage, ToolDefinition,
};
use tokio::sync::Notify;

const AGENT: &str = "rejected-reply-agent";
const MODEL: &str = "gemini-request-alias";
const PROFILE_PROVIDER: &str = "host-profile-provider";

type Reply = Result<ProviderResponse, ProviderError>;
type ReplyFuture<'a> = Pin<Box<dyn Future<Output = Reply> + Send + 'a>>;

fn verified_usage() -> TokenUsage {
    TokenUsage {
        input_tokens: 37,
        output_tokens: 11,
        cache_read_input_tokens: 13,
        cache_write_input_tokens: 7,
    }
}

fn counts(usage: &TokenUsage) -> [u64; 4] {
    [
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_input_tokens,
        usage.cache_write_input_tokens,
    ]
}

fn rejection(usage: TokenUsage) -> Reply {
    Err(ProviderError::UnofferedTool { usage })
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn during<T>(&self, turn: impl Future<Output = T>, action: impl FnOnce()) -> T {
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(turn, async {
                self.entered.notified().await;
                action();
            })
        })
        .await
        .expect("the provider must reach the gate and the turn must settle");
        result
    }
}

struct Script {
    reply: Mutex<Option<Reply>>,
    provider_name: Option<&'static str>,
    streaming: bool,
    gate: Option<Arc<Gate>>,
    cancel_at_terminal: Option<CancellationToken>,
}

impl Script {
    fn new(reply: Reply, streaming: bool, provider_name: Option<&'static str>) -> Self {
        Self {
            reply: Mutex::new(Some(reply)),
            provider_name,
            streaming,
            gate: None,
            cancel_at_terminal: None,
        }
    }

    fn rejected(streaming: bool, provider: Option<&'static str>) -> Self {
        Self::new(rejection(verified_usage()), streaming, provider)
    }

    async fn reply(&self) -> Reply {
        let reply = self
            .reply
            .lock()
            .unwrap()
            .take()
            .expect("one provider call");
        if let Some(gate) = &self.gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        if let Some(cancel) = &self.cancel_at_terminal {
            cancel.signal();
        }
        reply
    }
}

impl Provider for Script {
    fn chat<'a>(
        &'a self,
        _: &'a [Message],
        _: &'a [ToolDefinition],
        _: &'a mut ResourceBudget,
    ) -> ReplyFuture<'a> {
        assert!(!self.streaming, "expected streaming dispatch");
        Box::pin(self.reply())
    }

    fn profile(&self) -> Option<ProviderProfile> {
        self.provider_name.map(|provider_name| ProviderProfile {
            provider_name,
            context_token_limit: None,
            image_tokens: None,
            max_output_tokens: None,
        })
    }

    fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
        self.streaming.then_some(self)
    }
}

impl StreamingProvider for Script {
    fn chat_stream<'a>(
        &'a self,
        _: &'a [Message],
        _: &'a [ToolDefinition],
        _: &'a mut ResourceBudget,
        _: &'a dyn ProviderStreamSink,
    ) -> ReplyFuture<'a> {
        assert!(self.streaming, "expected buffered dispatch");
        Box::pin(self.reply())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    agent: String,
    model: String,
    provider: Option<&'static str>,
    usage: [u64; 4],
}

#[derive(Default)]
struct Recorder {
    name: &'static str,
    ordinary: Mutex<Vec<(Phase, Operation)>>,
    rejected: Mutex<Vec<Observation>>,
}

impl HookModule for Recorder {
    fn name(&self) -> &str {
        self.name
    }

    fn invoke(&self, phase: Phase, operation: Operation, _: &str) -> Result<Verdict, HookError> {
        self.ordinary.lock().unwrap().push((phase, operation));
        Ok(Verdict::continue_unchanged())
    }

    fn observe_rejected_usage(
        &self,
        agent_id: &str,
        request_model: &str,
        request_provider: Option<&'static str>,
        usage: &TokenUsage,
    ) {
        self.rejected.lock().unwrap().push(Observation {
            agent: agent_id.into(),
            model: request_model.into(),
            provider: request_provider,
            usage: counts(usage),
        });
    }
}

struct DefaultObserver;

impl HookModule for DefaultObserver {
    fn name(&self) -> &str {
        "default-observer"
    }

    fn invoke(&self, _: Phase, _: Operation, _: &str) -> Result<Verdict, HookError> {
        Ok(Verdict::continue_unchanged())
    }
}

struct Rig {
    agent: AgentLoop,
    id: AgentId,
    journal: Arc<InMemoryJournalStorage>,
    llm: [Arc<Recorder>; 2],
    other: Arc<Recorder>,
}

impl Rig {
    fn new(agent_id: &str, script: Script, budget: ResourceBudget) -> Self {
        metrics();
        let id = AgentId(agent_id.into());
        let journal = Arc::new(InMemoryJournalStorage::new());
        let recorder = |name| {
            Arc::new(Recorder {
                name,
                ..Recorder::default()
            })
        };
        let llm = ["first-llm", "second-llm"].map(recorder);
        let other = recorder("other-operation");
        let mut pipeline = HookPipeline::new();
        pipeline.add(Operation::Llm, llm[0].clone());
        pipeline.add(Operation::Llm, Arc::new(DefaultObserver));
        pipeline.add(Operation::Llm, llm[1].clone());
        pipeline.add(Operation::Stop, other.clone());
        pipeline.add(Operation::ToolCall, other.clone());
        let mut tools = ToolRegistry::new();
        let pipeline = Arc::new(pipeline);
        tools.set_pipeline(pipeline.clone());
        let agent = AgentLoop::new(
            AgentLoopConfig {
                agent_id: id.clone(),
                system_prompt: "Test prompt.".into(),
                model: MODEL.into(),
                max_turns: 4,
                capability: Default::default(),
                context_token_limit: None,
            },
            Box::new(script),
            tools,
            Box::new(SlidingWindowStrategy::new()),
            journal.clone(),
            budget,
            None,
            Some(pipeline),
        );
        Self {
            agent,
            id,
            journal,
            llm,
            other,
        }
    }

    fn assert_no_success(&self, messages: &[Message]) {
        assert_eq!(messages, [message(Role::User, "go")]);
        self.assert_ordinary_hooks(&[(Phase::Before, Operation::Llm)]);
        assert!(self.other.ordinary.lock().unwrap().is_empty());
        let entries = self.journal.read_all(&self.id).unwrap();
        assert!(!entries.iter().any(|entry| matches!(
            entry.entry,
            JournalEntryKind::LlmResponse { .. }
                | JournalEntryKind::ToolCall { .. }
                | JournalEntryKind::ToolResult { .. }
        )));
        assert_eq!(
            counts(&self.journal.query_token_usage(&self.id).unwrap()),
            [0; 4]
        );
        assert_eq!(self.agent.budget().used_turns, 0);
    }

    fn assert_ordinary_hooks(&self, expected: &[(Phase, Operation)]) {
        for hook in &self.llm {
            assert_eq!(
                hook.ordinary.lock().unwrap().as_slice(),
                expected,
                "{}",
                hook.name()
            );
        }
    }

    fn assert_observations(&self, expected: &[Observation]) {
        for hook in &self.llm {
            assert_eq!(
                hook.rejected.lock().unwrap().as_slice(),
                expected,
                "{}",
                hook.name()
            );
        }
        assert!(self.other.rejected.lock().unwrap().is_empty());
    }

    fn assert_verified_observation(&self, provider: Option<&'static str>) {
        self.assert_observations(&[Observation {
            agent: self.id.0.clone(),
            model: MODEL.into(),
            provider,
            usage: counts(&verified_usage()),
        }]);
    }
}

fn budget(max_tokens: u64) -> ResourceBudget {
    ResourceBudget::new(max_tokens, 4, Decimal::ZERO, 0)
}

fn message(role: Role, content: &str) -> Message {
    Message {
        role,
        content: content.into(),
        tool_calls: vec![],
        tool_call_id: None,
        provider_content: vec![],
    }
}

fn conversation() -> Vec<Message> {
    vec![message(Role::User, "go")]
}

fn successful_reply() -> Reply {
    Ok(ProviderResponse {
        message: message(Role::Assistant, "finished"),
        token_usage: verified_usage(),
        finish_reason: FinishReason::EndTurn,
        provider_response_id: Some("live-response-id".into()),
        model: "resolved-model".into(),
    })
}

fn assert_rejection(result: Result<impl std::fmt::Debug, RuntimeError>, usage: &TokenUsage) {
    let Err(RuntimeError::Provider(error @ ProviderError::UnofferedTool { .. })) = result else {
        panic!("expected provider rejection, got {result:?}");
    };
    assert!(!error.is_retryable());
    assert_eq!(counts(error.rejected_usage().unwrap()), counts(usage));
}

#[tokio::test]
async fn verified_rejection_charges_the_limit_and_notifies_each_llm_observer() {
    for (streaming, provider) in [
        (false, Some(PROFILE_PROVIDER)),
        (true, Some(PROFILE_PROVIDER)),
        (false, None),
    ] {
        let mut rig = Rig::new(AGENT, Script::rejected(streaming, provider), budget(48));
        let mut messages = conversation();
        assert_rejection(
            rig.agent.run_single_turn(&mut messages).await,
            &verified_usage(),
        );
        assert_eq!(rig.agent.budget().used_tokens, 48);
        assert!(matches!(
            rig.agent.run_single_turn(&mut messages).await.unwrap(),
            TurnResult::BudgetExhausted
        ));
        rig.assert_verified_observation(provider);
        rig.assert_no_success(&messages);
        let entries = rig.journal.read_all(&rig.id).unwrap();
        assert!(matches!(
            entries.iter().map(|entry| &entry.entry).collect::<Vec<_>>().as_slice(),
            [JournalEntryKind::TurnStart, JournalEntryKind::LlmRequest { model, message_count: 1 }]
                if model == MODEL
        ));
    }
}

#[tokio::test]
async fn concurrent_shared_charges_survive_rejected_usage_and_saturate() {
    for (starting_tokens, expected) in [(5, 72), (u64::MAX - 20, u64::MAX)] {
        let gate = Arc::new(Gate::default());
        let mut script = Script::rejected(true, Some(PROFILE_PROVIDER));
        script.gate = Some(gate.clone());
        let mut initial = budget(0);
        initial.used_tokens = starting_tokens;
        let mirror = Arc::new(Mutex::new(initial.clone()));
        let turns = Arc::new(AtomicU64::new(0));
        let mut rig = Rig::new(AGENT, script, initial);
        rig.agent
            .set_proc_budget_mirror(mirror.clone(), turns.clone());
        let mut messages = conversation();

        let result = gate
            .during(rig.agent.run_single_turn(&mut messages), || {
                mirror.lock().unwrap().used_tokens += 19;
                gate.release.notify_one();
            })
            .await;

        assert_rejection(result, &verified_usage());
        assert_eq!(mirror.lock().unwrap().used_tokens, expected);
        assert_eq!(rig.agent.budget().used_tokens, expected);
        assert_eq!(mirror.lock().unwrap().used_turns, 0);
        assert_eq!(turns.load(Ordering::Relaxed), 0);
        rig.assert_verified_observation(Some(PROFILE_PROVIDER));
        rig.assert_no_success(&messages);
    }
}

#[tokio::test]
async fn verified_usage_saturates_when_input_and_output_overflow() {
    let usage = TokenUsage {
        input_tokens: u64::MAX - 1,
        output_tokens: 11,
        ..verified_usage()
    };
    let mut rig = Rig::new(
        AGENT,
        Script::new(rejection(usage.clone()), false, None),
        budget(0),
    );
    let mut messages = conversation();
    assert_rejection(rig.agent.run_single_turn(&mut messages).await, &usage);
    assert_eq!(rig.agent.budget().used_tokens, u64::MAX);
}

#[tokio::test]
async fn errors_without_verified_usage_do_not_charge_or_notify() {
    let local_diagnostic = ProviderError::UnofferedTool {
        usage: verified_usage(),
    }
    .to_string();
    for (streaming, error) in [
        (false, ProviderError::BadRequest(local_diagnostic)),
        (
            false,
            ProviderError::AuthError("invalid credentials".into()),
        ),
        (
            true,
            ProviderError::Other("stream ended before its terminal event".into()),
        ),
    ] {
        let expected = error.to_string();
        let mut rig = Rig::new(
            AGENT,
            Script::new(Err(error), streaming, Some(PROFILE_PROVIDER)),
            budget(100),
        );
        let mut messages = conversation();
        let Err(RuntimeError::Provider(error)) = rig.agent.run_single_turn(&mut messages).await
        else {
            panic!("expected the original provider error");
        };
        assert_eq!(error.to_string(), expected);
        assert!(error.rejected_usage().is_none());
        rig.assert_observations(&[]);
        assert_eq!(rig.agent.budget().used_tokens, 0);
        rig.assert_no_success(&messages);
    }
}

#[tokio::test]
async fn successful_live_and_replayed_replies_use_the_ordinary_hooks_only() {
    let mut live = Rig::new(
        AGENT,
        Script::new(successful_reply(), false, Some(PROFILE_PROVIDER)),
        budget(100),
    );
    let mut replay = Rig::new(
        AGENT,
        Script::rejected(false, Some(PROFILE_PROVIDER)),
        budget(100),
    );
    assert_ordinary_success(&mut live).await;
    replay
        .agent
        .set_replay_journal(live.journal.read_all(&live.id).unwrap());
    assert_ordinary_success(&mut replay).await;
}

async fn assert_ordinary_success(rig: &mut Rig) {
    let mut messages = conversation();
    assert!(matches!(
        rig.agent.run_single_turn(&mut messages).await.unwrap(),
        TurnResult::Complete { .. }
    ));
    assert_eq!(
        messages,
        [
            message(Role::User, "go"),
            message(Role::Assistant, "finished")
        ]
    );
    rig.assert_ordinary_hooks(&[
        (Phase::Before, Operation::Llm),
        (Phase::After, Operation::Llm),
    ]);
    rig.assert_observations(&[]);
    assert_eq!(rig.agent.budget().used_tokens, 48);
    assert_eq!(rig.agent.budget().used_turns, 1);
}

#[tokio::test]
async fn cancellation_preserves_the_distinction_between_pending_and_delivered_usage() {
    for (streaming, delivered) in [(true, false), (true, true), (false, true)] {
        let gate = Arc::new(Gate::default());
        let cancel = CancellationToken::new(Duration::from_millis(50));
        let mut script = Script::rejected(streaming, Some(PROFILE_PROVIDER));
        script.gate = Some(gate.clone());
        if delivered {
            // The token is signalled in the same provider poll that returns the error.
            script.cancel_at_terminal = Some(cancel.clone());
        }
        let mut rig = Rig::new(AGENT, script, budget(100));
        rig.agent.set_cancellation_token(cancel.clone());
        let mut messages = conversation();

        let result = gate
            .during(rig.agent.run_single_turn(&mut messages), || {
                if delivered {
                    gate.release.notify_one();
                } else {
                    cancel.signal();
                }
            })
            .await;

        if delivered {
            assert_rejection(result, &verified_usage());
            assert_eq!(rig.agent.budget().used_tokens, 48);
            rig.assert_verified_observation(Some(PROFILE_PROVIDER));
        } else {
            assert!(matches!(result.unwrap(), TurnResult::Cancelled));
            assert_eq!(rig.agent.budget().used_tokens, 0);
            rig.assert_observations(&[]);
        }
        rig.assert_no_success(&messages);
    }
}

#[tokio::test]
async fn governance_kill_wins_and_preserves_verified_rejection_usage() {
    let gate = Arc::new(Gate::default());
    let mut script = Script::rejected(false, Some(PROFILE_PROVIDER));
    script.gate = Some(gate.clone());
    let initial = budget(100);
    let mirror = Arc::new(Mutex::new(initial.clone()));
    let turns = Arc::new(AtomicU64::new(0));
    let mut rig = Rig::new(AGENT, script, initial);
    rig.agent.set_proc_budget_mirror(mirror.clone(), turns);
    let journal = rig.journal.clone();
    let mut messages = conversation();

    let result = gate
        .during(rig.agent.run_single_turn(&mut messages), || {
            journal
                .append(JournalEntry {
                    schema_version: JOURNAL_SCHEMA_VERSION,
                    agent_id: AgentId(AGENT.into()),
                    timestamp_ms: 0,
                    entry: JournalEntryKind::HookKill {
                        hook_name: "spawn-policy".into(),
                        operation: "spawn".into(),
                        reason: "kill parent".into(),
                    },
                })
                .unwrap();
            gate.release.notify_one();
        })
        .await;

    assert!(matches!(
        result,
        Err(RuntimeError::HookKill { hook, reason }) if hook == "spawn-policy" && reason == "kill parent"
    ));
    assert_eq!(rig.agent.budget().used_tokens, 48);
    assert_eq!(mirror.lock().unwrap().used_tokens, 48);
    rig.assert_verified_observation(Some(PROFILE_PROVIDER));
    rig.assert_no_success(&messages);
}

const TOKENS: &str = "simulacra.agent.budget.tokens_used";
const TURNS: &str = "simulacra.agent.turns";
const BUDGET_TURNS: &str = "simulacra.agent.budget.turns_used";
const AGENT_LABEL: &str = "simulacra.agent.id";

struct CounterPoint {
    name: String,
    value: u64,
    labels: Vec<KeyValue>,
}

#[derive(Clone, Default)]
struct CounterCapture(Arc<Mutex<Vec<CounterPoint>>>);

impl PushMetricExporter for CounterCapture {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let mut points = Vec::new();
        for metric in metrics.scope_metrics().flat_map(|scope| scope.metrics()) {
            if [TOKENS, TURNS, BUDGET_TURNS].contains(&metric.name())
                && let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data()
            {
                points.extend(sum.data_points().map(|point| CounterPoint {
                    name: metric.name().into(),
                    value: point.value(),
                    labels: point.attributes().cloned().collect(),
                }));
            }
        }
        *self.0.lock().unwrap() = points;
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

fn metrics() -> &'static (SdkMeterProvider, CounterCapture) {
    // The runtime binds its cached instruments on first use, whichever test runs first.
    static METRICS: OnceLock<(SdkMeterProvider, CounterCapture)> = OnceLock::new();
    METRICS.get_or_init(|| {
        let capture = CounterCapture::default();
        let reader = PeriodicReader::builder(capture.clone())
            .with_interval(Duration::from_secs(3600))
            .build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        opentelemetry::global::set_meter_provider(provider.clone());
        (provider, capture)
    })
}

#[tokio::test]
async fn rejected_run_exports_only_the_token_charge_with_existing_labels() {
    const REJECTED: &str = "rejected-metric-agent";
    const CONTROL: &str = "successful-metric-agent";
    let mut rejected = Rig::new(
        REJECTED,
        Script::rejected(true, Some(PROFILE_PROVIDER)),
        budget(100),
    );
    let mut control = Rig::new(
        CONTROL,
        Script::new(successful_reply(), false, Some(PROFILE_PROVIDER)),
        budget(100),
    );
    assert_rejection(rejected.agent.run("go").await, &verified_usage());
    assert_eq!(control.agent.run("go").await.unwrap().used_turns, 1);

    let (provider, capture) = metrics();
    provider.force_flush().unwrap();
    let points = capture.0.lock().unwrap();
    let model_label = KeyValue::new("gen_ai.request.model", MODEL);
    for (agent, mut expected) in [
        (REJECTED, vec![(TOKENS, 48)]),
        (CONTROL, vec![(TOKENS, 48), (TURNS, 1), (BUDGET_TURNS, 1)]),
    ] {
        let agent_label = KeyValue::new(AGENT_LABEL, agent);
        let mut values = Vec::new();
        for point in points
            .iter()
            .filter(|point| point.labels.contains(&agent_label))
        {
            assert_eq!(point.labels.len(), 2, "{}: {:?}", point.name, point.labels);
            assert!(
                point.labels.contains(&model_label),
                "{}: {:?}",
                point.name,
                point.labels
            );
            values.push((point.name.as_str(), point.value));
        }
        values.sort_unstable();
        expected.sort_unstable();
        assert_eq!(values, expected, "{agent}");
    }
}
