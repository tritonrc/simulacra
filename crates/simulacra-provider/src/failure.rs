//! Failure categories for hosts that surface model errors to users.

use chrono::NaiveDateTime;

use crate::ProviderError;

/// A safe, actionable explanation without upstream error details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProviderFailure {
    #[error("Authentication failed. Check the configured provider key.")]
    Auth,
    #[error("The request or tool call was invalid. Check the inputs and tool definitions.")]
    BadRequest,
    #[error("The run budget is exhausted. Check the configured limits.")]
    Budget,
    #[error("The provider is overloaded. Try again later.")]
    Overloaded,
    #[error("The provider is throttling requests. Wait before trying again.")]
    RateLimit { retry_after_ms: Option<u64> },
    #[error("The provider is unavailable. Try again later.")]
    Server,
    #[error("Communication with the provider failed. Check the connection.")]
    Transport,
    #[error("The provider account reached its usage limit. Check the account quota.")]
    UsageLimit {
        /// Time in UTC when access resumes, if the provider specified one.
        resumes_at: Option<NaiveDateTime>,
    },
    #[error("The provider call failed. Check the provider configuration.")]
    Other,
}

/// Interpret a provider error for display. Use `ProviderError::is_retryable`
/// on the original error to decide whether to retry.
pub fn provider_failure(error: &ProviderError) -> ProviderFailure {
    use ProviderFailure as Failure;

    match error {
        ProviderError::AuthError(_) => Failure::Auth,
        ProviderError::BadRequest(message) => bad_request(message),
        ProviderError::MalformedToolInput { .. } => Failure::BadRequest,
        ProviderError::BudgetExhausted(_) => Failure::Budget,
        ProviderError::Overloaded(_) => Failure::Overloaded,
        ProviderError::RateLimit { retry_after_ms } => Failure::RateLimit {
            retry_after_ms: *retry_after_ms,
        },
        ProviderError::UsageLimit => Failure::UsageLimit { resumes_at: None },
        ProviderError::ServerError(_) => Failure::Server,
        ProviderError::Transport(_) => Failure::Transport,
        // These read sites may have received a billed response already.
        // Leave the underlying Other non-retryable.
        ProviderError::Other(message)
            if message.starts_with("failed to read response body: ")
                || message.starts_with("failed to read response chunk: ") =>
        {
            Failure::Transport
        }
        ProviderError::UnofferedTool { .. } | ProviderError::Other(_) => Failure::Other,
    }
}

// Anthropic returns an invalid_request_error for both request errors and
// account limits. Only its literal opening sentence distinguishes the latter.
fn bad_request(message: &str) -> ProviderFailure {
    let Some(rest) = message
        .strip_prefix("You have reached your specified workspace API usage limits.")
        .or_else(|| message.strip_prefix("You have reached your specified API usage limits."))
    else {
        return ProviderFailure::BadRequest;
    };
    ProviderFailure::UsageLimit {
        resumes_at: rest
            .strip_prefix(" You will regain access on ")
            .and_then(reset_time),
    }
}

fn reset_time(text: &str) -> Option<NaiveDateTime> {
    // Chrono alone accepts single-digit fields and flexible whitespace.
    // The length also rules out signed years that would round-trip.
    const FORMAT: &str = "%Y-%m-%d at %H:%M UTC.";
    if text.len() != "YYYY-MM-DD at HH:MM UTC.".len() {
        return None;
    }
    let time = NaiveDateTime::parse_from_str(text, FORMAT).ok()?;
    (time.format(FORMAT).to_string() == text).then_some(time)
}
