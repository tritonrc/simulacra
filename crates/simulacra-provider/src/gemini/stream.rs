//! Gemini sends independent indexed steps. Usage snapshots are cumulative.
//! A terminal interaction may carry the steps again or omit them entirely.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;
use simulacra_types::{ProviderError, ProviderResponse, ProviderStreamEvent};

use super::{
    parse,
    response::{self, Interaction, Step, Usage},
};
use crate::native::{Events, malformed};

#[derive(Default)]
pub(super) struct Stream {
    steps: BTreeMap<u64, Pending>,
    usage: Option<Usage>,
    id: Option<String>,
    model: Option<String>,
}

struct Pending {
    step: Step,
    arguments: Option<String>,
    stopped: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StepDelta {
    Text { text: String },
    TextAnnotationDelta,
    ThoughtSignature { signature: String },
    ThoughtSummary { content: Value },
    ArgumentsDelta { arguments: String },
}

impl Stream {
    pub(super) fn event(
        &mut self,
        mut event: Value,
        sink: &mut Events<'_>,
    ) -> Result<Option<ProviderResponse>, ProviderError> {
        let index = || event["index"].as_u64().ok_or_else(malformed);
        let kind = event.get("event_type").unwrap_or(&event["type"]).as_str();
        if event["type"] == "error" || kind == Some("error") || !event["error"].is_null() {
            return Err(response::diagnostic(event["error"]["code"].as_str()));
        }
        let usage = match kind {
            Some("interaction.created") => event["interaction"].get("usage"),
            Some("interaction.status_update" | "step.stop") => event.get("usage"),
            Some("step.delta") => event["metadata"].get("total_usage"),
            _ => None,
        };
        if let Some(usage) = usage.filter(|value| !value.is_null()) {
            self.usage = Some(parse(usage.clone())?);
        }
        match kind {
            Some("interaction.created") => {
                let created = &event["interaction"];
                if let Some(value) = created.get("id") {
                    let id = response::interaction_id(value).map_err(|_| malformed())?;
                    if self.id.is_some() && self.id != id {
                        return Err(malformed());
                    }
                    self.id = id;
                }
                self.model = created["model"].as_str().map(str::to_owned);
            }
            Some("interaction.status_update") => {}
            Some("step.start") => {
                let index = index()?;
                if self.steps.contains_key(&index) {
                    return Err(malformed());
                }
                let step = parse(event["step"].take())?;
                emit_step(index, &step, false, sink);
                self.steps.insert(
                    index,
                    Pending {
                        step,
                        arguments: None,
                        stopped: false,
                    },
                );
            }
            Some("step.delta") => {
                let index = index()?;
                let pending = self.open(index)?;
                pending.delta(index, parse(event["delta"].take())?, sink)?;
            }
            Some("step.stop") => {
                let index = index()?;
                self.open(index)?.stopped = true;
            }
            Some("interaction.completed") => {
                let interaction = parse(event["interaction"].take())?;
                return std::mem::take(self).finish(interaction, sink).map(Some);
            }
            // Lifecycle extensions carry no output. Unknown step events
            // and payloads must still fail before any tool can be used.
            Some(kind)
                if kind.starts_with("interaction.")
                    && !matches!(
                        kind,
                        "interaction.error" | "interaction.failed" | "interaction.cancelled"
                    )
                    && event.get("step").is_none()
                    && event.get("delta").is_none() => {}
            _ => return Err(malformed()),
        }
        Ok(None)
    }

    fn finish(
        mut self,
        mut interaction: Interaction,
        sink: &mut Events<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        if self.id.is_some() && self.id != interaction.id {
            return Err(malformed());
        }
        interaction.model = interaction.model.or(self.model);
        interaction.usage = interaction.usage.or(self.usage);
        let cutoff = interaction.cutoff();
        if !interaction.complete() && !cutoff {
            // Never emit a failed or refused interaction's terminal output.
            return response::finish(interaction);
        }
        if let Some(steps) = interaction.steps.take() {
            let mut assembled = Vec::with_capacity(steps.len());
            for (index, step) in (0..).zip(steps) {
                if let Some(pending) = self.steps.remove(&index) {
                    assembled.push(pending.finish(index, Some(step), cutoff, sink)?);
                } else {
                    if !cutoff || matches!(step, Step::ModelOutput { .. }) {
                        emit_step(index, &step, true, sink);
                    }
                    assembled.push(step);
                }
            }
            // A cutoff can omit trailing calls interrupted before step.stop.
            // Never fill in their arguments or discard any other step.
            for (expected, (index, pending)) in (assembled.len() as u64..).zip(self.steps) {
                if !cutoff
                    || index != expected
                    || pending.stopped
                    || !matches!(pending.step, Step::FunctionCall { .. })
                {
                    return Err(malformed());
                }
            }
            interaction.steps = Some(assembled);
        } else {
            let mut assembled = Vec::with_capacity(self.steps.len());
            for (index, pending) in self.steps {
                if index != assembled.len() as u64 || (!cutoff && !pending.stopped) {
                    return Err(malformed());
                }
                assembled.push(pending.finish(index, None, cutoff, sink)?);
            }
            interaction.steps = Some(assembled);
        }
        response::finish(interaction)
    }

