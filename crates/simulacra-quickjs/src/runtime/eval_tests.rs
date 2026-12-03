use std::sync::atomic::{AtomicBool, Ordering};

use rquickjs::Function;

use super::*;

#[tokio::test(flavor = "current_thread")]
async fn workflow_queued_error_diagnostics_skip_user_defined_property_reads() {
    let user_code_ran = Arc::new(AtomicBool::new(false));
    let record_user_code = Arc::clone(&user_code_ran);
    let result = JsRuntime::eval_workflow_module_with_setup(
        r#"
        queueMicrotask(() => {
          const error = new Error("queued workflow error");
          const readProperty = () => markPropertyRead();
          Object.defineProperties(error, {
            message: { get: readProperty },
            stack: { get: readProperty },
          });
          Object.getOwnPropertyDescriptor = readProperty;
          throw error;
        });
        await Promise.resolve();
        globalThis.__simulacraWorkflowResult__ = "finished";
        "#,
        move |ctx| {
            let mark_property_read = Function::new(ctx.clone(), move || {
                record_user_code.store(true, Ordering::Relaxed);
            })
            .map_err(|error| JsError::Runtime(error.to_string()))?;
            ctx.globals()
                .set("markPropertyRead", mark_property_read)
                .map_err(|error| JsError::Runtime(error.to_string()))
        },
    )
    .await;

    assert!(
        matches!(&result, Err(JsError::Execution(message)) if message.contains("queued job")),
        "expected the queued exception, got {result:?}"
    );
    assert!(
        !user_code_ran.load(Ordering::Relaxed),
        "formatting the exception should never run a script-defined property reader"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn workflow_queued_job_interrupted_by_engine_reports_timeout() {
    let runtime = JsRuntime::with_host_api_profile(
        Arc::new(MemoryFs::new()),
        Duration::from_secs(1),
        None,
        None,
        None,
        JsHostApiProfile::workflow(),
    )
    .expect("workflow runtime should be created");
    let job_started = Arc::new(AtomicBool::new(false));
    let record_job_started = Arc::clone(&job_started);

    let result = runtime
        .eval_workflow_module_inner(
            r#"
            queueMicrotask(() => {
              markJobStarted();
              while (true) {}
            });
            await new Promise(() => {});
            "#,
            move |ctx| {
                let mark_job_started = Function::new(ctx.clone(), move || {
                    record_job_started.store(true, Ordering::Relaxed);
                })
                .map_err(|error| JsError::Runtime(error.to_string()))?;
                ctx.globals()
                    .set("markJobStarted", mark_job_started)
                    .map_err(|error| JsError::Runtime(error.to_string()))
            },
        )
        .await;

    assert!(job_started.load(Ordering::Relaxed), "the JS job should run");
    assert!(matches!(result, Err(JsError::Timeout)), "got {result:?}");
}
