use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};

use serde_json::{Value, json};
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use simulacra_tool::ToolRegistry;
use simulacra_types::{CapabilityToken, Tool, ToolDefinition, ToolError};
use tokio::sync::oneshot;

type Calls = Arc<Mutex<Vec<(&'static str, Value)>>>;
type HookAnswer = Result<Verdict, HookError>;
type HookBehavior = fn(Value) -> HookAnswer;
type ToolAnswer = Result<Value, ToolError>;

struct RecordingTool {
    calls: Calls,
    fail: bool,
}

impl Tool for RecordingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".into(),
            description: "Echo input or return the configured error".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn call(
        &self,
        args: Value,
        _capability: &CapabilityToken,
    ) -> Pin<Box<dyn Future<Output = ToolAnswer> + Send + '_>> {
        self.calls.lock().unwrap().push(("tool", args.clone()));
        Box::pin(ready(if self.fail {
            Err(ToolError::ExecutionFailed("original failure".into()))
        } else {
            Ok(args)
        }))
    }
}

struct RecordingHook {
    name: &'static str,
    phase: Phase,
    calls: Calls,
    answer: HookBehavior,
}

impl HookModule for RecordingHook {
    fn name(&self) -> &str {
        self.name
    }

    fn invoke(&self, phase: Phase, op: Operation, context: &str) -> HookAnswer {
        assert_eq!(op, Operation::ToolCall);
        if phase != self.phase {
            return Ok(Verdict::Continue(None));
        }
        let context: Value = serde_json::from_str(context).unwrap();
        self.calls
            .lock()
            .unwrap()
            .push((self.name, context.clone()));
        (self.answer)(context)
    }
}

struct GatedHook {
    hook: RecordingHook,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

struct RecordDrop<'a>(&'a Calls);

impl Drop for RecordDrop<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().push(("dropped", Value::Null));
    }
}

impl HookModule for GatedHook {
    fn name(&self) -> &str {
        self.hook.name()
    }

    fn invoke(&self, _phase: Phase, _op: Operation, _context: &str) -> HookAnswer {
        Ok(Verdict::Continue(None))
    }

    fn invoke_async<'a>(
        &'a self,
        phase: Phase,
        op: Operation,
        context: &'a str,
    ) -> Pin<Box<dyn Future<Output = HookAnswer> + Send + 'a>> {
        Box::pin(async move {
            if phase != self.hook.phase {
                return self.invoke(phase, op, context);
            }
            self.hook
                .calls
                .lock()
                .unwrap()
                .push(("waiting", Value::Null));
            let _drop = RecordDrop(&self.hook.calls);
            let release = self.release.lock().unwrap().take().unwrap();
            release.await.expect("the test releases the hook");
            self.hook.invoke(phase, op, context)
        })
    }
}

fn gated(
    calls: &Calls,
    name: &'static str,
    phase: Phase,
    answer: HookBehavior,
) -> (Arc<GatedHook>, oneshot::Sender<()>) {
    let (send, receive) = oneshot::channel();
    let hook = RecordingHook {
        name,
        phase,
        calls: calls.clone(),
        answer,
    };
    let gated = GatedHook {
        hook,
        release: Mutex::new(Some(receive)),
    };
    (Arc::new(gated), send)
}

fn recording(
    calls: &Calls,
    name: &'static str,
    phase: Phase,
    answer: HookBehavior,
) -> Arc<RecordingHook> {
    Arc::new(RecordingHook {
        name,
        phase,
        calls: calls.clone(),
        answer,
    })
}

fn registry(calls: &Calls, fail: bool, hooks: Vec<Arc<dyn HookModule>>) -> ToolRegistry {
    let mut pipeline = HookPipeline::new();
    for hook in hooks {
        pipeline.add(Operation::ToolCall, hook);
    }
    let mut registry = ToolRegistry::new();
    registry.set_pipeline(Arc::new(pipeline));
    registry
        .register(Box::new(RecordingTool {
            calls: calls.clone(),
            fail,
        }))
        .unwrap();
    registry
}

fn assert_waiting<T>(mut future: Pin<&mut impl Future<Output = T>>, calls: &Calls, tool_ran: bool) {
    assert!(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "the call should suspend at the gated hook"
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.last().unwrap().0, "waiting");
    assert_eq!(calls.iter().any(|(name, _)| *name == "tool"), tool_ran);
}

fn unchanged(_ctx: Value) -> HookAnswer {
    Ok(Verdict::Continue(None))
}