    fn open(&mut self, index: u64) -> Result<&mut Pending, ProviderError> {
        self.steps
            .get_mut(&index)
            .filter(|step| !step.stopped)
            .ok_or_else(malformed)
    }
}

impl Pending {
    fn delta(
        &mut self,
        index: u64,
        delta: StepDelta,
        sink: &mut Events<'_>,
    ) -> Result<(), ProviderError> {
        match (&mut self.step, delta) {
            (Step::ModelOutput { content }, StepDelta::Text { text }) => {
                content.push_str(&text);
                sink.emit(ProviderStreamEvent::TextDelta { text });
            }
            (Step::ModelOutput { .. }, StepDelta::TextAnnotationDelta) => {}
            (
                Step::Thought {
                    signature: dest, ..
                },
                StepDelta::ThoughtSignature { signature },
            ) => {
                merge_signature(dest, signature)?;
            }
            (Step::Thought { summary, .. }, StepDelta::ThoughtSummary { content }) => {
                summary.push(content);
            }
            (Step::FunctionCall { .. }, StepDelta::ArgumentsDelta { arguments })
                if arguments.is_empty() => {}
            (
                Step::FunctionCall {
                    arguments: start, ..
                },
                StepDelta::ArgumentsDelta { arguments },
            ) if awaiting_args(start) => {
                self.arguments.get_or_insert_default().push_str(&arguments);
                emit_args(index, arguments, sink);
            }
            _ => return Err(malformed()),
        }
        Ok(())
    }

    fn finish(
        mut self,
        index: u64,
        terminal: Option<Step>,
        cutoff: bool,
        sink: &mut Events<'_>,
    ) -> Result<Step, ProviderError> {
        let Step::FunctionCall {
            id,
            name,
            arguments,
        } = &mut self.step
        else {
            return match (self.step, terminal) {
                (step, None) => Ok(step),
                (Step::ModelOutput { content: seen }, Some(Step::ModelOutput { content })) => {
                    let suffix = content.strip_prefix(&seen).ok_or_else(malformed)?;
                    if !suffix.is_empty() {
                        sink.emit(ProviderStreamEvent::TextDelta {
                            text: suffix.to_owned(),
                        });
                    }
                    Ok(Step::ModelOutput { content })
                }
                (
                    Step::Thought {
                        mut signature,
                        summary,
                    },
                    Some(Step::Thought {
                        signature: final_signature,
                        summary: final_summary,
                    }),
                ) => {
                    if let Some(value) = final_signature {
                        merge_signature(&mut signature, value)?;
                    }
                    Ok(Step::Thought {
                        signature,
                        summary: if final_summary.is_empty() {
                            summary
                        } else {
                            final_summary
                        },
                    })
                }
                _ => Err(malformed()),
            };
        };
        let expected = match terminal.as_ref() {
            Some(Step::FunctionCall {
                id: last_id,
                name: last_name,
                arguments: value,
            }) if last_id == id && last_name == name => value.as_ref(),
            Some(_) => return Err(malformed()),
            None => None,
        };
        // A cutoff can interrupt the JSON at any byte. Check the call's
        // identity above, but never synthesize any remaining arguments.
        if cutoff {
            return Ok(self.step);
        }
        if terminal.is_some() && !expected.is_some_and(Value::is_object) {
            return Err(malformed());
        }

        // A start can carry a complete object, or an empty placeholder
        // followed by argument fragments. Never emit both.
        if let Some(raw) = self.arguments {
            *arguments = Some(match serde_json::from_str(&raw) {
                Ok(value) => value,
                Err(err) if err.is_eof() => {
                    // A final snapshot can fill a missing suffix, never
                    // override an observed call with a different one.
                    let complete = expected.ok_or_else(malformed)?;
                    let full = complete.to_string();
                    let rest = full.strip_prefix(&raw).ok_or_else(malformed)?;
                    emit_args(index, rest.to_owned(), sink);
                    complete.clone()
                }
                Err(_) => return Err(malformed()),
            });
        } else if awaiting_args(arguments) {
            if !self.stopped || arguments.is_none() {
                *arguments = expected.cloned();
            }
            if let Some(value) = arguments.as_ref().filter(|v| v.is_object()) {
                emit_args(index, value.to_string(), sink);
            }
        }
        if expected.is_some() && expected != arguments.as_ref() {
            return Err(malformed());
        }
        Ok(self.step)
    }
}

fn merge_signature(slot: &mut Option<String>, signature: String) -> Result<(), ProviderError> {
    if slot.as_ref().is_some_and(|prev| prev != &signature) {
        return Err(malformed());
    }
    *slot = Some(signature);
    Ok(())
}

fn emit_step(index: u64, step: &Step, terminal: bool, sink: &mut Events<'_>) {
    match step {
        Step::ModelOutput { content } if !content.is_empty() => {
            sink.emit(ProviderStreamEvent::TextDelta {
                text: content.clone(),
            });
        }
        Step::FunctionCall {
            id,
            name,
            arguments,
        } => {
            // An empty object on start can be a placeholder for fragments.
            let complete = arguments.as_ref().filter(|v| {
                v.as_object()
                    .is_some_and(|args| terminal || !args.is_empty())
            });
            sink.emit(ProviderStreamEvent::ToolCallDelta {
                index,
                tool_call_id: Some(id.clone()),
                name: Some(name.clone()),
                arguments_delta: complete.map(Value::to_string).unwrap_or_default(),
            });
        }
        _ => {}
    }
}

fn awaiting_args(start: &Option<Value>) -> bool {
    start
        .as_ref()
        .is_none_or(|v| v.as_object().is_some_and(|args| args.is_empty()))
}

fn emit_args(index: u64, arguments_delta: String, sink: &mut Events<'_>) {
    sink.emit(ProviderStreamEvent::ToolCallDelta {
        index,
        tool_call_id: None,
        name: None,
        arguments_delta,
    });
}
