//! A module script's last expression is its result. Capturing it must never
//! turn a script that parses into one that does not, or run any of it twice.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use simulacra_quickjs::{
    BoxFuture, FsProxy, JsError, JsHost, JsOutput, JsRuntime, JsRuntimeOptions,
};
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
        "function f() {} // helper",
        "/** Doc. */ async function f() {}",
        "function f() {} // https://example.org",
        "function f() { return 'http://x'; } /* helper */",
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

#[tokio::test]
async fn return_works_at_the_top_level_and_in_nested_blocks() {
    for (body, expected) in [
        ("return 42;", "42"),
        ("if (true) {\n  return 1;\n}\nreturn 2;", "1"),
        (
            "for (const x of [3, 4]) {\n  if (x > 3) {\n    return x;\n  }\n}",
            "4",
        ),
        ("const n = await Promise.resolve(5);\nreturn n // done", "5"),
        ("Promise.resolve(6)", "6"),
        ("40 + 2 // answer", "42"),
        ("40 + 3; // answer", "43"),
        ("40 + 5; /* answer */", "45"),
        ("return 60\n  /* less */ - 5;", "55"),
        ("56;\n/* done */", "56"),
        ("console.log(1); /* then */ return 51;", "51"),
        ("/*\n * Normalize.\n */\nreturn 53;", "53"),
        ("console.log(1); /* a */ return 52; /* b */", "52"),
        ("const n = 40; // note\n[n + 8][0];", "48"),
        ("return {\n  k: 49\n}\n['k'];", "49"),
        ("return { ok: 50 }\n  ['ok'];", "50"),
        ("return 40\n  + 6;", "46"),
        ("const a = 40\n  + 7;\nreturn a;", "47"),
        ("40 + 4; // see http://x", "44"),
        ("'a; // b'.includes(\"; // b\");", "true"),
        ("'c; // d'.length; // e", "7"),
        ("'http://x'", "http://x"),
    ] {
        let output = run(body)
            .await
            .unwrap_or_else(|error| panic!("{body}: {error}"));
        assert_eq!(output.result.as_deref(), Some(expected), "{body}");
    }
}

#[tokio::test]
async fn a_braceless_loop_on_the_last_line_runs_to_the_end() {
    let output = run("for (const x of [1, 2, 3])\n  console.log(x);")
        .await
        .expect("eval");
    assert_eq!(output.stdout, "1\n2\n3\n");
}

#[tokio::test]
async fn imports_over_several_lines_and_without_semicolons_stay_at_module_top() {
    let code = "// setup\nimport {\n  join,\n  basename,\n} from 'simulacra:path'\nimport path from \"simulacra:path\"; // note\nreturn basename(join('a', path.basename('b/c')));";
    let output = runtime().eval_async(code).await.expect("eval");
    assert_eq!(output.result.as_deref(), Some("c"));
}

#[tokio::test]
async fn a_script_that_exports_runs_as_written() {
    let output = run("export const x = 1;\nconsole.log(x);")
        .await
        .expect("eval");
    assert_eq!(output.stdout, "1\n");
}

#[tokio::test]
async fn a_runtime_error_is_reported_on_the_scripts_line() {
    let error = run("const a = 1;\nnull.x;\na;").await.expect_err("throws");
    assert!(error.to_string().contains("eval_script:3:"), "{error}");
}

#[tokio::test]
async fn process_exit_ends_the_script_with_its_code() {
    let output = run("console.log('a');\nprocess.exit(3);\nconsole.log('b');")
        .await
        .expect("eval");
    assert_eq!((output.stdout.as_str(), output.exit_code), ("a\n", Some(3)));
}

#[tokio::test]
async fn the_last_expression_of_a_script_that_exports_is_still_the_result() {
    let output = run("export const x = 40;\nx + 2;").await.expect("eval");
    assert_eq!(output.result.as_deref(), Some("42"));
}

struct Dependency;

impl FsProxy for Dependency {
    fn read_file(&self, _: &str) -> Result<Vec<u8>, String> {
        Ok(b"console.log('dep'); export default 1;".to_vec())
    }
    fn write_file(&self, _: &str, _: &[u8]) -> Result<(), String> {
        unreachable!()
    }
    fn list_dir(&self, _: &str) -> Result<Vec<String>, String> {
        unreachable!()
    }
    fn stat(&self, _: &str) -> Result<(bool, bool, u64), String> {
        unreachable!()
    }
    fn remove(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn rename(&self, _: &str, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn exists(&self, _: &str) -> Result<bool, String> {
        unreachable!()
    }
    fn mkdir(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
}

#[tokio::test]
async fn an_imported_module_runs_once_however_many_candidates_were_compiled() {
    let runtime = JsRuntime::with_options(
        Arc::new(MemoryFs::new()),
        Duration::from_secs(5),
        None,
        Some(Arc::new(Dependency)),
    )
    .expect("runtime");
    // Only the last candidate compiles: it exports and does not end in an
    // expression.
    let output = runtime
        .eval_async("import one from '/dep.js';\nexport const x = one;\nif (x) {\n}")
        .await
        .expect("eval");
    assert_eq!(output.stdout, "dep\n");
}

#[tokio::test]
async fn a_top_level_return_does_not_hide_a_later_syntax_error() {
    let error = run("if (!path) return;\nconst x = ;")
        .await
        .expect_err("must not parse");
    let message = error.to_string();
    assert!(message.contains("eval_script:3:11"), "{message}");
}

#[tokio::test]
async fn an_unfinished_comment_is_an_error_and_not_a_panic() {
    for body in ["1;\n/*", "1; /*/", "/*"] {
        run(body).await.expect_err(body);
    }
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
