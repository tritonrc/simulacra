use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use tokio::sync::oneshot;

#[derive(Default)]
struct SyncHook {
    calls: Mutex<Vec<(Phase, Operation, String)>>,
    timeout_ms: Option<u64>,
}

impl HookModule for SyncHook {
    fn name(&self) -> &str {
        "sync"
    }

    fn invoke(&self, phase: Phase, op: Operation, context: &str) -> Result<Verdict, HookError> {
        self.calls.lock().unwrap().push((phase, op, context.into()));
        match self.timeout_ms {
            Some(timeout_ms) => Err(HookError::Timeout {
                hook: "backend".into(),
                timeout_ms,
            }),
            None => Ok(Verdict::Continue(Some(format!("{phase}/{op}/{context}")))),
        }
    }
}

#[test]
fn default_async_invoke_is_ready_and_delegates_to_sync_once() {
    let input = (Phase::Before, Operation::ToolCall, "context");
    let expected = SyncHook::default()
        .invoke(input.0, input.1, input.2)
        .unwrap();
    let hook = SyncHook::default();
    let mut call = hook.invoke_async(input.0, input.1, input.2);
    let Poll::Ready(actual) = call.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("default async invocation must be ready");
    };

    assert_eq!(actual.unwrap(), expected);
    assert_eq!(
        *hook.calls.lock().unwrap(),
        [(input.0, input.1, input.2.into())]
    );
}

#[test]
fn default_async_invoke_preserves_sync_error_and_delegates_once() {
    let hook = SyncHook {
        timeout_ms: Some(47),
        ..SyncHook::default()
    };
    let input = (Phase::After, Operation::ToolCall, "timeout context");
    let mut call = hook.invoke_async(input.0, input.1, input.2);
    let Poll::Ready(actual) = call.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("default async invocation must be ready");
    };

    let error = actual.unwrap_err();
    let HookError::Timeout {
        hook: timed_out_hook,
        timeout_ms,
    } = error
    else {
        panic!("expected Timeout, got {error:?}");
    };
    assert_eq!(timed_out_hook, "backend");
    assert_eq!(timeout_ms, 47);
    assert_eq!(
        *hook.calls.lock().unwrap(),
        [(input.0, input.1, input.2.into())]
    );
}

struct GatedKill(Mutex<Option<oneshot::Receiver<()>>>);

impl HookModule for GatedKill {
    fn name(&self) -> &str {
        "gated-kill"
    }

    fn invoke(&self, _phase: Phase, _op: Operation, _context: &str) -> Result<Verdict, HookError> {
        panic!("the async after chain must call invoke_async");
    }

    fn invoke_async<'a>(
        &'a self,
        phase: Phase,
        op: Operation,
        context: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Verdict, HookError>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(
                (phase, op, context),
                (Phase::After, Operation::ToolCall, "result")
            );
            let release = self.0.lock().unwrap().take().unwrap();
            release.await.unwrap();
            Ok(Verdict::Kill("terminal policy".into()))
        })
    }
}

#[tokio::test]
async fn async_after_chain_returns_killed_error() {
    let (release, wait) = oneshot::channel();
    let mut pipeline = HookPipeline::new();
    pipeline.add(
        Operation::ToolCall,
        Arc::new(GatedKill(Mutex::new(Some(wait)))),
    );
    let mut chain = Box::pin(pipeline.run_after_async(Operation::ToolCall, "result"));
    assert!(
        chain
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    release.send(()).unwrap();

    assert!(
        matches!(chain.await, Err(HookError::Killed { hook, reason })
        if hook == "gated-kill" && reason == "terminal policy")
    );
}
