//! Asking the `stop` hooks before a reply with no tool call ends the run.

use simulacra_hooks::{HookError, Operation, Verdict};

use super::*;

impl AgentLoop {
    /// `Some(reason)` when a hook denied the stop: the denial is journaled and
    /// counted, and the caller keeps the run going.
    pub(super) fn ask_stop_hooks(
        &mut self,
        reply: &simulacra_types::ProviderResponse,
    ) -> Result<Option<String>, RuntimeError> {
        let Some(pipeline) = self.pipeline.clone() else {
            return Ok(None);
        };
        let context = serde_json::json!({
            "agent_id": &self.config.agent_id.0,
            "content": &reply.message.content,
            "finish_reason": &reply.finish_reason,
            "denials": self.stop_denials,
        })
        .to_string();
        let (hook, reason) = match pipeline.run_before_attributed(Operation::Stop, &context) {
            Ok((Verdict::Continue(_), ..)) => {
                if let Some(recorded) = self.recorded_stop_verdict() {
                    return Err(RuntimeError::Journal(
                        simulacra_types::JournalError::Storage(format!(
                            "replay divergence: the stop chain let through a stop the record shows as {recorded}"
                        )),
                    ));
                }
                self.stop_denials = 0;
                return Ok(None);
            }
            Ok((Verdict::Deny(reason), _, Some(hook))) => {
                tracing::info!(
                    simulacra.agent.id = %self.config.agent_id.0,
                    simulacra.hook.name = %hook,
                    reason = %reason,
                    "hook denied stop"
                );
                let denial = JournalEntryKind::HookDenial {
                    hook_name: hook,
                    operation: "stop".into(),
                    reason: reason.clone(),
                };
                self.journal_entry(denial.clone())?;
                self.consume_replay_entry(&denial)?;
                self.stop_denials = self.stop_denials.saturating_add(1);
                return Ok(Some(reason));
            }
            Ok((Verdict::Kill(reason), _, Some(hook)))
            | Err(HookError::Killed { hook, reason }) => (hook, reason),
            Ok((_, _, None)) => {
                return Err(RuntimeError::HookError(
                    "stop hook verdict without hook attribution".into(),
                ));
            }
            Err(e) => return Err(RuntimeError::HookError(e.to_string())),
        };
        self.journal_entry(JournalEntryKind::HookKill {
            hook_name: hook.clone(),
            operation: "stop".into(),
            reason: reason.clone(),
        })?;
        Err(RuntimeError::HookKill { hook, reason })
    }

    /// The record's next entry, when it is a `stop` chain's denial or kill.
    fn recorded_stop_verdict(&self) -> Option<&'static str> {
        match self.replay.as_ref()?.peek()? {
            JournalEntryKind::HookDenial { operation, .. } if operation == "stop" => {
                Some("HookDenial")
            }
            JournalEntryKind::HookKill { operation, .. } if operation == "stop" => Some("HookKill"),
            _ => None,
        }
    }
}
