//! Structured diagnostics for failed builds (spec §1.6): `check` and failed
//! `commit`/`ship` deploys return parsed diagnostics alongside the log tail
//! instead of raw text alone.
//!
//! Each parser is a pure function over captured tool output, so the unit
//! tests run them against real-format samples with no toolchain. The
//! combined entry point tries every parser and caps the result; callers
//! attach it to failed outcomes only.

use serde_json::json;
use serde_json::Value;

/// One agent-actionable build problem.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Diagnostic {
    pub file: String,
    pub line: Option<u64>,
    pub col: Option<u64>,
    pub code: Option<String>,
    pub severity: String,
    pub message: String,
    pub snippet: Option<String>,
}

impl Diagnostic {
    fn error(
        file: impl Into<String>,
        line: Option<u64>,
        col: Option<u64>,
        code: Option<String>,
        message: String,
    ) -> Self {
        Self::with_severity(file, line, col, code, "error".to_string(), message)
    }

    fn with_severity(
        file: impl Into<String>,
        line: Option<u64>,
        col: Option<u64>,
        code: Option<String>,
        severity: String,
        message: String,
    ) -> Self {
        Self {
            file: cap_len(&file.into(), MAX_FILE_LEN).to_string(),
            line,
            col,
            code,
            severity,
            message: cap_len(message.trim(), MAX_MESSAGE_LEN).to_string(),
            snippet: None,
        }
    }

    /// The lint rule inside a `plugin(rule)` code group: the group is the
    /// rule agents look up, not the plugin that reported it. Callers split
    /// the row on `"): "`, so the code may or may not keep its closing
    /// paren; the rule is whatever follows the last `(`.
    fn lint_rule(code: &str) -> String {
        let rule = code.rsplit('(').next().unwrap_or(code);
        let rule = rule.strip_suffix(')').unwrap_or(rule);
        if rule.is_empty() {
            code.to_string()
        } else {
            rule.to_string()
        }
    }

    /// The JSON shape agents receive.
    pub fn json(&self) -> Value {
        let mut out = json!({
            "file": self.file,
            "severity": self.severity,
            "message": self.message,
        });
        if let Some(line) = self.line {
            out["line"] = json!(line);
        }
        if let Some(col) = self.col {
            out["col"] = json!(col);
        }
        if let Some(code) = &self.code {
            out["code"] = json!(code);
        }
        if let Some(snippet) = &self.snippet {
            out["snippet"] = json!(snippet);
        }
        out
    }
}

/// Most diagnostics one outcome carries; the rest stay in the log tail.
pub const MAX_DIAGNOSTICS: usize = 50;
/// Longest file path one diagnostic carries: hostile logs name absurd
/// files, and agents only need the tail.
const MAX_FILE_LEN: usize = 1024;
/// Longest message one diagnostic carries: a 256 KiB test name stays a
/// bounded row, and the full text stays in the log tail.
const MAX_MESSAGE_LEN: usize = 4096;