#[tokio::test]
async fn awaiting_before_hook_rewrites_arguments_on_call_output() {
    let calls = Calls::default();
    let (hook, release) = gated(&calls, "rewrite", Phase::Before, |mut ctx| {
        ctx["arguments"]["input"] = json!("rewritten");
        Ok(Verdict::Continue(Some(ctx.to_string())))
    });
    let registry = registry(&calls, false, vec![hook]);
    let token = CapabilityToken::default();
    let mut call = Box::pin(registry.call_output("echo", json!({"input": "original"}), &token));
    assert_waiting(call.as_mut(), &calls, false);
    release.send(()).unwrap();

    let output = call.await.unwrap();
    assert_eq!(output.structured, Some(json!({"input": "rewritten"})));
    assert_eq!(
        calls.lock().unwrap().last().unwrap(),
        &("tool", json!({"input": "rewritten"}))
    );
}

#[tokio::test]
async fn awaiting_before_denial_stops_the_call() {
    let calls = Calls::default();
    let (hook, release) = gated(&calls, "policy", Phase::Before, |_| {
        Ok(Verdict::Deny("requires approval".into()))
    });
    let registry = registry(&calls, false, vec![hook]);
    let token = CapabilityToken::default();
    let mut call = Box::pin(registry.call("echo", json!({}), &token));
    assert_waiting(call.as_mut(), &calls, false);
    release.send(()).unwrap();

    assert!(
        matches!(call.await, Err(ToolError::ExecutionFailed(reason)) if reason == "requires approval")
    );
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| *name == "tool")
    );
}

#[tokio::test]
async fn awaiting_after_hook_rewrites_the_successful_result() {
    let calls = Calls::default();
    let (hook, release) = gated(&calls, "rewrite", Phase::After, |mut ctx| {
        assert_eq!(ctx["result"], json!({"input": "original"}));
        ctx["result"] = json!({"redacted": true});
        Ok(Verdict::Continue(Some(ctx.to_string())))
    });
    let registry = registry(&calls, false, vec![hook]);
    let token = CapabilityToken::default();
    let mut call = Box::pin(registry.call("echo", json!({"input": "original"}), &token));
    assert_waiting(call.as_mut(), &calls, true);
    release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), json!({"redacted": true}));
}

#[tokio::test]
async fn awaiting_after_hook_rewrites_the_failed_result() {
    let calls = Calls::default();
    let (hook, release) = gated(&calls, "rewrite", Phase::After, |mut ctx| {
        assert_eq!(
            ctx["error"],
            json!({"kind": "execution_failed", "detail": "original failure"})
        );
        ctx["error"]["detail"] = json!("try again later");
        Ok(Verdict::Continue(Some(ctx.to_string())))
    });
    let registry = registry(&calls, true, vec![hook]);
    let token = CapabilityToken::default();
    let mut call = Box::pin(registry.call("echo", json!({}), &token));
    assert_waiting(call.as_mut(), &calls, true);
    release.send(()).unwrap();

    assert!(
        matches!(call.await, Err(ToolError::ExecutionFailed(reason)) if reason == "try again later")
    );
}

#[tokio::test]
async fn awaiting_after_denial_and_timeout_preserve_accumulated_context() {
    let deny: HookBehavior = |_| Ok(Verdict::Deny("late denial".into()));
    let timeout: HookBehavior = |_| {
        Err(HookError::Timeout {
            hook: "backend".into(),
            timeout_ms: 19,
        })
    };
    for answer in [deny, timeout] {
        let calls = Calls::default();
        let first = recording(&calls, "first", Phase::After, |mut ctx| {
            ctx["result"] = json!({"accumulated": true});
            Ok(Verdict::Continue(Some(ctx.to_string())))
        });
        let (middle, release) = gated(&calls, "middle", Phase::After, answer);
        let last = recording(&calls, "last", Phase::After, unchanged);
        let registry = registry(&calls, false, vec![last, middle, first]);
        let token = CapabilityToken::default();
        let mut call = Box::pin(registry.call("echo", json!({}), &token));
        assert_waiting(call.as_mut(), &calls, true);
        release.send(()).unwrap();

        let expected = json!({"accumulated": true});
        assert_eq!(call.await.unwrap(), expected);
        let calls = calls.lock().unwrap();
        assert_eq!(calls[calls.len() - 1].0, "last");
        assert_eq!(calls[calls.len() - 1].1["result"], expected);
    }
}

#[tokio::test]
async fn awaiting_kill_in_either_phase_becomes_execution_failed() {
    for phase in [Phase::Before, Phase::After] {
        let calls = Calls::default();
        let (hook, release) = gated(&calls, "policy", phase, |_| {
            Ok(Verdict::Kill("execution stopped".into()))
        });
        let registry = registry(&calls, false, vec![hook]);
        let token = CapabilityToken::default();
        let mut call = Box::pin(registry.call("echo", json!({}), &token));
        assert_waiting(call.as_mut(), &calls, phase == Phase::After);
        release.send(()).unwrap();

        let error = call.await.unwrap_err();
        let ToolError::ExecutionFailed(reason) = error else {
            panic!("expected ExecutionFailed for a {phase} kill, got {error:?}");
        };
        assert_eq!(
            reason, "hook error: hook 'policy' killed agent: execution stopped",
            "{phase} kill"
        );
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|(name, _)| *name == "tool"),
            phase == Phase::After
        );
    }
}

