use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};

#[derive(Default)]
pub struct SyncInvocationProbe(Mutex<Vec<(Operation, Phase)>>);

impl SyncInvocationProbe {
    pub fn pipeline(self: &Arc<Self>, operations: &[Operation]) -> HookPipeline {
        let mut pipeline = HookPipeline::new();
        for &operation in operations {
            pipeline.add(operation, self.clone());
        }
        pipeline
    }

    pub fn assert_invoked(&self, expected: &[(Operation, Phase)]) {
        assert_eq!(*self.0.lock().unwrap(), expected);
    }
}

impl HookModule for SyncInvocationProbe {
    fn name(&self) -> &str {
        "sync-invocation-probe"
    }

    fn invoke(&self, phase: Phase, op: Operation, _context: &str) -> Result<Verdict, HookError> {
        self.0.lock().unwrap().push((op, phase));
        Ok(Verdict::Continue(None))
    }

    fn invoke_async<'a>(
        &'a self,
        phase: Phase,
        op: Operation,
        _context: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Verdict, HookError>> + Send + 'a>> {
        panic!("{op}/{phase} must invoke the hook synchronously")
    }
}
