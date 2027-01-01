use std::time::Instant;

use opentelemetry::KeyValue;
use tracing::{Span, field::Empty};

use crate::{ProviderError, meters::ChatMeters};

pub(super) fn span(provider: &'static str, model: &str) -> Span {
    tracing::info_span!(
        "chat",
        "otel.name" = format!("chat {model}").as_str(),
        "gen_ai.operation.name" = "chat",
        "gen_ai.request.model" = model,
        "gen_ai.provider.name" = provider,
        "gen_ai.usage.input_tokens" = Empty,
        "gen_ai.usage.output_tokens" = Empty,
        "gen_ai.response.finish_reasons" = Empty,
        "server.address" = Empty,
        "server.port" = Empty,
        "error.type" = Empty,
        // A span's fields are fixed here, even those only one wire records.
        "openai.response.cyber_access_program" = Empty,
    )
}

pub(super) fn record(
    provider: &'static str,
    model: &str,
    started: Option<Instant>,
    result: &super::Reply,
) {
    let duration = started.map(|start| start.elapsed());
    let mut attrs = vec![
        KeyValue::new("gen_ai.operation.name", "chat"),
        KeyValue::new("gen_ai.request.model", model.to_owned()),
        KeyValue::new("gen_ai.provider.name", provider),
    ];
    if let Err(err) = result {
        let error_type = match err {
            ProviderError::RateLimit { .. } => "rate_limit",
            ProviderError::UsageLimit => "usage_limit",
            ProviderError::AuthError(_) => "auth",
            ProviderError::BadRequest(_) => "bad_request",
            ProviderError::ServerError(_) => "server_error",
            ProviderError::Overloaded(_) => "overloaded",
            ProviderError::Transport(_) => "transport",
            ProviderError::BudgetExhausted(_) => "budget_exhausted",
            ProviderError::MalformedToolInput { .. } => "malformed_tool_input",
            ProviderError::UnofferedTool { .. } | ProviderError::Other(_) => "other",
        };
        Span::current().record("error.type", error_type);
        if err.is_retryable() {
            tracing::warn!(error_type, "provider error: retryable");
        } else {
            tracing::error!(error_type, "provider error: non-retryable");
        }
        attrs.push(KeyValue::new("error.type", error_type));
    }
    let Some(duration) = duration else { return };
    let meters = ChatMeters::get();
    meters
        .duration_histogram
        .record(duration.as_secs_f64() * 1000.0, &attrs);
    let usage = match result {
        Ok(reply) => Some(&reply.token_usage),
        Err(error) => error.rejected_usage(),
    };
    let Some(usage) = usage else { return };
    let (input, output) = (usage.input_tokens, usage.output_tokens);
    let span = Span::current();
    span.record("gen_ai.usage.input_tokens", input);
    span.record("gen_ai.usage.output_tokens", output);
    for (kind, tokens) in [("input", input), ("output", output)] {
        attrs.push(KeyValue::new("gen_ai.token.type", kind));
        meters.token_usage_histogram.record(tokens, &attrs);
        attrs.pop();
    }

    let Ok(reply) = result else { return };
    // The response ID and returned model can echo secrets. Only the caller receives them.
    if let Ok(reasons) = serde_json::to_string(&[reply.finish_reason.telemetry_label()]) {
        span.record("gen_ai.response.finish_reasons", reasons.as_str());
    }
    tracing::info!(
        gen_ai.usage.input_tokens = input,
        gen_ai.usage.output_tokens = output,
        gen_ai.client.operation.duration = duration.as_secs_f64(),
        "token usage"
    );
    for tool in &reply.message.tool_calls {
        tracing::info!(
            simulacra.tool.calls = 1u64,
            tool_name = tool.name.as_str(),
            source = "builtin",
            "tool call"
        );
    }
    meters.record_cache_usage(&reply.token_usage, model, provider);
}
