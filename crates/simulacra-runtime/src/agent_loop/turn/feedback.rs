//! Only the two reserved LLM hook fields affect the loop. Neither hook
//! context is a source of messages or executable calls.

use std::collections::HashMap;

use serde_json::value::RawValue;
use simulacra_types::ToolCallMessage;

use super::*;

const MAX_BYTES: usize = 1024;

// Hook contexts may be opaque S026 edits. For JSON objects, skip unrelated
// values without decoding their contents or imposing a nesting limit on them.
type Fields<'a> = HashMap<String, &'a RawValue>;

fn field<'a>(context: &'a str, key: &str) -> Option<&'a str> {
    serde_json::from_str::<Fields>(context)
        .ok()?
        .remove(key)
        .map(RawValue::get)
}

pub(super) fn insert_hint(messages: &mut Vec<Message>, context: &str) -> Result<(), RuntimeError> {
    let Some(hint) = field(context, "request_hint") else {
        return Ok(());
    };
    let Some(text) = serde_json::from_str::<String>(hint)
        .ok()
        .filter(|s| s.len() <= MAX_BYTES)
    else {
        return Err(RuntimeError::HookError(
            "request_hint must be a string of at most 1024 bytes".into(),
        ));
    };
    if !text.trim().is_empty() {
        let index = messages
            .iter()
            .take_while(|m| m.role == Role::System)
            .count();
        messages.insert(
            index,
            Message {
                role: Role::System,
                content: text,
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            },
        );
    }
    Ok(())
}

pub(super) struct Denial {
    pub hook: String,
    pub reason: String,
}

#[derive(Default)]
pub(super) struct ToolDenials {
    by_id: HashMap<String, Denial>,
    // Defer reporting malformed feedback until the reply is journaled and
    // metered. Continue the chain so a later Kill retains its usual effect.
    invalid: Option<String>,
}

impl ToolDenials {
    pub fn observe(&mut self, hook: &str, context: &str, calls: &[ToolCallMessage]) {
        if self.invalid.is_none()
            && let Err(problem) = self.collect(hook, context, calls)
        {
            self.invalid = Some(format!("hook {hook}: deny_tool_calls {problem}"));
        }
    }

    pub fn validated(&mut self) -> Result<&mut HashMap<String, Denial>, RuntimeError> {
        if let Some(problem) = &self.invalid {
            return Err(RuntimeError::HookError(problem.clone()));
        }
        Ok(&mut self.by_id)
    }

    fn collect(
        &mut self,
        hook: &str,
        context: &str,
        calls: &[ToolCallMessage],
    ) -> Result<(), &'static str> {
        let Some(raw) = field(context, "deny_tool_calls") else {
            return Ok(());
        };
        let entries =
            serde_json::from_str::<Vec<Fields>>(raw).map_err(|_| "must be an array of objects")?;
        for entry in entries {
            let string = |name: &str| {
                entry
                    .get(name)
                    .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
            };
            let id = string("id").ok_or("requires a string id")?;
            let reason = string("reason")
                .filter(|s| !s.trim().is_empty() && s.len() <= MAX_BYTES)
                .ok_or("requires a nonblank reason of at most 1024 bytes")?;
            if calls.iter().filter(|call| call.id == id).count() != 1 {
                return Err("must identify exactly one original call per id");
            }
            self.by_id.entry(id).or_insert_with(|| Denial {
                hook: hook.to_owned(),
                reason,
            });
        }
        Ok(())
    }
}
