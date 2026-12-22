//! Simulacra provider crate.
//!
//! Adapters that implement the `Provider` trait from simulacra-types
//! for concrete LLM backends.

pub use simulacra_types::{
    FinishReason, Message, Provider, ProviderError, ProviderResponse, ResourceBudget, TokenUsage,
    ToolDefinition,
};

#[cfg(any(feature = "anthropic", feature = "openai"))]
mod transport;

#[cfg(any(feature = "anthropic", feature = "openai"))]
mod finish_reason;

#[cfg(any(feature = "anthropic", feature = "openai"))]
mod request_hints;
mod tool_pairs;

#[cfg(feature = "anthropic")]
mod anthropic;

#[cfg(feature = "anthropic")]
pub use anthropic::{AnthropicProvider, cache_breakpoint_before};

#[cfg(feature = "openai")]
mod openai;

#[cfg(feature = "openai")]
pub use openai::{AuthStyle, OpenAiConfig, OpenAiProvider, OutputCapField};
