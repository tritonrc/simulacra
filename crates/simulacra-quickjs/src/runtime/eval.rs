use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use rquickjs::context::EvalOptions;
use rquickjs::promise::MaybePromise;
use rquickjs::{
    Array, AsyncContext, AsyncRuntime, CatchResultExt, Function, JobError, Module, Promise, Value,
};
use tracing::Instrument;

use super::JsRuntime;
use super::host::install_tools;
use crate::formatting::SharedCapture;
use crate::module_body::{function_body, module_candidates};
use crate::module_loading::{RemoteUrlSet, extract_module_loading_error};
use crate::{JsError, JsHostApiProfile, JsOutput, install_workflow_api_restrictions};

impl JsRuntime {
    /// Evaluate `code` asynchronously and return captured output.
    ///
    /// Each call creates a fresh QuickJS runtime/context. Host configuration and
    /// remote source caches remain on the `JsRuntime` wrapper.
    pub async fn eval_async(&self, code: &str) -> Result<JsOutput, JsError> {
        let code = code.to_string();

        let span = tracing::info_span!(
            "js_execute",
            simulacra.operation.name = "js_execute",
            simulacra.js.module = "<eval>",
        );

        async move {
            tokio::time::timeout(self.timeout, self.eval_async_inner(&code))
                .await
                .map_err(|_| JsError::Timeout)?
        }
        .instrument(span)
        .await
    }

    /// Like [`Self::eval_async`], but the evaluation runs on the blocking
    /// thread pool via `tokio::task::spawn_blocking` instead of the caller's
    /// worker.
    ///
    /// The plain async path evaluates inline: between yields it executes JS
    /// synchronously inside the current task's poll, so a caller-side
    /// `tokio::time::timeout` around `eval_async` cannot preempt a running
    /// program — the worker is busy, not suspended. Awaited here, the
    /// caller's future stays preemptible (an outer timeout fires even while
    /// the program is mid-execution); the worker thread itself is still
    /// bounded by the engine's own interrupt handler, so a detached
    /// evaluation cannot run past the deadline.
    pub async fn eval_async_spawned(&self, code: &str) -> Result<JsOutput, JsError> {
        self.eval_async_spawned_with_guard::<()>(code, None).await
    }

    /// [`Self::eval_async_spawned`] with a guard (e.g. a semaphore permit)
    /// moved INTO the blocking task. The guard is held by the worker for the
    /// full evaluation and released only when the worker actually finishes —
    /// so if the caller's await is cancelled or times out, the resource the
    /// guard protects is not freed early while the detached worker is still
    /// running.
    pub async fn eval_async_spawned_with_guard<G>(
        &self,
        code: &str,
        guard: Option<G>,
    ) -> Result<JsOutput, JsError>
    where
        G: Send + 'static,
    {
        let runtime = self.clone();
        let code = code.to_string();
        tokio::task::spawn_blocking(move || {
            // The guard is bound to the worker's lifetime: dropped here, when
            // the evaluation is genuinely done, not when the caller's await ends.
            let _guard = guard;
            runtime.eval(&code)
        })
        .await
        .map_err(|e| JsError::Runtime(format!("JS eval task failed to join: {e}")))?
    }

