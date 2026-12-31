use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_decimal::Decimal;
use simulacra_runtime::{
    AgentInputQueue, AgentLoopOutput, AgentSupervisor, BoxTaskFuture, CancellationToken,
    ChildStatus, ChildTerminalResult, InMemoryJournalStorage, MessagePriority, RestartStrategy,
    RuntimeError, SpawnAck, SpawnConfig, SpawnResult, SupervisorMessage, SupervisorPayload,
    TaskFactory,
};
use simulacra_types::{
    AgentId, CapabilityToken, ExitReason, ProviderError, ResourceBudget, TokenUsage,
};
use tokio::sync::{mpsc, oneshot};

use BudgetAccess::{Shared, ValueOnly};

type Budget = Arc<Mutex<ResourceBudget>>;

struct Gate {
    started: oneshot::Sender<Budget>,
    release: oneshot::Receiver<()>,
}

struct Attempt {
    tokens: u64,
    result: SpawnResult,
    gate: Option<Gate>,
}

impl Attempt {
    fn new(tokens: u64, result: SpawnResult) -> Self {
        Self {
            tokens,
            result,
            gate: None,
        }
    }

    fn hold(mut self) -> (Self, oneshot::Receiver<Budget>, oneshot::Sender<()>) {
        let (started, account) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        self.gate = Some(Gate {
            started,
            release: wait,
        });
        (self, account, release)
    }
}

#[derive(Default)]
struct FixtureFactory {
    initial: Mutex<HashMap<&'static str, Attempt>>,
    value_only: Mutex<HashMap<&'static str, VecDeque<SpawnResult>>>,
    calls: Mutex<Vec<(AgentId, BudgetAccess)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BudgetAccess {
    Shared,
    ValueOnly,
}

impl FixtureFactory {
    fn plan(&self, id: &'static str, attempt: Attempt) {
        assert!(self.initial.lock().unwrap().insert(id, attempt).is_none());
    }

    fn plan_value_only(&self, id: &'static str, results: impl IntoIterator<Item = SpawnResult>) {
        let mut plans = self.value_only.lock().unwrap();
        assert!(plans.insert(id, results.into_iter().collect()).is_none());
    }

    fn assert_calls(&self, expected: &[(&str, BudgetAccess)]) {
        let calls = self.calls.lock().unwrap();
        let actual: Vec<_> = calls
            .iter()
            .map(|(id, shared)| (id.0.as_str(), *shared))
            .collect();
        assert_eq!(actual, expected);
    }
}

impl TaskFactory for FixtureFactory {
    fn validate_spawn_config(&self, config: &SpawnConfig) -> Result<(), RuntimeError> {
        assert_eq!(config.placement, "worker");
        Ok(())
    }

    fn create_task(&self, config: SpawnConfig, _cancel: CancellationToken) -> BoxTaskFuture {
        self.calls
            .lock()
            .unwrap()
            .push((config.agent_id.clone(), ValueOnly));
        let result = self
            .value_only
            .lock()
            .unwrap()
            .get_mut(config.agent_id.0.as_str())
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("unexpected value-only attempt for {}", config.agent_id.0));
        Box::pin(async move { result })
    }

    fn create_task_with_input_and_budget(
        &self,
        config: SpawnConfig,
        cancel: CancellationToken,
        input: AgentInputQueue,
        account: Budget,
    ) -> BoxTaskFuture {
        let attempt = self
            .initial
            .lock()
            .unwrap()
            .remove(config.agent_id.0.as_str());
        let Some(Attempt {
            tokens,
            result,
            gate,
        }) = attempt
        else {
            return self.create_task_with_input(config, cancel, input);
        };
        self.calls.lock().unwrap().push((config.agent_id, Shared));
        Box::pin(async move {
            if tokens != 0 {
                let mut child = account.lock().unwrap();
                child.used_tokens = child.used_tokens.saturating_add(tokens);
                child.used_turns += 4;
                child.used_cost += Decimal::from(5);
            }
            if let Some(gate) = gate {
                gate.started.send(account).unwrap();
                gate.release.await.expect("test releases child");
            }
            result
        })
    }
}

fn capability() -> CapabilityToken {
    CapabilityToken {
        spawn_placements: vec!["worker".into()],
        ..CapabilityToken::default()
    }
}

