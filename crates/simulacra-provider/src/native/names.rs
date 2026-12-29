//! One reversible name mapping per request. History needs a wire name even
//! after a tool has been removed, but never gives that tool a reverse entry.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
};

use simulacra_types::{
    Message, ProviderError, ProviderResponse, ProviderStreamEvent, ProviderStreamSink,
    ToolDefinition,
};

pub(crate) struct ToolNames {
    aliases: HashMap<String, String>,
    offered: HashMap<String, String>,
}

impl ToolNames {
    pub(super) fn new(
        messages: &[Message],
        tools: &[ToolDefinition],
        forced: Option<&str>,
    ) -> Result<Self, ProviderError> {
        let registered: BTreeSet<_> = tools.iter().map(|t| t.name.as_str()).collect();
        if registered.len() != tools.len() || forced.is_some_and(|name| !registered.contains(name))
        {
            return Err(ProviderError::BadRequest(
                "provide unique function names and force only a declared function".into(),
            ));
        }
        let mut names = registered.clone();
        names.extend(
            messages
                .iter()
                .flat_map(|m| m.tool_calls.iter().map(|c| c.name.as_str())),
        );

        let mut aliases = HashMap::new();
        let mut reserved = HashMap::new();
        // Reserve all portable names before assigning aliases. Sorting the
        // rest makes collision resolution independent of registration order.
        for &name in &names {
            if portable(name) {
                reserved.insert(name.to_owned(), name.to_owned());
            }
        }
        for name in names {
            if !portable(name) {
                let alias = alias(name, &reserved);
                reserved.insert(alias.clone(), name.to_owned());
                aliases.insert(name.to_owned(), alias);
            }
        }
        // History reserves names on the wire but cannot offer a tool.
        reserved.retain(|_, host| registered.contains(host.as_str()));
        Ok(Self {
            aliases,
            offered: reserved,
        })
    }

    pub(crate) fn wire<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }

    pub(super) fn encode_history(&self, messages: &mut [Message]) {
        for call in messages.iter_mut().flat_map(|m| &mut m.tool_calls) {
            if let Some(alias) = self.aliases.get(&call.name) {
                call.name.clone_from(alias);
            }
        }
    }

    pub(super) fn restore(&self, mut reply: ProviderResponse) -> super::Reply {
        for call in &mut reply.message.tool_calls {
            let Some(name) = self.offered.get(&call.name) else {
                return Err(ProviderError::UnofferedTool {
                    usage: reply.token_usage,
                });
            };
            call.name.clone_from(name);
        }
        Ok(reply)
    }

    pub(super) fn events<'a>(&'a self, sink: &'a dyn ProviderStreamSink) -> Events<'a> {
        Events {
            sink,
            names: self,
            known: HashSet::new(),
        }
    }
}

fn portable(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

// Keep a recognizable stem even for long connector names. The hash reduces
// churn as tools come and go. Explicit reservation, not the hash, guarantees
// uniqueness. No alias is persisted or decoded outside this request.
fn alias(name: &str, reserved: &HashMap<String, String>) -> String {
    let stem: String = name
        .chars()
        .take(46)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let mut suffix = hasher.finish();
    loop {
        let candidate = format!("_{stem}_{suffix:016x}");
        if !reserved.contains_key(&candidate) {
            return candidate;
        }
        suffix = suffix.wrapping_add(1);
    }
}

/// The wire decoder retains its own names for terminal consistency checks.
/// Only deltas for offered tools cross the host boundary, including later
/// argument fragments carrying just the stream index.
pub(crate) struct Events<'a> {
    sink: &'a dyn ProviderStreamSink,
    names: &'a ToolNames,
    known: HashSet<u64>,
}

impl Events<'_> {
    pub(crate) fn emit(&mut self, mut event: ProviderStreamEvent) {
        if let ProviderStreamEvent::ToolCallDelta { index, name, .. } = &mut event {
            if let Some(name) = name {
                let Some(host) = self.names.offered.get(name) else {
                    self.known.remove(index);
                    return;
                };
                name.clone_from(host);
                self.known.insert(*index);
            } else if !self.known.contains(index) {
                return;
            }
        }
        self.sink.emit(event);
    }
}