/// Cut `s` to `max` bytes at a UTF-8 boundary.
fn cap_len(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// True once a parser has filled its share: every parser stops here so a
/// hostile log cannot grow the row list (or its own per-line work).
fn full(out: &[Diagnostic]) -> bool {
    out.len() >= MAX_DIAGNOSTICS
}

/// Parse every supported tool's failures out of `log`.
pub fn parse_diagnostics(log: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    parse_tsc(&mut out, log);
    parse_oxlint_text(&mut out, log);
    parse_oxlint_agent(&mut out, log);
    parse_oxlint_json(&mut out, log);
    parse_esbuild(&mut out, log);
    parse_rolldown(&mut out, log);
    parse_bun_test(&mut out, log);
    parse_vitest(&mut out, log);
    // First-seen order is build order (install, build, typecheck, lint,
    // tests); keep it, dedup identical rows.
    let mut seen = std::collections::HashSet::new();
    out.retain(|d| {
        seen.insert(format!(
            "{}|{:?}|{:?}|{:?}|{}",
            d.file, d.line, d.col, d.code, d.message
        ))
    });
    out.truncate(MAX_DIAGNOSTICS);
    out
}

/// `tsc --noEmit`: `src/app.ts(12,34): error TS2322: message` and the
/// `src/app.ts:12:34 - error TS2322: message` pretty form.
fn parse_tsc(out: &mut Vec<Diagnostic>, log: &str) {
    for line in log.lines() {
        if full(out) {
            break;
        }
        let line = line.trim();
        // Pretty form first: `path:line:col - error TS1234: msg`.
        if let Some(d) = parse_tsc_pretty(line).or_else(|| parse_tsc_paren(line)) {
            out.push(d);
        }
    }
}

fn parse_tsc_pretty(line: &str) -> Option<Diagnostic> {
    let (loc, rest) = line.split_once(" - error ")?;
    let (file, line_no, col) = split_file_line_col(loc)?;
    let (code, message) = rest.split_once(": ")?;
    if !code.starts_with("TS") {
        return None;
    }
    Some(Diagnostic::error(
        file,
        Some(line_no),
        Some(col),
        Some(code.to_string()),
        message.to_string(),
    ))
}

fn parse_tsc_paren(line: &str) -> Option<Diagnostic> {
    let paren = line.find('(')?;
    let file = line[..paren].trim();
    if file.is_empty() || file.contains(' ') {
        return None;
    }
    let rest = &line[paren + 1..];
    let close = rest.find("): error ")?;
    let (line_no, col) = rest[..close].split_once(',')?;
    let after = &rest[close + 9..];
    let (code, message) = after.split_once(": ")?;
    if !code.starts_with("TS") {
        return None;
    }
    Some(Diagnostic::error(
        file,
        line_no.trim().parse().ok(),
        col.trim().parse().ok(),
        Some(code.to_string()),
        message.to_string(),
    ))
}

fn split_file_line_col(loc: &str) -> Option<(String, u64, u64)> {
    let loc = loc.trim();
    // `path:line:col` from the right: Windows drive letters never appear
    // in repo-relative sandbox paths, so two trailing numbers win.
    let mut parts = loc.rsplit(':');
    let col: u64 = parts.next()?.trim().parse().ok()?;
    let line_no: u64 = parts.next()?.trim().parse().ok()?;
    let file: Vec<&str> = parts.collect();

    let mut file = file.into_iter().rev().collect::<Vec<_>>().join(":");
    file = file.trim().to_string();
    if file.is_empty() || file.contains(' ') {
        return None;
    }
    Some((file, line_no, col))
}

/// A `╭─[path:line:col]` / `,─[path:line:col]` frame line (oxlint's
/// non-unicode form uses `,`; Rolldown frames pad spaces inside the
/// brackets). Returns the location, if it parses.
fn parse_bracket_loc(line: &str) -> Option<(String, u64, u64)> {
    let trimmed = line.trim();
    let bracket = trimmed
        .strip_prefix("╭─[")
        .or_else(|| trimmed.strip_prefix(",-["))?;
    let loc = bracket.strip_suffix(']')?;
    split_file_line_col(loc)
}

/// oxlint default output, one diagnostic per `×` (error) or `!`
/// (warning) row with its location on the following frame line:
///
/// ```text
///   × eslint(no-unused-vars): 'token' is defined but never used
///    ╭─[src/auth.ts:3:7]
///   ! eslint(no-unused-vars): Variable 'unused' is declared but never used.
///    ,-[pages/planted.ts:2:9]
/// ```
///
/// Rows without a `plugin(rule): message` shape (Vitest's `× test name`
/// summary lines, code frames) are not lint rows and are ignored.
fn parse_oxlint_text(out: &mut Vec<Diagnostic>, log: &str) {
    // (code, severity, message) awaiting its frame line.
    let mut pending: Option<(String, String, String)> = None;
    // Flush a location-less row: it still counts, file unknown.
    let flush = |out: &mut Vec<Diagnostic>, pending: &mut Option<(String, String, String)>| {
        if let Some((code, severity, message)) = pending.take() {
            out.push(Diagnostic::with_severity(
                "(unknown)",
                None,
                None,
                Some(code),
                severity,
                message,
            ));
        }
    };
    for line in log.lines() {
        if full(out) {
            break;
        }
        let trimmed = line.trim();
        let row = trimmed
            .strip_prefix('×')
            .or_else(|| trimmed.strip_prefix('x'))
            .map(|rest| (rest, "error"))
            .or_else(|| trimmed.strip_prefix('!').map(|rest| (rest, "warning")));
        if let Some((rest, severity)) = row {
            let rest = rest.trim();
            let Some((code, message)) = rest.split_once("): ") else {
                continue;
            };
            let code = code.trim_start_matches('(');
            if code.is_empty() || code.contains(' ') || code.contains(':') {
                continue;
            }
            flush(out, &mut pending);
            pending = Some((
                Diagnostic::lint_rule(code),
                severity.to_string(),
                message.to_string(),
            ));
            continue;
        }
        if pending.is_some() {
            if let Some((file, line_no, col)) = parse_bracket_loc(line) {
                if let Some((code, severity, message)) = pending.take() {
                    out.push(Diagnostic::with_severity(
                        file,
                        Some(line_no),
                        Some(col),
                        Some(code),
                        severity,
                        message,
                    ));
                    continue;
                }
            }
            // oxlint wraps a long message onto `│` rows before the frame. It
            // breaks at a hyphen without a space, and at a space otherwise.
            if let Some(rest) = trimmed
                .strip_prefix('│')
                .or_else(|| trimmed.strip_prefix('|'))
            {
                if let Some((_, _, message)) = pending.as_mut() {
                    if !message.ends_with('-') {
                        message.push(' ');
                    }
                    message.push_str(rest.trim());
                }
                continue;
            }
            flush(out, &mut pending);
        }
    }
    flush(out, &mut pending);
}

/// oxlint agent output (`-f agent`), one diagnostic per line:
///
/// ```text
/// pages/planted.ts:2:9: warning eslint(no-unused-vars): Variable 'unused' is declared but never used.
/// ```
fn parse_oxlint_agent(out: &mut Vec<Diagnostic>, log: &str) {
    for line in log.lines() {
        if full(out) {
            break;
        }
        let line = line.trim();
        let (loc, severity, rest) = match line.split_once(": warning ") {
            Some((loc, rest)) => (loc, "warning", rest),
            None => match line.split_once(": error ") {
                Some((loc, rest)) => (loc, "error", rest),
                None => continue,
            },
        };
        let Some((file, line_no, col)) = split_file_line_col(loc) else {
            continue;
        };
        let Some((code, message)) = rest.split_once("): ") else {
            continue;
        };
        let code = code.trim_start_matches('(');
        if code.is_empty() || code.contains(' ') || code.contains(':') {
            continue;
        }
        out.push(Diagnostic::with_severity(
            file,
            Some(line_no),
            Some(col),
            Some(Diagnostic::lint_rule(code)),
            severity.to_string(),
            message.to_string(),
        ));
    }
}

/// oxlint `--format=json`: `{"diagnostics": [{"message",
/// "severity": "Error"|"Warning", "labels": [{"filename", "span":
/// {"start": {"line", "column"}}}, ...], "code": {"value": "rule"}}]}`.
/// Only the first label locates the diagnostic.
fn parse_oxlint_json(out: &mut Vec<Diagnostic>, log: &str) {
    let start = match log.find("\"diagnostics\"") {
        Some(i) => i,
        None => return,
    };
    // The JSON block is the brace-balanced object around the key.
    let bytes = log.as_bytes();
    let mut depth = 0i64;
    let mut obj_start = None;
    for (i, b) in bytes.iter().enumerate().take(start + 1) {
        if *b == b'{' {
            if depth == 0 {
                obj_start = Some(i);
            }
            depth += 1;
        } else if *b == b'}' {
            depth -= 1;
        }
    }
    let Some(from) = obj_start else { return };
    let mut end = None;
    depth = 0;
    for (i, b) in bytes.iter().enumerate().skip(from) {
        if *b == b'{' {
            depth += 1;
        } else if *b == b'}' {
            depth -= 1;
            if depth == 0 {
                end = Some(i + 1);
                break;
            }
        }
    }
    let Some(end) = end else { return };
    let parsed: Value = match serde_json::from_str(&log[from..end]) {
        Ok(v) => v,
        Err(_) => return,
    };
    let diagnostics = parsed
        .get("diagnostics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for d in diagnostics {
        if full(out) {
            break;
        }
        let message = d
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if message.is_empty() {
            continue;
        }
        let severity = match d.get("severity").and_then(Value::as_str) {
            Some("Warning") => "warning",
            _ => "error",
        }
        .to_string();
        let code = d
            .get("code")
            .and_then(|c| c.get("value"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let label = d
            .get("labels")
            .and_then(Value::as_array)
            .and_then(|l| l.first());
        let (file, line, col) = match label {
            Some(l) => (
                l.get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("(unknown)")
                    .to_string(),
                l.get("span")
                    .and_then(|s| s.get("start"))
                    .and_then(|s| s.get("line"))
                    .and_then(Value::as_u64),
                l.get("span")
                    .and_then(|s| s.get("start"))
                    .and_then(|s| s.get("column"))
                    .and_then(Value::as_u64),
            ),
            None => ("(unknown)".to_string(), None, None),
        };
        out.push(Diagnostic {
            file,
            line,
            col,
            code,
            severity,
            message: message.trim().to_string(),
            snippet: None,
        });
    }
}

/// esbuild / Vite build errors: `✘ [ERROR] message` rows followed by a
/// `    file:line:col:` location line:
///
/// ```text
/// ✘ [ERROR] Could not resolve "missing-dep"
///     src/main.ts:3:7:
/// ```
fn parse_esbuild(out: &mut Vec<Diagnostic>, log: &str) {
    let mut pending: Option<String> = None;
    for line in log.lines() {
        if full(out) {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("✘ [ERROR]") {
            if let Some(message) = pending.take() {
                out.push(Diagnostic::error("(unknown)", None, None, None, message));
            }
            pending = Some(rest.trim().to_string());
            continue;
        }
        if pending.is_some() {
            // Location lines read `path:line:col:` with a trailing colon.
            let loc = trimmed.trim_end_matches(':');
            if let Some((file, line_no, col)) = split_file_line_col(loc) {
                out.push(Diagnostic::error(
                    file,
                    Some(line_no),
                    Some(col),
                    None,
                    pending.take().unwrap_or_default(),
                ));
            }
        }
    }
    if let Some(message) = pending.take() {
        out.push(Diagnostic::error("(unknown)", None, None, None, message));
    }
}

/// Rolldown / Vite 8 build errors (Vite+ `vp build`), captured non-TTY:
///
/// ```text
/// [UNRESOLVED_IMPORT] Could not resolve './planted-bad.ts' in pages/index.tsx
///    ╭─[ pages/index.tsx:55:8 ]
/// [builtin:vite-transform] Unexpected token
///    ╭─[ pages/planted-syn.ts:1:24 ]
/// Error: [vite+]: Rolldown failed to resolve import "@missing/dep-xyz" from "/tmp/app/pages/planted-bad.ts".
/// ```
///
/// `[plugin …]` wrapper lines just re-emit an inner error below them, so
/// they are ignored; so are bundler stack frames (`at … (file://…)`),
/// which point into Vite itself, never the app.
fn parse_rolldown(out: &mut Vec<Diagnostic>, log: &str) {
    let mut pending: Option<(String, Option<String>)> = None;
    // Flush a location-less row: it still counts, file unknown.
    let flush = |out: &mut Vec<Diagnostic>, pending: &mut Option<(String, Option<String>)>| {
        if let Some((message, code)) = pending.take() {
            out.push(Diagnostic::error("(unknown)", None, None, code, message));
        }
    };
    for line in log.lines() {
        if full(out) {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some((code, message)) = rest.split_once("] ") {
                let message = message.trim().to_string();
                if code == "UNRESOLVED_IMPORT" || code.starts_with("builtin:") {
                    flush(out, &mut pending);
                    pending = Some((message, Some(code.to_string())));
                    continue;
                }
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Error: [vite+]:") {
            let rest = rest.trim();
            let mut file: Option<String> = None;
            if let Some((_, from)) = rest.split_once(" from \"") {
                file = Some(
                    from.strip_suffix("\".")
                        .or_else(|| from.strip_suffix('"'))
                        .unwrap_or(from)
                        .to_string(),
                );
            }
            let code = if rest.contains("resolve import") || rest.contains("Could not resolve") {
                Some("UNRESOLVED_IMPORT".to_string())
            } else {
                None
            };
            match file {
                Some(f) => out.push(Diagnostic::error(f, None, None, code, rest.to_string())),
                None => out.push(Diagnostic::error(
                    "(unknown)",
                    None,
                    None,
                    code,
                    rest.to_string(),
                )),
            }
            continue;
        }
        if pending.is_some() {
            if let Some((file, line_no, col)) = parse_bracket_loc(line) {
                if let Some((message, code)) = pending.take() {
                    out.push(Diagnostic::error(
                        file,
                        Some(line_no),
                        Some(col),
                        code,
                        message,
                    ));
                    continue;
                }
            }
            // Code frames (`1 │ …`, `│ …`) and help lines belong to the
            // pending error; anything else ends it.
            let frame = trimmed.starts_with('│')
                || trimmed.starts_with("──")
                || trimmed.starts_with("Help:")
                || trimmed.starts_with('|')
                || trimmed
                    .split_once('│')
                    .is_some_and(|(n, _)| n.trim().chars().all(|c| c.is_ascii_digit()));
            if trimmed.is_empty() || frame {
                continue;
            }
            flush(out, &mut pending);
        }
    }
    flush(out, &mut pending);
}

/// A runner summary line, not a diagnostic: `error: Formatting issues
/// found`, `error: script "lint" exited with code 1`, `error: build
/// failed`. The real failures above them already parsed.
fn is_summary_error(message: &str) -> bool {
    message == "build failed"
        || message.starts_with("Formatting issues found")
        || (message.starts_with("script \"") && message.contains("exited with code"))
}

/// `bun test` failures: `error: <message>` rows with the failing file on a
/// preceding `(fail)` line:
///
/// ```text
/// (fail) my test > adds one [12.3ms]
/// error: expect(received).toBe(expected)
/// ```
///
/// The file comes from the most recent `path.test.*:` header line.
/// `error:` rows outside test output (runner summaries after the run)
/// are ignored.
fn parse_bun_test(out: &mut Vec<Diagnostic>, log: &str) {
    let mut file = "(unknown)".to_string();
    let mut in_test = false;
    let mut lines = log.lines().peekable();
    while let Some(line) = lines.next() {
        if full(out) {
            break;
        }
        let trimmed = line.trim();
        if trimmed.ends_with(".test.ts:")
            || trimmed.ends_with(".test.tsx:")
            || trimmed.ends_with(".test.js:")
        {
            file = trimmed.trim_end_matches(':').to_string();
            in_test = true;
            continue;
        }
        if trimmed.starts_with("(fail)") {
            in_test = true;
            continue;
        }
        if let Some(message) = trimmed.strip_prefix("error:") {
            let message = message.trim().to_string();
            if message.is_empty() || !in_test || is_summary_error(&message) {
                continue;
            }
            let mut snippet = None;
            if let Some(next) = lines.peek() {
                let next = next.trim();
                if next.starts_with("at ") {
                    snippet = Some(next.to_string());
                }
            }
            let mut d = Diagnostic::error(file.clone(), None, None, None, message);
            d.snippet = snippet;
            out.push(d);
        }
    }
}

/// Vitest failures, captured non-TTY:
///
/// ```text
///  FAIL  pages/planted.test.ts > planted fails
/// AssertionError: expected 2 to be 3 // Object.is equality
///  ❯ pages/planted.test.ts:2:45
/// ```
///
/// The `FAIL` line names the file and test; the `❯` line locates the
/// failure. `× test name` recap lines carry no location and are ignored.
fn parse_vitest(out: &mut Vec<Diagnostic>, log: &str) {
    let mut pending: Option<(String, String)> = None;
    let mut unlocated: Vec<usize> = Vec::new();
    for line in log.lines() {
        if full(out) {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("FAIL") {
            let rest = rest.trim();
            if let Some((file, test)) = rest.split_once(" > ") {
                let file = file.trim().to_string();
                if file.ends_with(".test.ts")
                    || file.ends_with(".test.tsx")
                    || file.ends_with(".test.js")
                    || file.ends_with(".test.jsx")
                {
                    pending = Some((file, test.trim().to_string()));
                    continue;
                }
            }
            pending = None;
            continue;
        }
        let Some((file, test)) = pending.as_ref() else {
            continue;
        };
        if let Some(message) = trimmed.strip_prefix("AssertionError:").or_else(|| {
            trimmed.strip_prefix("Error:").filter(|_| {
                !trimmed.starts_with("Error: Build failed")
                    && !trimmed.starts_with("Error: [vite+]")
            })
        }) {
            let message = message.trim();
            if message.is_empty() || is_summary_error(message) {
                continue;
            }
            out.push(Diagnostic::error(
                file.clone(),
                None,
                None,
                None,
                format!("{test}: {message}"),
            ));
            unlocated.push(out.len() - 1);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('❯') {
            let loc = rest.split_whitespace().next().unwrap_or("");
            if let Some((loc_file, line_no, col)) = split_file_line_col(loc) {
                if loc_file == *file {
                    for i in unlocated.drain(..) {
                        out[i].line = Some(line_no);
                        out[i].col = Some(col);
                    }
                }
            }
            continue;
        }
        // A new section (another failure header, the file recap, the
        // summary) ends this test's context; blank lines and code frames
        // (`1| …`, `2| …`) do not.
        if !trimmed.is_empty()
            && !trimmed.starts_with('│')
            && !trimmed
                .split_once('|')
                .is_some_and(|(n, _)| n.trim().chars().all(|c| c.is_ascii_digit()))
            && !trimmed.starts_with('-')
            && !trimmed.starts_with('+')
            && !trimmed.starts_with("at ")
        {
            pending = None;
            unlocated.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsc_paren_form_parses() {
        let log = "src/routes/index.tsx(12,34): error TS2322: Type 'number' is not assignable to type 'string'.\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "src/routes/index.tsx");
        assert_eq!(ds[0].line, Some(12));
        assert_eq!(ds[0].col, Some(34));
        assert_eq!(ds[0].code.as_deref(), Some("TS2322"));
        assert!(ds[0].message.contains("not assignable"));
    }

    #[test]
    fn tsc_pretty_form_parses() {
        let log =
            "src/lib/db.ts:7:3 - error TS2561: Object literal may only specify known properties.\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "src/lib/db.ts");
        assert_eq!(ds[0].line, Some(7));
        assert_eq!(ds[0].col, Some(3));
        assert_eq!(ds[0].code.as_deref(), Some("TS2561"));
    }

    #[test]
    fn oxlint_text_form_parses() {
        let log = "  × eslint(no-unused-vars): 'token' is defined but never used\n   ╭─[src/auth.ts:3:7]\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "src/auth.ts");
        assert_eq!(ds[0].line, Some(3));
        assert_eq!(ds[0].col, Some(7));
        assert!(ds[0].code.as_deref().unwrap().contains("no-unused-vars"));
    }

    #[test]
    fn oxlint_wrapped_message_keeps_its_location() {
        let log = "  × coatx(no-utility-classes): Classes \"flex\" look like Tailwind. See https://ryuzcorp.com/coatx/lint#no-utility-\n  │ classes\n   ╭─[lib/bad.tsx:3:14]\n 2 │ export const Bad = () => (\n";
        let out = parse_diagnostics(log);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].file, "lib/bad.tsx");
        assert_eq!(out[0].line, Some(3));
        assert!(
            out[0].message.ends_with("#no-utility-classes"),
            "{}",
            out[0].message
        );
    }

    #[test]
    fn oxlint_json_form_parses() {
        let log = r#"{"diagnostics": [{"message": "'x' is never reassigned. Use 'const' instead.", "severity": "Warning", "code": {"value": "prefer-const"}, "labels": [{"filename": "src/a.ts", "span": {"start": {"line": 4, "column": 5}}}]}]}"#;
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "src/a.ts");
        assert_eq!(ds[0].line, Some(4));
        assert_eq!(ds[0].severity, "warning");
        assert_eq!(ds[0].code.as_deref(), Some("prefer-const"));
    }

    #[test]
    fn esbuild_error_parses() {
        let log = "✘ [ERROR] Could not resolve \"missing-dep\"\n    src/main.ts:3:7:\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "src/main.ts");
        assert_eq!(ds[0].line, Some(3));
        assert!(ds[0].message.contains("missing-dep"));
    }

    #[test]
    fn bun_test_failure_parses() {
        let log = "src/lib/sum.test.ts:\n(fail) sum > adds [0.5ms]\nerror: expect(received).toBe(expected)\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "src/lib/sum.test.ts");
        assert!(ds[0].message.contains("toBe"));
    }

    #[test]
    fn oxlint_non_unicode_warning_parses() {
        // Captured non-TTY (`env -i`, piped): `!` marks the warning and
        // the frame line uses `,-[`.
        let log = "  ! eslint(no-unused-vars): Variable 'unused' is declared but never used. Unused variables should start with a '_'.\n   ,-[pages/planted.ts:2:9]\n 1 | export function f() {\n 2 |   const unused = 1;\n   :         ^^^|^^ \n   :            `-- 'unused' is declared here\n 3 |   return 2;\n   `----\n  help: Consider removing this declaration.\n\nFound 1 warning and 0 errors.\nFinished in 4ms on 1 file with 96 rules using 32 threads.\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "pages/planted.ts");
        assert_eq!(ds[0].line, Some(2));
        assert_eq!(ds[0].col, Some(9));
        assert_eq!(ds[0].code.as_deref(), Some("no-unused-vars"));
        assert_eq!(ds[0].severity, "warning");
    }

    #[test]
    fn oxlint_agent_format_parses() {
        // Captured with `oxlint -f agent`.
        let log = "pages/planted.ts:2:9: warning eslint(no-unused-vars): Variable 'unused' is declared but never used. Unused variables should start with a '_'. help: Consider removing this declaration.\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].file, "pages/planted.ts");
        assert_eq!(ds[0].line, Some(2));
        assert_eq!(ds[0].col, Some(9));
        assert_eq!(ds[0].code.as_deref(), Some("no-unused-vars"));
        assert_eq!(ds[0].severity, "warning");
    }

    #[test]
    fn vitest_failure_parses() {
        // Captured non-TTY (`vitest run`, piped).
        let log = " RUN  v5.1.2 /tmp/app\n\n ❯ pages/planted.test.ts (1 test | 1 failed) 4ms\n   × planted fails 4ms\n\n⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯\n\n FAIL  pages/planted.test.ts > planted fails\nAssertionError: expected 2 to be 3 // Object.is equality\n\n- Expected\n+ Received\n\n- 3\n+ 2\n\n ❯ pages/planted.test.ts:2:45\n      1| import { expect, test } from \"vitest\";\n      2| test(\"planted fails\", () => { expect(1 + 1).toBe(3); });\n       |                                             ^\n      3|\n\n\n Test Files  1 failed (1)\n      Tests  1 failed (1)\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].file, "pages/planted.test.ts");
        assert_eq!(ds[0].line, Some(2));
        assert_eq!(ds[0].col, Some(45));
        assert!(ds[0].message.contains("planted fails"), "{ds:?}");
        assert!(ds[0].message.contains("expected 2 to be 3"), "{ds:?}");
    }

    #[test]
    fn rolldown_unresolved_import_parses() {
        // Captured non-TTY (`vp build`, piped).
        let log = "✗ Build failed in 407ms\nerror during build:\n  Plugin: vite-plugin-cloudflare:build-output\n  Build failed with 1 error:\n  \n  Error: [vite+]: Rolldown failed to resolve import \"@missing/dep-xyz\" from \"/tmp/app/pages/planted-bad.ts\".\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].file, "/tmp/app/pages/planted-bad.ts");
        assert_eq!(ds[0].code.as_deref(), Some("UNRESOLVED_IMPORT"));
    }

    #[test]
    fn rolldown_syntax_error_parses() {
        // Captured non-TTY (`vp build`, piped): the `[plugin …]`
        // wrapper re-emits the inner error and must not double it.
        let log = "✗ Build failed in 324ms\nerror during build:\n  Plugin: vite-plugin-cloudflare:build-output\n  Build failed with 2 errors:\n  \n  [UNRESOLVED_IMPORT] Could not resolve './planted-bad.ts' in pages/index.tsx\n      ╭─[ pages/index.tsx:55:8 ]\n       │\n   55 │ import \"./planted-bad.ts\";\n      │        ─────────┬────────  \n      │                 ╰────────── Module not found.\n  ────╯\n  \n  [plugin vite-plugin-pwa:build]\n  Error: Build failed with 1 error:\n  \n  [builtin:vite-transform] Unexpected token\n     ╭─[ pages/planted-syn.ts:1:24 ]\n     │\n   1 │ export const broken = (;\n     │                        ┬  \n  ───╯\n";
        let ds = parse_diagnostics(log);
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert_eq!(ds[0].file, "pages/index.tsx");
        assert_eq!(ds[0].line, Some(55));
        assert_eq!(ds[0].code.as_deref(), Some("UNRESOLVED_IMPORT"));
        assert_eq!(ds[1].file, "pages/planted-syn.ts");
        assert_eq!(ds[1].line, Some(1));
        assert_eq!(ds[1].col, Some(24));
    }

    #[test]
    fn cap_len_cuts_at_a_utf8_boundary() {
        assert_eq!(cap_len("abcdef", 4), "abcd");
        assert_eq!(cap_len("abc", 10), "abc");
        // 'é' is two bytes: cutting mid-char steps back, never panics.
        assert_eq!(cap_len("aébc", 2), "a");
        assert_eq!(cap_len("aébc", 3), "aé");
    }

    #[test]
    fn hostile_vitest_log_stays_fast_and_bounded() {
        let big_name = "t".repeat(256 * 1024);
        let mut log = format!(" FAIL  pages/big.test.ts > {big_name}\nAssertionError: boom\n");
        log.push_str(&"\n".repeat(256 * 1024));
        let start = std::time::Instant::now();
        let ds = parse_diagnostics(&log);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "hostile log took {elapsed:?}"
        );
        assert!(!ds.is_empty(), "the failure itself still parses");
        assert!(ds.len() <= MAX_DIAGNOSTICS);
        for d in &ds {
            assert!(d.file.len() <= MAX_FILE_LEN, "file capped");
            assert!(d.message.len() <= MAX_MESSAGE_LEN, "message capped");
            assert!(d.file == "pages/big.test.ts");
        }
    }

    #[test]
    fn runner_summaries_parse_to_nothing() {
        assert!(parse_diagnostics("error: Formatting issues found\n").is_empty());
        assert!(parse_diagnostics("error: script \"lint\" exited with code 1\n").is_empty());
        assert!(parse_diagnostics("src/lib/sum.test.ts:\n(fail) x > y [1ms]\nerror: nope\nerror: script \"test\" exited with code 1\n").len() == 1);
    }

    #[test]
    fn clean_log_parses_to_nothing() {
        assert!(parse_diagnostics("bun install ok\n✓ built in 1.2s\n 3 pass, 0 fail\n").is_empty());
    }
}
