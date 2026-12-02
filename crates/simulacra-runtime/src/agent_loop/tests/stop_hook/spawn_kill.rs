use super::*;

const SPAWN_HOOK: &str = "check-settled-child";
const SPAWN_KILL_REASON: &str = "child settlement violates policy";

struct PublishSpawnKillDuringStop {
    agent_id: AgentId,
    journal: Arc<InMemoryJournalStorage>,
    verdict: Verdict,
}

impl HookModule for PublishSpawnKillDuringStop {
    fn name(&self) -> &str {
        STOP_HOOK
    }

    fn invoke(
        &self,
        phase: Phase,
        operation: Operation,
        _context: &str,
    ) -> Result<Verdict, HookError> {
        assert_eq!((phase, operation), (Phase::Before, Operation::Stop));
        self.journal
            .append(JournalEntry {
                schema_version: JOURNAL_SCHEMA_VERSION,
                agent_id: self.agent_id.clone(),
                timestamp_ms: 0,
                entry: JournalEntryKind::HookKill {
                    hook_name: SPAWN_HOOK.into(),
                    operation: "spawn".into(),
                    reason: SPAWN_KILL_REASON.into(),
                },
            })
            .unwrap();
        Ok(self.verdict.clone())
    }
}

async fn assert_spawn_kill_overrides_stop_verdict(verdict: Verdict) {
    let config = AgentLoopConfig {
        // There is no next turn to catch a kill missed on the denial path.
        max_turns: 1,
        ..default_config()
    };
    let mut fixture = stop_loop(config, vec![text_response("Final reply")], &[]);
    let mut pipeline = HookPipeline::new();
    pipeline.add(
        Operation::Stop,
        Arc::new(PublishSpawnKillDuringStop {
            agent_id: fixture.agent_id.clone(),
            journal: fixture.journal.clone(),
            verdict,
        }),
    );
    fixture.agent.pipeline = Some(Arc::new(pipeline));

    let output = fixture.agent.run("Give me a reply.").await.unwrap();

    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert_eq!(
        output.exit_reason,
        ExitReason::PolicyKill {
            hook: SPAWN_HOOK.into(),
            reason: SPAWN_KILL_REASON.into(),
        }
    );
    let entries = fixture.journal.read_all(&fixture.agent_id).unwrap();
    let stop_verdict = entries.iter().find(|entry| {
        matches!(
            &entry.entry,
            JournalEntryKind::HookDenial { operation, .. }
                | JournalEntryKind::HookKill { operation, .. } if operation == "stop"
        )
    });
    assert!(
        stop_verdict.is_none(),
        "spawn kill should prevent journaling a stop verdict, got {stop_verdict:?}"
    );
}

#[tokio::test]
async fn spawn_kill_during_the_stop_hook_overrides_continue() {
    assert_spawn_kill_overrides_stop_verdict(Verdict::continue_unchanged()).await;
}

#[tokio::test]
async fn spawn_kill_during_the_stop_hook_overrides_denial() {
    assert_spawn_kill_overrides_stop_verdict(Verdict::Deny(DENIAL_REASON.into())).await;
}

#[tokio::test]
async fn spawn_kill_during_the_stop_hook_overrides_kill() {
    assert_spawn_kill_overrides_stop_verdict(Verdict::Kill(KILL_REASON.into())).await;
}