fn setup(limit: u64, used_tokens: u64) -> (AgentSupervisor, Budget, Arc<FixtureFactory>) {
    let budget = Arc::new(Mutex::new(ResourceBudget {
        used_tokens,
        ..ResourceBudget::new(limit, 0, Decimal::ZERO, 0)
    }));
    let factory = Arc::new(FixtureFactory::default());
    let mut supervisor = AgentSupervisor::with_task_factory_and_shared_budget(
        capability(),
        budget.clone(),
        factory.clone(),
    );
    supervisor.set_root_agent_id(AgentId("root".into()));
    supervisor.set_journal_storage(Arc::new(InMemoryJournalStorage::new()));
    (supervisor, budget, factory)
}

fn child(id: &str, limit: u64) -> SpawnConfig {
    SpawnConfig {
        agent_id: AgentId(id.into()),
        parent_id: AgentId("root".into()),
        capability: None,
        budget: ResourceBudget::new(limit, 0, Decimal::ZERO, 0),
        restart_strategy: RestartStrategy::LetCrash,
        placement: "worker".into(),
        task: "test token settlement".into(),
        instructions: None,
        placement_target: None,
    }
}

fn rejected_reply() -> SpawnResult {
    Err(RuntimeError::Provider(ProviderError::UnofferedTool {
        usage: TokenUsage {
            input_tokens: 6,
            output_tokens: 3,
            cache_read_input_tokens: 2,
            cache_write_input_tokens: 1,
        },
    }))
}

fn output(exit_reason: ExitReason) -> SpawnResult {
    Ok(AgentLoopOutput {
        exit_reason,
        messages: vec![],
        token_usage: TokenUsage {
            input_tokens: 5,
            output_tokens: 2,
            cache_read_input_tokens: 2,
            cache_write_input_tokens: 1,
        },
        reported_tool_uses: None,
        used_turns: 1,
        used_cost: Decimal::from(2),
    })
}

fn no_usage() -> SpawnResult {
    Ok(AgentLoopOutput {
        token_usage: TokenUsage::default(),
        used_turns: 0,
        used_cost: Decimal::ZERO,
        ..output(ExitReason::Complete).unwrap()
    })
}

fn assert_usage(account: &Budget, tokens: u64, turns: u32, cost: u32, children: u32) {
    let budget = account.lock().unwrap();
    assert_eq!(
        (
            budget.used_tokens,
            budget.used_turns,
            budget.used_cost,
            budget.used_sub_agents
        ),
        (tokens, turns, Decimal::from(cost), children),
    );
}

async fn receive<T>(reply: oneshot::Receiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), reply)
        .await
        .expect("timed out waiting for child or supervisor")
        .expect("child or supervisor dropped the reply channel")
}

struct Actor(mpsc::Sender<SupervisorMessage>);

impl Actor {
    fn start(supervisor: AgentSupervisor) -> Self {
        let (sender, receiver) = mpsc::channel(8);
        tokio::spawn(async move { supervisor.run_actor_loop(receiver).await });
        Self(sender)
    }

    async fn request<T>(
        &self,
        caller: &AgentId,
        payload: impl FnOnce(oneshot::Sender<T>) -> SupervisorPayload,
    ) -> T {
        let (sender, receiver) = oneshot::channel();
        self.0
            .send(SupervisorMessage {
                priority: MessagePriority::Command,
                agent_id: caller.clone(),
                payload: payload(sender),
            })
            .await
            .unwrap();
        receive(receiver).await
    }

    async fn spawn(&self, config: SpawnConfig) -> Result<SpawnAck, RuntimeError> {
        let caller = config.parent_id.clone();
        self.request(&caller, |reply| {
            SupervisorPayload::Spawn(Box::new(config), reply)
        })
        .await
    }

    async fn join(&self, owner: &str, id: &AgentId) -> ChildTerminalResult {
        self.request(&AgentId(owner.into()), |reply| {
            SupervisorPayload::JoinChild(id.clone(), reply)
        })
        .await
        .unwrap()
    }

    async fn status(&self, id: &AgentId) -> ChildStatus {
        self.request(&AgentId("root".into()), |reply| {
            SupervisorPayload::ChildStatus(id.clone(), reply)
        })
        .await
        .unwrap()
    }
}

