//! A module script's last expression is its result. Capturing it must never
//! turn a script that parses into one that does not, or run any of it twice.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use simulacra_quickjs::{BoxFuture, JsError, JsHost, JsOutput, JsRuntime, JsRuntimeOptions};
use simulacra_vfs::MemoryFs;

fn runtime() -> JsRuntime {
    JsRuntime::new(Arc::new(MemoryFs::new())).expect("runtime")
}

async fn run(body: &str) -> Result<JsOutput, JsError> {
    let code = format!("import path from \"simulacra:path\";\n{body}");
    runtime().eval_async(&code).await
}

#[tokio::test]
async fn module_scripts_that_do_not_end_in_an_expression_run_once() {
    let endings = [
        (
            "closing brace",
            "function f() {\n  console.log('end');\n}\nf();\n{\n}",
        ),
        (
            "function body",
            "async function main() {\n  console.log('end');\n}\nawait main().then(() => {\n});\nif (false) {\n}",
        ),
        (
            "for loop",
            "for (const x of ['end']) {\n  console.log(x);\n}",
        ),
        ("const", "console.log('end');\nconst x = 1;"),
        ("if block", "if (true) {\n  console.log('end');\n}"),
        ("one-line for", "for (const x of ['end']) console.log(x);"),
        ("trailing comment", "console.log('end'); // done"),
        ("split call", "console.log(\n  'end'\n);"),
    ];
    for (name, body) in endings {
        let output = run(&format!("console.log('start');\n{body}"))
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(output.stdout, "start\nend\n", "{name}");
        assert_eq!(output.result, None, "{name}");
    }
}

#[tokio::test]
async fn a_final_expression_is_still_the_result() {
    let output = run("const x = 40;\nx + 2;").await.expect("eval");
    assert_eq!(output.result.as_deref(), Some("42"));
}

#[tokio::test]
async fn a_call_continued_onto_a_function_line_is_still_the_result() {
    let output = run("0,\nfunction f() { return 42; }();")
        .await
        .expect("eval");
    assert_eq!(output.result.as_deref(), Some("42"));
}

#[tokio::test]
async fn a_function_declared_on_the_last_line_stays_hoisted() {
    for declaration in [
        "function f() {}",
        "async function f() {}",
        "function* f() {}",
    ] {
        let output = run(&format!("console.log(typeof f);\n{declaration}"))
            .await
            .unwrap_or_else(|error| panic!("{declaration}: {error}"));
        assert_eq!(output.stdout, "function\n", "{declaration}");
    }
}

#[tokio::test]
async fn a_syntax_error_is_reported_where_the_script_has_it() {
    // Line 3, and a last line the result capture would rewrite.
    let error = run("const a = 1;\nconst b = = 2;\na;")
        .await
        .expect_err("must not parse");
    let message = error.to_string();
    assert!(message.contains(":3:11"), "{message}");

    // On the very line that would be rewritten.
    let error = run("console.log('x');\nconst b = = 2;")
        .await
        .expect_err("must not parse");
    let message = error.to_string();
    assert!(message.contains(":3:11"), "{message}");
}

#[derive(Default)]
struct Calls(AtomicUsize);

impl JsHost for Calls {
    fn names(&self) -> Vec<String> {
        vec!["mark".into()]
    }
    fn call(&self, _: String, _: String) -> BoxFuture<'static, Result<String, String>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok("null".into()) })
    }
}

#[tokio::test]
async fn a_syntax_error_thrown_while_running_does_not_run_the_script_again() {
    let calls = Arc::new(Calls::default());
    let runtime = runtime().with_runtime_options(JsRuntimeOptions {
        host: Some(calls.clone()),
        ..Default::default()
    });
    let error = runtime
        .eval_async("export {};\nawait tools.mark({});\nJSON.parse('{');")
        .await
        .expect_err("JSON.parse throws");
    assert!(error.to_string().contains("JSON"), "{error}");
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}
