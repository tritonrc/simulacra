//! Anthropic (Claude) provider implementation.

mod api_types;
mod cache_breakpoints;
mod client;
mod edited_history;
mod endpoint;
mod mid_system;
mod output_cap;
pub(crate) mod policy;
mod stream_error;

pub use cache_breakpoints::cache_breakpoint_before;
pub use client::AnthropicProvider;

#[cfg(test)]
mod edited_history_tests;
#[cfg(test)]
mod endpoint_tests;
#[cfg(test)]
mod forced_tool_tests;
#[cfg(test)]
mod request_hint_tests;
#[cfg(test)]
mod upstream_text_tests;
