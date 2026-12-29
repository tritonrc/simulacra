use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use tracing::{
    Subscriber,
    field::{Field, Visit},
    instrument::WithSubscriber,
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{
    EnvFilter, Layer,
    fmt::{
        format::FmtSpan,
        writer::{MakeWriter, MutexGuardWriter},
    },
    layer::{Context, SubscriberExt},
    registry::LookupSpan,
};

use super::native_telemetry::{self, Capture};

pub(super) const INPUT: &str = "gen_ai.usage.input_tokens";
pub(super) const OUTPUT: &str = "gen_ai.usage.output_tokens";

#[derive(Default)]
pub(super) struct SpanUsage {
    pub(super) input: Vec<u64>,
    pub(super) output: Vec<u64>,
}

impl Visit for SpanUsage {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            INPUT => self.input.push(value),
            OUTPUT => self.output.push(value),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

struct UsageLayer(Arc<Mutex<SpanUsage>>);

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for UsageLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
        if attrs.metadata().name() == "chat" {
            attrs.record(&mut *self.0.lock().unwrap());
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if ctx.span(id).is_some_and(|span| span.name() == "chat") {
            values.record(&mut *self.0.lock().unwrap());
        }
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = MutexGuardWriter<'a, Vec<u8>>;

    fn make_writer(&'a self) -> Self::Writer {
        self.0.make_writer()
    }
}

pub(super) struct RejectionTelemetry {
    pub(super) logs: String,
    pub(super) usage: SpanUsage,
    pub(super) metrics: Capture,
}

impl RejectionTelemetry {
    pub(super) fn chat_span(&self, model: &str) -> &str {
        self.logs
            .lines()
            .find(|line| line.contains("close") && line.contains(&format!("chat {model}")))
            .expect("closed chat span for the requested model")
    }
}

pub(super) async fn capture<T>(call: impl Future<Output = T>) -> (T, RejectionTelemetry) {
    let usage = Arc::new(Mutex::new(SpanUsage::default()));
    let logs = Arc::new(Mutex::new(Vec::new()));
    // Keep the existing histogram recorder and capture span field types before formatting.
    let subscriber = tracing_subscriber::registry()
        .with(EnvFilter::new("info,simulacra_provider=trace"))
        .with(UsageLayer(Arc::clone(&usage)))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_span_events(FmtSpan::CLOSE)
                .with_writer(LogWriter(Arc::clone(&logs))),
        );
    let (reply, metrics) = native_telemetry::capture(call.with_subscriber(subscriber)).await;
    let usage = std::mem::take(&mut *usage.lock().unwrap());
    let logs = String::from_utf8(std::mem::take(&mut *logs.lock().unwrap())).unwrap();
    (
        reply,
        RejectionTelemetry {
            logs,
            usage,
            metrics,
        },
    )
}
