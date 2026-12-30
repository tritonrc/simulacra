//! Install both collectors before the first provider call (the instruments are
//! cached for the life of this binary). Capture is scoped to the call under test
//! on a current-thread Tokio runtime.

use std::{
    cell::RefCell,
    io,
    sync::{Arc, Once},
};

use opentelemetry::{InstrumentationScope, KeyValue, metrics::*};
use tracing_subscriber::{fmt::format::FmtSpan, util::SubscriberInitExt};

#[derive(Default)]
pub struct Capture {
    logs: Vec<u8>,
    metrics: Vec<(String, f64, Vec<KeyValue>)>,
}

thread_local! {
    static CURRENT: RefCell<Option<Capture>> = RefCell::default();
}

pub fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        install_meter();
        subscriber().init();
    });
}

pub fn install_meter() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| opentelemetry::global::set_meter_provider(TestMeter));
}

pub fn subscriber() -> impl tracing::Subscriber + Send + Sync {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_span_events(FmtSpan::CLOSE)
        .with_writer(|| Writer)
        .with_env_filter("info,simulacra_provider=trace")
        .finish()
}

pub async fn capture<F: Future>(call: F) -> (F::Output, Capture) {
    struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.take();
        }
    }

    CURRENT.with_borrow_mut(|current| {
        assert!(current.is_none(), "captures cannot overlap on one thread");
        *current = Some(Capture::default());
    });
    let _reset = Reset;
    let output = call.await;
    (output, CURRENT.take().unwrap())
}

struct Writer;

impl io::Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CURRENT.with_borrow_mut(|current| {
            if let Some(capture) = current {
                capture.logs.extend_from_slice(bytes);
            }
        });
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Recorder<T>(String, fn(T) -> f64);

impl<T> SyncInstrument<T> for Recorder<T> {
    fn measure(&self, value: T, attrs: &[KeyValue]) {
        CURRENT.with_borrow_mut(|current| {
            if let Some(capture) = current {
                capture
                    .metrics
                    .push((self.0.clone(), self.1(value), attrs.to_vec()));
            }
        });
    }
}

struct TestMeter;

impl InstrumentProvider for TestMeter {
    fn u64_histogram(&self, builder: HistogramBuilder<'_, Histogram<u64>>) -> Histogram<u64> {
        Histogram::new(Arc::new(Recorder(builder.name.into_owned(), |value| {
            value as f64
        })))
    }

    fn f64_histogram(&self, builder: HistogramBuilder<'_, Histogram<f64>>) -> Histogram<f64> {
        Histogram::new(Arc::new(Recorder(builder.name.into_owned(), |value| value)))
    }
}

impl MeterProvider for TestMeter {
    fn meter_with_scope(&self, _: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(Self))
    }
}

impl Capture {
    pub fn logs(&self) -> &str {
        std::str::from_utf8(&self.logs).unwrap()
    }

    pub fn chat_span(&self, model: &str) -> &str {
        self.logs()
            .lines()
            .find(|line| line.contains("close") && line.contains(&format!("chat {model}")))
            .expect("chat span attributed to the requested model")
    }

    pub fn measurements(&self, name: &str) -> impl Iterator<Item = (f64, &[KeyValue])> {
        self.metrics
            .iter()
            .filter_map(move |(metric, value, attrs)| {
                (metric == name).then_some((*value, attrs.as_slice()))
            })
    }

    pub fn assert_response_metadata_private(&self, markers: &[&str], mode: &str) {
        for forbidden in ["gen_ai.response.id", "gen_ai.response.model"]
            .into_iter()
            .chain(markers.iter().copied())
        {
            assert!(
                !self.logs().contains(forbidden),
                "{mode}: forbidden response metadata in a span or event: {forbidden}"
            );
            for (name, _, attrs) in &self.metrics {
                assert!(
                    !name.contains(forbidden)
                        && attrs.iter().all(|attr| {
                            !attr.key.as_str().contains(forbidden)
                                && !attr.value.as_str().contains(forbidden)
                        }),
                    "{mode}: forbidden response metadata in metric {name}: {forbidden}"
                );
            }
        }
    }

    pub fn assert_usage(
        &self,
        provider: &str,
        model: &str,
        [input, output, cached]: [u64; 3],
        finish: &str,
    ) {
        let span = self.chat_span(model);
        let field = |name| {
            span.split_ascii_whitespace()
                .filter_map(|word| word.trim_end_matches(['}', ':']).split_once('='))
                .find_map(|(key, value)| (key == name).then_some(value.trim_matches('"')))
        };
        for (name, expected) in [
            ("gen_ai.operation.name", "chat"),
            ("gen_ai.provider.name", provider),
            ("gen_ai.request.model", model),
            ("gen_ai.usage.input_tokens", &input.to_string()),
            ("gen_ai.usage.output_tokens", &output.to_string()),
        ] {
            assert_eq!(field(name), Some(expected), "{span}");
        }
        let reasons = field("gen_ai.response.finish_reasons").expect("chat finish reasons");
        assert!(
            reasons == format!(r#"["{finish}"]"#) || reasons == format!(r#"[\"{finish}\"]"#),
            "{span}"
        );

        for (name, value, token_type) in [
            ("gen_ai.client.operation.duration", None, None),
            (
                "gen_ai.client.token.usage",
                Some(input as f64),
                Some("input"),
            ),
            (
                "gen_ai.client.token.usage",
                Some(output as f64),
                Some("output"),
            ),
            (
                "simulacra.context.cache.read_tokens",
                Some(cached as f64),
                None,
            ),
            ("simulacra.context.cache.write_tokens", Some(0.0), None),
            (
                "simulacra.context.cache.hit_ratio",
                Some(cached as f64 / input as f64),
                None,
            ),
        ] {
            let count = if token_type.is_some() { 2 } else { 1 };
            assert_eq!(
                self.measurements(name).count(),
                count,
                "{provider} {model} {name}"
            );
            assert!(
                self.measurements(name).any(|(recorded, attrs)| {
                    let has = |key: &str, value: &str| {
                        attrs
                            .iter()
                            .any(|attr| attr.key.as_str() == key && attr.value.as_str() == value)
                    };
                    recorded.is_finite()
                        && recorded >= 0.0
                        && value.is_none_or(|expected| recorded == expected)
                        && has("gen_ai.request.model", model)
                        && has("gen_ai.provider.name", provider)
                        && (name.starts_with("simulacra.") || has("gen_ai.operation.name", "chat"))
                        && token_type.is_none_or(|kind| has("gen_ai.token.type", kind))
                }),
                "missing {provider} {model} {name} {token_type:?}"
            );
        }
    }
}