    async fn eval_async_inner(&self, code: &str) -> Result<JsOutput, JsError> {
        // One cutoff for the whole evaluation: prefetch, the interrupt handler
        // and host calls the script makes all stop at this same instant.
        let deadline = Instant::now() + self.timeout;
        let allowed_remote_urls: RemoteUrlSet = Rc::new(RefCell::new(HashSet::new()));
        let fetched_remote_urls: RemoteUrlSet = Rc::new(RefCell::new(HashSet::new()));
        if self.host_api.module_loader {
            self.prefetch_remote_static_imports(
                code,
                deadline,
                &allowed_remote_urls,
                &fetched_remote_urls,
            )
            .await?;
        }

        let (rt, ctx) = self
            .fresh_async_engine(allowed_remote_urls, fetched_remote_urls)
            .await?;
        let interrupt_fired = Self::install_deadline_interrupt(&rt, deadline).await;

        let is_module = code.contains("import ") || code.contains("export ");
        // Host calls the script makes read this cutoff, since the engine cannot
        // interrupt a call already in flight.
        let outcome = simulacra_types::evaluation_deadline::scoped(
            deadline,
            ctx.async_with(async |ctx| {
                let (stdout_buf, exit_code_cell) = self.register_globals(&ctx)?;
                if self.host_api == JsHostApiProfile::workflow() {
                    install_workflow_api_restrictions(&ctx)
                        .map_err(|e| JsError::Runtime(e.to_string()))?;
                }
                if let Some(host) = &self.options.host {
                    install_tools(&ctx, Arc::clone(host), self.options.host_arg_cap())?;
                }
                if self.host_api.simulacra_modules {
                    Self::register_native_modules_async(&ctx).await?;
                }
                if is_module {
                    self.eval_as_module_async(&ctx, code, &stdout_buf, &exit_code_cell)
                        .await
                } else {
                    self.eval_as_script_async(&ctx, code, &stdout_buf, &exit_code_cell)
                        .await
                }
            }),
        )
        .await;
        Self::finish_evaluation(&rt, deadline, &interrupt_fired, outcome).await
    }

