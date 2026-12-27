//! Module scripts run as the body of an async function, so `return` works at
//! the top level and any last line is legal. Imports stay at module top.

use crate::module_loading::{is_ident_continue, parse_import_declaration, skip_ws_and_comments};

// On the line the body starts on, so the script keeps its line numbers.
const OPEN: &str = ";globalThis.__simulacraResult__ = await (async () => {";
const RESULT: &str = "globalThis.__simulacraResult__";
const LOCAL: &str = "__simulacraLast__";

/// Ways to compile a module script, best first. Each leaves the script's result
/// in `globalThis.__simulacraResult__`, if it has one. The first that compiles
/// is the one to run; the last is the script as written, whose compile error is
/// the one to report.
pub(crate) fn module_candidates(code: &str) -> Vec<String> {
    let (imports, body) = code.split_at(leading_imports_end(code));
    let mut candidates = Vec::with_capacity(4);
    if let Some(body) = capture_last_line(body, LOCAL) {
        candidates.push(format!(
            "{imports}{OPEN}let {LOCAL};{body}\nreturn {LOCAL};\n}})();"
        ));
    }
    candidates.push(format!("{imports}{OPEN}{body}\n}})();"));
    // A script that exports cannot be a function body.
    candidates.extend(capture_last_line(code, RESULT));
    candidates.push(code.to_string());
    candidates
}

/// The byte offset just past the import declarations the script opens with.
fn leading_imports_end(code: &str) -> usize {
    let bytes = code.as_bytes();
    let mut end = 0;
    loop {
        let start = skip_ws_and_comments(bytes, end);
        let Some(rest) = code[start..].strip_prefix("import") else {
            return end;
        };
        if rest
            .bytes()
            .next()
            .is_some_and(|b| is_ident_continue(b) || b == b'.')
        {
            return end;
        }
        let Some((_, next)) = parse_import_declaration(code, start + "import".len()) else {
            return end;
        };
        let semicolon = skip_ws_and_comments(bytes, next);
        end = match bytes.get(semicolon) {
            Some(b';') => semicolon + 1,
            _ => next,
        };
    }
}

/// Assigns the last line's value to `target`. An assignment rather than a
/// `return`, which would cut short a braceless loop ending on that line.
fn capture_last_line(body: &str, target: &str) -> Option<String> {
    let mut offset = 0;
    let mut last = None;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with("//")
            && !trimmed.starts_with("import ")
            && !trimmed.starts_with("export ")
        {
            last = Some((offset, line, trimmed));
        }
        offset += line.len();
    }
    let (offset, line, trimmed) = last?;
    if is_function_declaration(trimmed) {
        return None;
    }
    let start = offset + line.find(trimmed)?;
    let expression = match trimmed.rsplit_once("//") {
        Some((code, _)) if code.trim_end().ends_with(';') => code.trim_end(),
        _ => trimmed,
    }
    .trim_end_matches(';');
    // A comment left on the line must not swallow the closing parenthesis.
    let close = if expression.contains("//") {
        "\n);"
    } else {
        ");"
    };
    Some(format!(
        "{}{target} = ({expression}{close}{}",
        &body[..start],
        &body[start + trimmed.len()..]
    ))
}

// Parenthesizing a declaration would compile, but unhoist the function.
fn is_function_declaration(line: &str) -> bool {
    let line = line.strip_prefix("async ").unwrap_or(line);
    let declares = line.starts_with("function ") || line.starts_with("function*");
    // `function f() {}()` is a call that continues the line above.
    declares && line.trim_end_matches([';', ' ']).ends_with('}')
}
