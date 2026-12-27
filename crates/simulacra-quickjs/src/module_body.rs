//! Module scripts run as the body of an async function, so `return` works at
//! the top level and any last line is legal. Imports stay at module top.

use crate::module_loading::{is_ident_continue, parse_import_declaration, skip_ws_and_comments};

// On the line the body starts on, so the script keeps its line numbers.
const OPEN: &str = ";globalThis.__simulacraResult__ = await (async () => {";
const RESULT: &str = "globalThis.__simulacraResult__";
const LOCAL: &str = "__simulacraLast__";
const MAX_CAPTURE_READINGS: usize = 8;

/// Ways to compile a module script, best first. Each leaves the script's result
/// in `globalThis.__simulacraResult__`, if it has one. The first that compiles
/// is the one to run; the last is the script as written, whose compile error is
/// the one to report.
pub(crate) fn module_candidates(code: &str) -> Vec<String> {
    let (imports, body) = code.split_at(leading_imports_end(code));
    let mut candidates = Vec::with_capacity(4);
    candidates.extend(
        capture_last_line(body, LOCAL)
            .into_iter()
            .map(|body| format!("{imports}{OPEN}let {LOCAL};{body}\nreturn {LOCAL};\n}})();")),
    );
    candidates.push(function_body(code));
    // A script that exports cannot be a function body.
    candidates.extend(capture_last_line(code, RESULT));
    candidates.push(code.to_string());
    candidates
}

/// The script with the code after its imports as a function body, unchanged.
pub(crate) fn function_body(code: &str) -> String {
    let (imports, body) = code.split_at(leading_imports_end(code));
    format!("{imports}{OPEN}{body}\n}})();")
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
///
/// Telling a trailing comment from `//` in a string takes a parser, so this
/// offers each reading, the intact line first, and leaves compiling to choose.
fn capture_last_line(body: &str, target: &str) -> Vec<String> {
    let mut offset = 0;
    let mut last = None;
    // The code line before the one being looked at.
    let mut previous = "";
    let mut continues = false;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim();
        // What the line says once any comment it opens with is passed.
        let code = &trimmed[skip_ws_and_comments(trimmed.as_bytes(), 0)..];
        if !code.is_empty() && !trimmed.starts_with("import ") && !trimmed.starts_with("export ") {
            last = Some((offset + line.len() - line.trim_start().len(), trimmed));
            continues = continues_the_line_above(previous, code);
            previous = trimmed;
        }
        offset += line.len();
    }
    let Some((start, line)) = last else {
        return Vec::new();
    };
    if continues || is_function_declaration(line) {
        return Vec::new();
    }
    readings(line)
        .enumerate()
        .filter(|(index, code)| *index == 0 || code.ends_with(';'))
        .map(|(_, code)| code)
        // Each becomes a copy of the script, so their number is bounded.
        .take(MAX_CAPTURE_READINGS)
        .map(|expression| {
            let expression = expression.trim_end_matches(';');
            // A comment left on the line must not swallow the parenthesis.
            let close = if expression.contains("//") {
                "\n);"
            } else {
                ");"
            };
            format!(
                "{}{target} = ({expression}{close}{}",
                &body[..start],
                &body[start + line.len()..]
            )
        })
        .collect()
}

/// The line as written, then the code left of each place a trailing comment may
/// start. A `/*` with code after its comment does not start one.
fn readings(line: &str) -> impl Iterator<Item = &str> {
    let trails = |at: &usize| {
        line[at + 2..]
            .find("*/")
            .is_some_and(|end| at + 2 + end + 2 == line.len())
    };
    let block = line.match_indices("/*").map(|(at, _)| at).filter(trails);
    std::iter::once(line).chain(
        line.match_indices("//")
            .map(|(at, _)| at)
            .chain(block)
            .map(|at| line[..at].trim_end()),
    )
}

// No semicolon is inserted before these, so taking the line on its own would
// cut a statement in two and change what the script does.
fn continues_the_line_above(previous: &str, line: &str) -> bool {
    // `previous` may carry a comment. A `}` may close an object, not a statement.
    let ended = previous.is_empty() || readings(previous).any(|code| code.ends_with([';', '{']));
    !ended && line.starts_with(['+', '-', '*', '/', '(', '[', '`'])
}

// Parenthesizing a declaration would compile, but unhoist the function.
fn is_function_declaration(line: &str) -> bool {
    let code = &line[skip_ws_and_comments(line.as_bytes(), 0)..];
    let code = code.strip_prefix("async ").unwrap_or(code);
    let declares = code.starts_with("function ") || code.starts_with("function*");
    // `function f() {}()` is a call that continues the line above. A trailing
    // comment, which may hold a marker of its own, does not make it one.
    declares && readings(line).any(|code| code.trim_end_matches([';', ' ']).ends_with('}'))
}

#[cfg(test)]
mod tests {
    use super::module_candidates;

    #[test]
    fn a_line_full_of_comment_markers_does_not_multiply_the_script() {
        let code = format!("import p from 'p';\n{}", "1; //".repeat(4096));
        assert!(module_candidates(&code).len() < 32);
    }
}
