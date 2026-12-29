//! Simulacra provider crate.
//!
//! Adapters that implement the `Provider` trait from simulacra-types
//! for concrete LLM backends.

mod failure;
pub use failure::{ProviderFailure, provider_failure};

pub use simulacra_types::{
    FinishReason, Message, Provider, ProviderError, ProviderProfile, ProviderResponse,
    ResourceBudget, TokenUsage, ToolDefinition,
};

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
mod files;
#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
pub use files::{ProviderFileError, ProviderFileStore};

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
mod resolved;
#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
pub use resolved::{ModelError, ModelRef, ResolvedModel};

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
mod transport;

#[cfg(any(feature = "anthropic", feature = "openai"))]
mod finish_reason;

#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
mod request_hints;
#[cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]
mod tool_pairs;

#[cfg(feature = "anthropic")]
mod anthropic;

#[cfg(feature = "anthropic")]
pub use anthropic::{AnthropicProvider, cache_breakpoint_before};

#[cfg(feature = "openai")]
mod openai;

#[cfg(feature = "openai")]
pub use openai::{AuthStyle, OpenAiConfig, OpenAiProvider, OutputCapField};

#[cfg(feature = "gemini")]
mod gemini;
#[cfg(any(feature = "openai", feature = "gemini"))]
mod meters;
#[cfg(any(feature = "openai", feature = "gemini"))]
mod native;
#[cfg(feature = "openai")]
mod responses;