#[tokio::test]
async fn mixed_chains_pass_context_forward_before_and_in_reverse_after() {
    for (phase, field) in [(Phase::Before, "arguments"), (Phase::After, "result")] {
        let calls = Calls::default();
        let first = recording(&calls, "first", phase, |mut ctx| {
            let field = if ctx.get("result").is_some() {
                "result"
            } else {
                "arguments"
            };
            ctx[field]["order"] = json!(["first"]);
            Ok(Verdict::Continue(Some(ctx.to_string())))
        });
        let (middle, release) = gated(&calls, "middle", phase, |mut ctx| {
            let field = if ctx.get("result").is_some() {
                "result"
            } else {
                "arguments"
            };
            ctx[field]["order"]
                .as_array_mut()
                .unwrap()
                .push(json!("middle"));
            Ok(Verdict::Continue(Some(ctx.to_string())))
        });
        let last = recording(&calls, "last", phase, unchanged);
        let hooks: Vec<Arc<dyn HookModule>> = if phase == Phase::Before {
            vec![first, middle, last]
        } else {
            vec![last, middle, first]
        };
        let registry = registry(&calls, false, hooks);
        let token = CapabilityToken::default();
        let mut call = Box::pin(registry.call("echo", json!({"order": []}), &token));
        assert_waiting(call.as_mut(), &calls, phase == Phase::After);
        release.send(()).unwrap();

        assert_eq!(call.await.unwrap(), json!({"order": ["first", "middle"]}));
        let calls = calls.lock().unwrap();
        let hook_calls: Vec<_> = calls
            .iter()
            .filter(|(name, _)| ["first", "middle", "last"].contains(name))
            .map(|(name, ctx)| (*name, ctx[field]["order"].clone()))
            .collect();
        assert_eq!(
            hook_calls,
            [
                ("first", json!([])),
                ("middle", json!(["first"])),
                ("last", json!(["first", "middle"])),
            ]
        );
    }
}

#[tokio::test]
async fn dropping_a_suspended_call_drops_the_hook_and_skips_the_rest_of_its_chain() {
    for phase in [Phase::Before, Phase::After] {
        for cancel in [true, false] {
            let calls = Calls::default();
            let (active, release) = gated(&calls, "resumed", phase, unchanged);
            let later = recording(&calls, "later", phase, unchanged);
            let hooks: Vec<Arc<dyn HookModule>> = if phase == Phase::Before {
                vec![active, later]
            } else {
                vec![later, active]
            };
            let registry = registry(&calls, false, hooks);
            let token = CapabilityToken::default();
            let mut call = Box::pin(registry.call("echo", json!({}), &token));
            assert_waiting(call.as_mut(), &calls, phase == Phase::After);
            assert!(
                !release.is_closed(),
                "the awaiting hook still owns its receiver"
            );

            let expected: &[&str] = match (phase, cancel) {
                (Phase::Before, true) => &["waiting", "dropped"],
                (Phase::After, true) => &["tool", "waiting", "dropped"],
                (Phase::Before, false) => &["waiting", "resumed", "later", "tool"],
                (Phase::After, false) => &["tool", "waiting", "resumed", "later"],
            };
            if cancel {
                drop(call);
                assert!(
                    release.is_closed(),
                    "dropping the call must drop the hook's receiver"
                );
            } else {
                release.send(()).unwrap();
                call.await.unwrap();
            }

            let calls = calls.lock().unwrap();
            let names: Vec<_> = calls
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| cancel || *name != "dropped")
                .collect();
            assert_eq!(names, expected);
        }
    }
}

#[tokio::test]
async fn awaiting_before_timeout_fails_the_registry_call_closed() {
    let calls = Calls::default();
    let (hook, release) = gated(&calls, "registry-policy", Phase::Before, |_| {
        Err(HookError::Timeout {
            hook: "backend-wait".into(),
            timeout_ms: 37,
        })
    });
    let registry = registry(&calls, false, vec![hook]);
    let token = CapabilityToken::default();
    let mut call = Box::pin(registry.call("echo", json!({}), &token));
    assert_waiting(call.as_mut(), &calls, false);
    release.send(()).unwrap();

    assert!(matches!(call.await, Err(ToolError::ExecutionFailed(reason))
            if reason == "hook timeout after 37ms (fail closed)"));
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| *name == "tool")
    );
}
