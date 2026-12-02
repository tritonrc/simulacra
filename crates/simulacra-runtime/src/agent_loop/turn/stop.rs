//! Asking the `stop` hooks before a reply with no tool call ends the run.

use simulacra_hooks::{HookError, Operation, Verdict};

use super::*;

/// A stop that was not let through, by the chain or, on replay, by the record.
struct StopRefusal {
    kill: bool,
    hook: String,
    reason: String,
}

impl AgentLoop {
    /// `Some(reason)` when the stop was denied: the denial is journaled and
    /// counted, and the caller keeps the run going.
    pub(super) fn ask_stop_hooks(
        &mut self,
        reply: &simulacra_types::ProviderResponse,
    ) -> Result<Option<String>, RuntimeError> {
        // While recorded entries remain the record decides, as it does for a
        // tool call's result, so a run replays the same whatever its hooks.
        let replaying = self.has_replay_entry();
        let refusal = if replaying {
            self.recorded_stop_refusal()
        } else {
            self.stop_chain_refusal(reply)?
        };
        let Some(StopRefusal { kill, hook, reason }) = refusal else {
            self.stop_denials = 0;
            return Ok(None);
        };
        let (hook_name, operation) = (hook.clone(), "stop".to_string());
        self.journal_entry(if kill {
            JournalEntryKind::HookKill {
                hook_name,
                operation,
                reason: reason.clone(),
            }
        } else {
            JournalEntryKind::HookDenial {
                hook_name,
                operation,
                reason: reason.clone(),
            }
        })?;
        if replaying {
            self.take_replay_entry()?;
        }
        if kill {
            return Err(RuntimeError::HookKill { hook, reason });
        }
        tracing::info!(
            simulacra.agent.id = %self.config.agent_id.0,
            simulacra.hook.name = %hook,
            reason = %reason,
            "hook denied stop"
        );
        self.stop_denials = self.stop_denials.saturating_add(1);
        Ok(Some(reason))
    }

    fn stop_chain_refusal(
        &self,
        reply: &simulacra_types::ProviderResponse,
    ) -> Result<Option<StopRefusal>, RuntimeError> {
        let Some(pipeline) = self.pipeline.as_ref() else {
            return Ok(None);
        };
        let context = serde_json::json!({
            "agent_id": &self.config.agent_id.0,
            "content": &reply.message.content,
            "finish_reason": &reply.finish_reason,
            "denials": self.stop_denials,
        })
        .to_string();
        let (kill, hook, reason) = match pipeline.run_before_attributed(Operation::Stop, &context) {
            Ok((Verdict::Continue(_), ..)) => return Ok(None),
            Ok((Verdict::Deny(reason), _, Some(hook))) => (false, hook, reason),
            Ok((Verdict::Kill(reason), _, Some(hook)))
            | Err(HookError::Killed { hook, reason }) => (true, hook, reason),
            Ok((_, _, None)) => {
                return Err(RuntimeError::HookError(
                    "stop hook verdict without hook attribution".into(),
                ));
            }
            Err(e) => return Err(RuntimeError::HookError(e.to_string())),
        };
        Ok(Some(StopRefusal { kill, hook, reason }))
    }

    /// The record's next entry, when it is a `stop` chain's denial or kill.
    fn recorded_stop_refusal(&self) -> Option<StopRefusal> {
        let (kill, hook, operation, reason) = match self.replay.as_ref()?.peek()? {
            JournalEntryKind::HookDenial {
                hook_name,
                operation,
                reason,
            } => (false, hook_name, operation, reason),
            JournalEntryKind::HookKill {
                hook_name,
                operation,
                reason,
            } => (true, hook_name, operation, reason),
            _ => return None,
        };
        (operation == "stop").then(|| StopRefusal {
            kill,
            hook: hook.clone(),
            reason: reason.clone(),
        })
    }
}
