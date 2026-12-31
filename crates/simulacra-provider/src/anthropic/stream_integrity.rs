//! Validate opted-in Messages streams before the compatibility decoder
//! can substitute defaults for a missing index, argument or counter.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use simulacra_types::ProviderError;

#[derive(Default)]
pub(super) struct StreamIntegrity {
    // Remember closed indices too. An index identifies one block for the
    // entire message, even after the decoder has consumed its contents.
    blocks: BTreeMap<u64, Block>,
    tool_ids: BTreeSet<String>,
    saw_input: bool,
    saw_delta_output: bool,
}

enum Block {
    Tool { has_input: bool },
    TextOrThinking,
    Extension,
    Closed,
}

fn invalid_block() -> ProviderError {
    ProviderError::Other("invalid Anthropic stream content block".into())
}

fn invalid_usage() -> ProviderError {
    ProviderError::Other("invalid or incomplete Anthropic stream usage".into())
}

impl StreamIntegrity {
    pub(super) fn start(&mut self, event: &Value) -> Result<(), ProviderError> {
        let index = event["index"].as_u64().ok_or_else(invalid_block)?;
        let block = &event["content_block"];
        let nonblank = |field: &str| {
            block[field]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(invalid_block)
        };
        let kind = nonblank("type")?;
        let state = if kind == "tool_use" {
            let id = nonblank("id")?;
            nonblank("name")?;
            if !self.tool_ids.insert(id.to_owned()) {
                return Err(invalid_block());
            }
            let has_input = match block.get("input") {
                Some(Value::Object(input)) if input.is_empty() => true,
                None => false,
                _ => return Err(invalid_block()),
            };
            Block::Tool { has_input }
        } else if matches!(kind, "text" | "thinking" | "redacted_thinking") {
            Block::TextOrThinking
        } else {
            Block::Extension
        };
        if self.blocks.insert(index, state).is_some() {
            return Err(invalid_block());
        }
        Ok(())
    }

    pub(super) fn delta(&mut self, event: &Value) -> Result<(), ProviderError> {
        let index = event["index"].as_u64().ok_or_else(invalid_block)?;
        let delta = &event["delta"];
        let argument = delta["type"] == "input_json_delta";
        match self.blocks.get_mut(&index) {
            Some(Block::Tool { has_input }) if argument => {
                let fragment = delta["partial_json"].as_str().ok_or_else(invalid_block)?;
                *has_input |= !fragment.is_empty();
                Ok(())
            }
            // Server tools can stream arguments without creating a local call.
            Some(Block::Extension) if argument && delta["partial_json"].is_string() => Ok(()),
            Some(Block::TextOrThinking | Block::Extension)
                if !argument && delta.get("partial_json").is_none() =>
            {
                Ok(())
            }
            _ => Err(invalid_block()),
        }
    }

    pub(super) fn stop(&mut self, event: &Value) -> Result<(), ProviderError> {
        let index = event["index"].as_u64().ok_or_else(invalid_block)?;
        match self.blocks.insert(index, Block::Closed) {
            Some(Block::Tool { has_input: true } | Block::TextOrThinking | Block::Extension) => {
                Ok(())
            }
            _ => Err(invalid_block()),
        }
    }

    // The accumulator retains the actual cumulative counts. Presence is
    // distinct from a valid zero, and an invalid update must never be lost.
    pub(super) fn usage(
        &mut self,
        usage: Option<&Value>,
        initial: bool,
    ) -> Result<(), ProviderError> {
        let Some(usage) = usage else { return Ok(()) };
        let counts = usage.as_object().ok_or_else(invalid_usage)?;
        let reported = |field: &str, nullable: bool| match counts.get(field) {
            None => Ok(false),
            Some(Value::Null) if nullable => Ok(false),
            Some(count) if count.is_u64() => Ok(true),
            _ => Err(invalid_usage()),
        };
        self.saw_input |= reported("input_tokens", !initial)?;
        // Validate the provisional message_start count, but require a delta.
        self.saw_delta_output |= reported("output_tokens", false)? && !initial;
        reported("cache_read_input_tokens", true)?;
        reported("cache_creation_input_tokens", true)?;
        Ok(())
    }

    pub(super) fn require_usage(&self) -> Result<(), ProviderError> {
        if !self.saw_input || !self.saw_delta_output {
            return Err(invalid_usage());
        }
        Ok(())
    }
}