    pub(super) async fn eval_workflow_module_inner<F>(
        &self,
        source: &str,
        setup: F,
    ) -> Result<String, JsError>
    where
        F: for<'js> FnOnce(&rquickjs::Ctx<'js>) -> Result<(), JsError> + Send + 'static,
    {
        let source = source.to_string();
        tokio::time::timeout(self.timeout, async move {
            let allowed_remote_urls: RemoteUrlSet = Rc::new(RefCell::new(HashSet::new()));
            let fetched_remote_urls: RemoteUrlSet = Rc::new(RefCell::new(HashSet::new()));
            let deadline = Instant::now() + self.timeout;
            let (rt, ctx) = self
                .fresh_async_engine(allowed_remote_urls, fetched_remote_urls)
                .await?;
            let interrupt_fired = Self::install_deadline_interrupt(&rt, deadline).await;

            let mut setup = Some(setup);
            let evaluation = ctx.async_with(async move |ctx| {
                install_workflow_api_restrictions(&ctx)
                    .map_err(|e| JsError::Runtime(e.to_string()))?;
                let setup = setup
                    .take()
                    .ok_or_else(|| JsError::Runtime("workflow setup already consumed".into()))?;
                setup(&ctx)?;

                let mut opts = EvalOptions::default();
                opts.global = false;
                opts.promise = true;
                let promise: Promise<'_> = ctx
                    .eval_with_options(source, opts)
                    .catch(&ctx)
                    .map_err(|caught| JsError::Execution(format!("{caught}")))?;
                let _: Value<'_> = promise
                    .into_future()
                    .await
                    .catch(&ctx)
                    .map_err(|caught| JsError::Execution(format!("{caught}")))?;
                let result: Value<'_> = ctx
                    .eval("globalThis.__simulacraWorkflowResult__")
                    .catch(&ctx)
                    .map_err(|caught| JsError::Execution(format!("{caught}")))?;
                rquickjs_serde::from_value(result)
                    .map_err(|error| JsError::Execution(error.to_string()))
            });
            let outcome = simulacra_types::evaluation_deadline::scoped(deadline, evaluation).await;
            Self::finish_evaluation(&rt, deadline, &interrupt_fired, outcome).await
        })
        .await
        .map_err(|_| JsError::Timeout)?
    }

    async fn install_deadline_interrupt(rt: &AsyncRuntime, deadline: Instant) -> Rc<Cell<bool>> {
        // Classify an engine interrupt using the handler's signal, independent
        // of any exception text the script can supply.
        let interrupt_fired = Rc::new(Cell::new(false));
        let signal = Rc::clone(&interrupt_fired);
        rt.set_interrupt_handler(Some(Box::new(move || {
            let expired = Instant::now() >= deadline;
            signal.set(expired);
            expired
        })))
        .await;
        interrupt_fired
    }

    async fn finish_evaluation<T>(
        rt: &AsyncRuntime,
        deadline: Instant,
        interrupt_fired: &Cell<bool>,
        outcome: Result<Result<T, JsError>, JobError>,
    ) -> Result<T, JsError> {
        let error = match outcome {
            Ok(Err(JsError::Execution(_))) | Err(_) if interrupt_fired.get() => {
                return Err(JsError::Timeout);
            }
            Ok(result) => return result,
            Err(error) => error,
        };
        let mut message = error.to_string();
        if Instant::now() >= deadline {
            return Err(JsError::Execution(message));
        }
        // Use a fresh realm on the same runtime to keep formatting and any
        // engine errors it raises independent of the script's stack hooks.
        let Ok(ctx) = AsyncContext::full(rt).await else {
            return Err(JsError::Execution(message));
        };
        let diagnostic = ctx.with(|ctx| {
            if Instant::now() >= deadline {
                return None;
            }
            let value = error.into_value(&ctx).ok()?;
            // The native Error class check excludes proxies before property
            // inspection. The helper reads only primitive string details.
            if !value.is_error() {
                return None;
            }
            // The pristine native stack getter reads the Error's internal slot.
            let format: Function<'_> = ctx
                .eval(
                    r#"
                    error => {
                        function ownString(key) {
                            const descriptor = Object.getOwnPropertyDescriptor(error, key);
                            if (descriptor && Object.hasOwn(descriptor, "value")) {
                                const value = descriptor.value;
                                if (typeof value === "string") return value;
                            }
                        }
                        const nativeStack =
                            Object.getOwnPropertyDescriptor(Error.prototype, "stack").get;
                        return [
                            ownString("message"),
                            ownString("stack") ?? Reflect.apply(nativeStack, error, []),
                        ];
                    }
                    "#,
                )
                .ok()?;
            let details: Array<'_> = format.call((value,)).ok()?;
            let read = |index| {
                details
                    .get::<Value<'_>>(index)
                    .ok()?
                    .as_string()?
                    .to_string_lossy()
                    .ok()
            };
            Some((read(0), read(1)))
        });
        if let Some((error_message, stack)) =
            simulacra_types::evaluation_deadline::scoped(deadline, diagnostic).await
        {
            if let Some(error_message) = error_message {
                message.push_str(": ");
                message.push_str(&error_message);
            }
            if let Some(stack) = stack {
                message.push('\n');
                message.push_str(&stack);
            }
        }
        Err(JsError::Execution(message))
    }

    async fn eval_as_script_async(
        &self,
        ctx: &rquickjs::Ctx<'_>,
        code: &str,
        stdout_buf: &SharedCapture,
        exit_code_cell: &Rc<RefCell<Option<i32>>>,
    ) -> Result<JsOutput, JsError> {
        let res: rquickjs::Result<rquickjs::Value<'_>> = ctx.eval(code.to_string());
        match res.catch(ctx) {
            Ok(val) => {
                let resolved = match MaybePromise::from_value(val)
                    .into_future::<Value<'_>>()
                    .await
                    .catch(ctx)
                {
                    Ok(value) => value,
                    Err(caught) => return Self::handle_error(caught, stdout_buf, exit_code_cell),
                };

                let exit_code = exit_code_cell.borrow_mut().take();
                Ok(JsOutput {
                    stdout: stdout_buf.output(),
                    result: Self::extract_result(&resolved),
                    exit_code,
                })
            }
            Err(caught) => Self::handle_error(caught, stdout_buf, exit_code_cell),
        }
    }

    async fn eval_as_module_async(
        &self,
        ctx: &rquickjs::Ctx<'_>,
        code: &str,
        stdout_buf: &SharedCapture,
        exit_code_cell: &Rc<RefCell<Option<i32>>>,
    ) -> Result<JsOutput, JsError> {
        // Compiling resolves imports but runs nothing, so candidates can be
        // tried and discarded; only the chosen one is evaluated.
        let mut candidates = module_candidates(code).into_iter().peekable();
        let module = loop {
            let Some(source) = candidates.next() else {
                return Err(JsError::Runtime("no module candidate".into()));
            };
            match Module::declare(ctx.clone(), "eval_script", source).catch(ctx) {
                Ok(module) => break module,
                Err(mut caught) if candidates.peek().is_none() => {
                    // A `return` is not what is wrong with the script, and hides
                    // what is: the error it has as a function body says that.
                    if caught.to_string().contains("return not in a function")
                        && let Err(as_body) =
                            Module::declare(ctx.clone(), "eval_script", function_body(code))
                                .catch(ctx)
                    {
                        caught = as_body;
                    }
                    return Self::handle_error(caught, stdout_buf, exit_code_cell);
                }
                Err(_) => {}
            }
        };
        let res = module.eval().map(|(_, promise)| promise);

        match res.catch(ctx) {
            Ok(promise) => match promise.into_future::<Value<'_>>().await.catch(ctx) {
                Ok(_) => {
                    let exit_code = exit_code_cell.borrow_mut().take();
                    let result_val: rquickjs::Result<rquickjs::Value<'_>> =
                        ctx.eval("globalThis.__simulacraResult__");
                    let result_val = match result_val.catch(ctx) {
                        Ok(value) => value,
                        Err(caught) => {
                            return Self::handle_error(caught, stdout_buf, exit_code_cell);
                        }
                    };
                    let resolved = match MaybePromise::from_value(result_val)
                        .into_future::<Value<'_>>()
                        .await
                        .catch(ctx)
                    {
                        Ok(value) => value,
                        Err(caught) => {
                            return Self::handle_error(caught, stdout_buf, exit_code_cell);
                        }
                    };
                    Ok(JsOutput {
                        stdout: stdout_buf.output(),
                        result: Self::extract_result(&resolved),
                        exit_code,
                    })
                }
                Err(caught) => Self::handle_error(caught, stdout_buf, exit_code_cell),
            },
            Err(caught) => Self::handle_error(caught, stdout_buf, exit_code_cell),
        }
    }

    fn extract_result(val: &rquickjs::Value<'_>) -> Option<String> {
        if val.is_undefined() || val.is_null() {
            None
        } else if let Some(s) = val.as_string() {
            Some(s.to_string().unwrap_or_else(|_| format!("{val:?}")))
        } else if let Some(n) = val.as_int() {
            Some(n.to_string())
        } else if let Some(n) = val.as_float() {
            Some(n.to_string())
        } else if let Some(b) = val.as_bool() {
            Some(b.to_string())
        } else {
            Some(format!("{val:?}"))
        }
    }

    fn handle_error(
        caught: rquickjs::CaughtError<'_>,
        stdout_buf: &SharedCapture,
        exit_code_cell: &Rc<RefCell<Option<i32>>>,
    ) -> Result<JsOutput, JsError> {
        let exit_code = exit_code_cell.borrow_mut().take();
        if exit_code.is_some() {
            return Ok(JsOutput {
                stdout: stdout_buf.output(),
                result: None,
                exit_code,
            });
        }

        let msg = format!("{caught}");
        let msg = extract_module_loading_error(&msg).unwrap_or(msg);
        // The exception text is model-authored content: it rides the
        // returned `JsError::Execution` to the caller (which decides where
        // it may surface), but it is deliberately logged here only at DEBUG
        // without the message — an embedder with a telemetry-privacy
        // boundary must not have arbitrary script text written into its
        // INFO-and-above log stream.
        tracing::debug!("uncaught JS exception (message withheld)");
        Err(JsError::Execution(msg))
    }
}
