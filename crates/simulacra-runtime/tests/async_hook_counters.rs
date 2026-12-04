//! Isolated because the hook pipeline binds its instruments on first use.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::Duration;

use opentelemetry::global;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use tokio::sync::oneshot;

const INVOCATIONS: &str = "simulacra.hooks.invocations";
const DENIALS: &str = "simulacra.hooks.denials";
const TIMEOUTS: &str = "simulacra.hooks.timeouts";

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    value: u64,
    labels: BTreeMap<String, String>,
}

// Same in-memory PeriodicReader and explicit flush as compaction_drop_counter.
#[derive(Clone, Default)]
struct CounterCapture(Arc<Mutex<BTreeMap<String, Vec<Point>>>>);

impl PushMetricExporter for CounterCapture {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let mut counters = BTreeMap::<String, Vec<Point>>::new();
        for scope in metrics.scope_metrics() {
            for metric in scope.metrics() {
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                    let points = counters.entry(metric.name().to_owned()).or_default();
                    points.extend(sum.data_points().map(|point| {
                        Point {
                            value: point.value(),
                            labels: point
                                .attributes()
                                .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                                .collect(),
                        }
                    }));
                }
            }
        }
        for points in counters.values_mut() {
            points.sort();
        }
        *self.0.lock().unwrap() = counters;
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

/// The gate a hook waits on, and what it answers once released.
type GatedAnswer = (oneshot::Receiver<()>, Result<Verdict, HookError>);

struct GatedHook {
    name: &'static str,
    answer: Mutex<Option<GatedAnswer>>,
}

impl HookModule for GatedHook {
    fn name(&self) -> &str {
        self.name
    }

    fn invoke(&self, _phase: Phase, _op: Operation, _context: &str) -> Result<Verdict, HookError> {
        panic!("the async chain must call invoke_async");
    }

    fn invoke_async<'a>(
        &'a self,
        _phase: Phase,
        _op: Operation,
        _context: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Verdict, HookError>> + Send + 'a>> {
        Box::pin(async move {
            let (release, answer) = self.answer.lock().unwrap().take().unwrap();
            release.await.unwrap();
            answer
        })
    }
}

fn pipeline(
    name: &'static str,
    answer: Result<Verdict, HookError>,
) -> (HookPipeline, oneshot::Sender<()>) {
    let (release, wait) = oneshot::channel();
    let mut pipeline = HookPipeline::new();
    pipeline.add(
        Operation::ToolCall,
        Arc::new(GatedHook {
            name,
            answer: Mutex::new(Some((wait, answer))),
        }),
    );
    (pipeline, release)
}

fn point(hook: &str, phase: &str) -> Point {
    Point {
        value: 1,
        labels: [("hook", hook), ("operation", "tool_call"), ("phase", phase)]
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect(),
    }
}

#[tokio::test]
async fn async_hooks_count_once_with_phase_operation_and_distinct_timeout_attribution() {
    let capture = CounterCapture::default();
    let reader = PeriodicReader::builder(capture.clone())
        .with_interval(Duration::from_secs(3600))
        .build();
    let provider = SdkMeterProvider::builder().with_reader(reader).build();
    global::set_meter_provider(provider.clone());

    for (name, answer, reason) in [
        ("deny-policy", Ok(Verdict::Deny("denied".into())), "denied"),
        (
            "timeout-policy",
            Err(HookError::Timeout {
                hook: "backend-wait".into(),
                timeout_ms: 37,
            }),
            "hook timeout after 37ms (fail closed)",
        ),
    ] {
        let (pipeline, release) = pipeline(name, answer);
        let mut chain = Box::pin(pipeline.run_before_async_attributed(Operation::ToolCall, "args"));
        assert!(
            chain
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        release.send(()).unwrap();

        assert_eq!(
            chain.await.unwrap(),
            (
                Verdict::Deny(reason.into()),
                "args".into(),
                Some(name.into())
            )
        );
    }

    let (pipeline, release) = pipeline("after-observer", Ok(Verdict::Continue(None)));
    let mut chain = Box::pin(pipeline.run_after_async(Operation::ToolCall, "result"));
    assert!(
        chain
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    release.send(()).unwrap();
    assert_eq!(
        chain.await.unwrap(),
        (Verdict::Continue(None), "result".into())
    );

    provider.force_flush().unwrap();
    let counters = capture.0.lock().unwrap();
    assert_eq!(
        counters[INVOCATIONS],
        [
            point("after-observer", "after"),
            point("deny-policy", "before"),
            point("timeout-policy", "before"),
        ]
    );
    assert_eq!(
        counters[DENIALS],
        [
            point("deny-policy", "before"),
            point("timeout-policy", "before")
        ]
    );
    assert_eq!(counters[TIMEOUTS], [point("backend-wait", "before")]);
}