fn assert_token_rejection(result: Result<SpawnAck, RuntimeError>, remaining: u64) {
    let RuntimeError::BudgetExhausted(error) = result.expect_err("request should exceed headroom")
    else {
        panic!("expected a budget rejection");
    };
    assert!(error.resource.starts_with("max_tokens"));
    assert_eq!(error.limit, remaining.to_string());
}

#[tokio::test]
async fn immediate_direct_failure_settles_only_the_increase_before_returning() {
    let (mut supervisor, parent, factory) = setup(100, 4);
    // The child ran one earlier call as well as the rejected reply (9 tokens).
    factory.plan("failed", Attempt::new(23, rejected_reply()));
    let mut config = child("failed", 60);
    config.budget.used_tokens = 11;

    let error = supervisor
        .spawn_agent(config)
        .expect_err("immediate error reaches caller");
    assert!(matches!(error, RuntimeError::Session(_)));
    factory.assert_calls(&[("failed", Shared)]);
    assert_usage(&parent, 27, 0, 0, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_failure_releases_headroom_and_preserves_parent_charges() {
    let (supervisor, parent, factory) = setup(100, 3);
    let (attempt, started, release) = Attempt::new(23, rejected_reply()).hold();
    factory.plan("failed", attempt);
    for id in ["too-large", "still-too-large", "sibling"] {
        factory.plan_value_only(id, [no_usage()]);
    }
    let actor = Actor::start(supervisor);

    let failed = actor.spawn(child("failed", 60)).await.unwrap().child_id;
    receive(started).await;
    assert_token_rejection(actor.spawn(child("too-large", 38)).await, 37);
    factory.assert_calls(&[("failed", Shared)]);
    assert_usage(&parent, 3, 0, 0, 1);
    parent.lock().unwrap().used_tokens += 8;
    release.send(()).unwrap();

    let terminal = actor.join("root", &failed).await;
    assert_eq!(terminal.status, "failed");
    assert!(terminal.result.is_err());
    assert_usage(&parent, 34, 0, 0, 1);
    assert!(actor.status(&failed).await.ready);
    assert!(actor.join("root", &failed).await.result.is_err());
    assert_usage(&parent, 34, 0, 0, 1);
    assert_token_rejection(actor.spawn(child("still-too-large", 67)).await, 66);
    let sibling = actor.spawn(child("sibling", 66)).await.unwrap().child_id;
    assert!(actor.join("root", &sibling).await.result.is_ok());
    factory.assert_calls(&[("failed", Shared), ("sibling", ValueOnly)]);
    assert_usage(&parent, 34, 0, 0, 2);
}

#[tokio::test]
async fn killed_child_settles_verified_tokens_and_preserves_the_partial_output() {
    let (supervisor, parent, factory) = setup(200, 0);
    factory.plan_value_only("legacy", [output(ExitReason::Complete)]);
    factory.plan("success", Attempt::new(7, output(ExitReason::Complete)));
    let killed = ExitReason::PolicyKill {
        hook: "governance".into(),
        reason: "fixture".into(),
    };
    factory.plan("killed", Attempt::new(19, output(killed.clone())));
    let actor = Actor::start(supervisor);

    for id in ["legacy", "success"] {
        let mut config = child(id, 60);
        config.budget.used_tokens = 30;
        let child_id = actor.spawn(config).await.unwrap().child_id;
        assert_eq!(
            actor
                .join("root", &child_id)
                .await
                .result
                .unwrap()
                .exit_reason,
            ExitReason::Complete
        );
    }
    assert_usage(&parent, 14, 2, 4, 2);

    let child_id = actor.spawn(child("killed", 60)).await.unwrap().child_id;
    let terminal = actor.join("root", &child_id).await;
    assert_eq!(terminal.status, "failed");
    let partial = terminal.result.unwrap();
    assert_eq!(partial.exit_reason, killed);
    assert_eq!(partial.token_usage.total(), 7);
    factory.assert_calls(&[
        ("legacy", ValueOnly),
        ("success", Shared),
        ("killed", Shared),
    ]);
    assert_usage(&parent, 33, 3, 6, 3);
}

#[tokio::test]
async fn pending_direct_failure_counts_shared_usage_and_only_the_successful_retry() {
    let (mut supervisor, parent, factory) = setup(100, 2);
    let (attempt, started, release) = Attempt::new(12, rejected_reply()).hold();
    factory.plan("retried", attempt);
    factory.plan_value_only("retried", [rejected_reply(), output(ExitReason::Complete)]);
    let mut config = child("retried", 60);
    config.budget.used_tokens = 10;
    config.restart_strategy = RestartStrategy::RetryTwiceThenFail;
    let child_id = config.agent_id.clone();

    supervisor
        .spawn_agent(config)
        .expect("first attempt stays pending");
    receive(started).await;
    assert_usage(&parent, 2, 0, 0, 1);
    release.send(()).unwrap();
    let actor = Actor::start(supervisor);
    assert_eq!(
        actor
            .join("root", &child_id)
            .await
            .result
            .unwrap()
            .exit_reason,
        ExitReason::Complete,
    );
    factory.assert_calls(&[
        ("retried", Shared),
        ("retried", ValueOnly),
        ("retried", ValueOnly),
    ]);
    assert_usage(&parent, 21, 1, 2, 1);
}

#[tokio::test]
async fn a_value_only_retry_failure_carries_no_settleable_usage() {
    let (supervisor, parent, factory) = setup(100, 0);
    factory.plan("retried", Attempt::new(23, rejected_reply()));
    factory.plan_value_only("retried", [rejected_reply()]);
    let actor = Actor::start(supervisor);
    let mut config = child("retried", 60);
    config.restart_strategy = RestartStrategy::RetryOnce;

    let child_id = actor.spawn(config).await.unwrap().child_id;
    assert!(actor.join("root", &child_id).await.result.is_err());
    factory.assert_calls(&[("retried", Shared), ("retried", ValueOnly)]);
    assert_usage(&parent, 23, 0, 0, 1);
}

#[tokio::test]
async fn zero_parent_limit_admits_work_and_settles_with_saturation() {
    let (mut supervisor, parent, factory) = setup(0, u64::MAX - 15);
    for (id, tokens, children) in [("first", u64::MAX - 6, 1), ("second", u64::MAX, 2)] {
        factory.plan(id, Attempt::new(9, rejected_reply()));
        supervisor
            .spawn_agent(child(id, 0))
            .expect_err("immediate child error");
        assert_usage(&parent, tokens, 0, 0, children);
    }
    factory.assert_calls(&[("first", Shared), ("second", Shared)]);
}

#[tokio::test]
async fn descendant_failure_settles_into_its_immediate_parent_only() {
    let (supervisor, root, factory) = setup(200, 0);
    let (parent_plan, parent_started, release_parent) =
        Attempt::new(7, output(ExitReason::Complete)).hold();
    let (peer_plan, peer_started, release_peer) = Attempt::new(0, no_usage()).hold();
    factory.plan("parent", parent_plan);
    factory.plan("peer", peer_plan);
    factory.plan("leaf", Attempt::new(9, rejected_reply()));
    let actor = Actor::start(supervisor);

    let mut parent_config = child("parent", 60);
    parent_config.capability = Some(capability());
    let parent_id = actor.spawn(parent_config).await.unwrap().child_id;
    let parent = receive(parent_started).await;
    assert_usage(&parent, 7, 4, 5, 0);
    let peer_id = actor.spawn(child("peer", 60)).await.unwrap().child_id;
    let peer = receive(peer_started).await;
    let mut leaf = child("leaf", 40);
    leaf.parent_id = parent_id.clone();

    let leaf_id = actor.spawn(leaf).await.unwrap().child_id;
    assert!(actor.join(&parent_id.0, &leaf_id).await.result.is_err());
    let leaf_settlement = parent.lock().unwrap().clone();
    assert_usage(&peer, 0, 0, 0, 0);
    assert_usage(&root, 0, 0, 0, 2);

    release_parent.send(()).unwrap();
    release_peer.send(()).unwrap();
    let parent_output = actor.join("root", &parent_id).await.result.unwrap();
    assert_eq!(parent_output.token_usage.total(), 7);
    assert!(actor.join("root", &peer_id).await.result.is_ok());
    assert_eq!(leaf_settlement.used_sub_agents, 1);
    assert_eq!(leaf_settlement.used_tokens, 16);
    assert_usage(&root, 16, 1, 2, 2);
    assert!(actor.join("root", &parent_id).await.result.is_ok());
    assert_usage(&root, 16, 1, 2, 2);
}
