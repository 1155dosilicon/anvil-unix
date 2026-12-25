//! Parsers that turn raw compiler, linker, test-runner and debugger output into
//! structured, agent-friendly data (1-based lines and columns everywhere).

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

/// Upper bound of diagnostics kept per run (the first ones matter most).
pub const MAX_DIAGNOSTICS: usize = 60;
const MAX_NOTES: usize = 8;
const MAX_FAILURE_MESSAGE: usize = 1_500;

/// Push a diagnostic while deduplicating and ensuring errors are never dropped
/// just because `MAX_DIAGNOSTICS` was already filled by warnings.
fn push_diagnostic(out: &mut Vec<CompilerDiagnostic>, diag: CompilerDiagnostic) -> Option<usize> {
    if let Some(idx) = out.iter().position(|o| o.same_place(&diag)) {
        return Some(idx);
    }
    if out.len() < MAX_DIAGNOSTICS {
        out.push(diag);
        return Some(out.len() - 1);
    }
    if diag.level == "error" {
        if let Some(evict) = out.iter().rposition(|o| o.level != "error") {
            out.remove(evict);
            out.push(diag);
            return Some(out.len() - 1);
        }
    }
    None
}

/// A machine-applicable edit suggested by the compiler (`rustc` suggestion or Clang fix-it).
///
/// Lines and columns are 1-based; `end_col` is exclusive (an insertion has
/// `line == end_line && col == end_col`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fix {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applicability: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompilerDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_col: Option<u32>,
    /// `error` or `warning` (notes are folded into `notes`).
    pub level: String,
    /// Error code (`E0308`), lint (`unused_variables`), warning flag
    /// (`-Wunused-variable`), clang-tidy check, `linker`, `driver` or `cmake`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    /// Label of the primary span (rustc), e.g. "expected `String`, found `i32`".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `help:` / `note:` lines attached to this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Suggested edits that fix this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<Fix>,
}

impl CompilerDiagnostic {
    fn new(level: &str, message: impl Into<String>) -> Self {
        Self {
            file: None,
            line: None,
            col: None,
            end_line: None,
            end_col: None,
            level: level.to_string(),
            code: None,
            message: message.into(),
            label: None,
            notes: Vec::new(),
            fixes: Vec::new(),
        }
    }

    fn same_place(&self, other: &Self) -> bool {
        self.file == other.file
            && self.line == other.line
            && self.col == other.col
            && self.level == other.level
            && self.message == other.message
    }

    pub(crate) fn push_note(&mut self, note: String) {
        if self.notes.len() < MAX_NOTES && !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    /// `file:line:col: message` (used in summaries).
    pub fn short(&self) -> String {
        self.short_rel(None)
    }

    /// [`Self::short`] with `file` relative to `base` when it lies inside it.
    pub fn short_rel(&self, base: Option<&Path>) -> String {
        let mut s = String::new();
        if let Some(f) = &self.file {
            let rel = base
                .and_then(|b| Path::new(f).strip_prefix(b).ok())
                .filter(|r| !r.as_os_str().is_empty())
                .map(|r| r.display().to_string());
            s.push_str(rel.as_deref().unwrap_or(f));
            if let Some(l) = self.line {
                s.push_str(&format!(":{l}"));
                if let Some(c) = self.col {
                    s.push_str(&format!(":{c}"));
                }
            }
            s.push_str(": ");
        }
        s.push_str(&self.message);
        if let Some(label) = &self.label {
            s.push_str(&format!(" ({label})"));
        }
        s
    }
}

/// Native POSIX spelling of a path.
pub fn native_path(p: &str) -> String {
    p.to_string()
}

/// Make a diagnostic path absolute: try each base directory and its ancestors
/// (Cargo reports paths relative to the *workspace* root, Ninja relative to the
/// build directory). Falls back to the first base when nothing exists on disk.
pub fn absolutize(name: &str, bases: &[&Path]) -> String {
    let p = Path::new(name);
    if p.is_absolute() || name.starts_with('<') {
        return native_path(name);
    }
    for base in bases {
        for anc in base.ancestors() {
            let candidate = anc.join(p);
            if candidate.exists() {
                return native_path(&candidate.display().to_string());
            }
        }
    }
    match bases.first() {
        Some(b) => native_path(&b.join(p).display().to_string()),
        None => native_path(name),
    }
}

/// Apply [`absolutize`] to every path in `diags`.
pub fn absolutize_diagnostics(diags: &mut [CompilerDiagnostic], bases: &[&Path]) {
    for d in diags {
        if let Some(f) = &d.file {
            d.file = Some(absolutize(f, bases));
        }
        for fix in &mut d.fixes {
            fix.file = absolutize(&fix.file, bases);
        }
    }
}

// ---------------------------------------------------------------------------
// Cargo / rustc JSON
// ---------------------------------------------------------------------------

fn span_u32(span: &Value, key: &str) -> Option<u32> {
    span.get(key).and_then(Value::as_u64).map(|n| n as u32)
}

fn span_file(span: &Value) -> Option<&str> {
    span.get("file_name").and_then(Value::as_str)
}

fn span_loc(span: &Value) -> String {
    format!(
        "{}:{}:{}",
        span_file(span).unwrap_or("?"),
        span_u32(span, "line_start").unwrap_or(0),
        span_u32(span, "column_start").unwrap_or(0)
    )
}

fn span_label(span: &Value) -> Option<&str> {
    span.get("label")
        .and_then(Value::as_str)
        .filter(|l| !l.trim().is_empty())
}

fn span_fix(span: &Value) -> Option<Fix> {
    let replacement = span.get("suggested_replacement").and_then(Value::as_str)?;
    Some(Fix {
        file: span_file(span)?.to_string(),
        line: span_u32(span, "line_start")?,
        col: span_u32(span, "column_start")?,
        end_line: span_u32(span, "line_end")?,
        end_col: span_u32(span, "column_end")?,
        replacement: replacement.to_string(),
        applicability: span
            .get("suggestion_applicability")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// One rustc `compiler-message` → diagnostic with label, help/note lines and fixes.
pub fn parse_rustc_message(msg: &Value) -> Option<CompilerDiagnostic> {
    let level = msg.get("level").and_then(Value::as_str).unwrap_or("info");
    if level == "failure-note" {
        return None;
    }
    let level = if level.starts_with("error") { "error" } else { level };
    let mut d = CompilerDiagnostic::new(level, msg.get("message").and_then(Value::as_str).unwrap_or(""));
    d.code = msg.pointer("/code/code").and_then(Value::as_str).map(str::to_string);

    let spans: &[Value] = msg.get("spans").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let primary = spans
        .iter()
        .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| spans.first());
    if let Some(p) = primary {
        d.file = span_file(p).map(str::to_string);
        d.line = span_u32(p, "line_start");
        d.col = span_u32(p, "column_start");
        d.end_line = span_u32(p, "line_end");
        d.end_col = span_u32(p, "column_end");
        d.label = span_label(p).map(str::to_string);
    }
    for s in spans {
        if let Some(fix) = span_fix(s) {
            d.fixes.push(fix);
        }
        let is_primary = s.get("is_primary").and_then(Value::as_bool) == Some(true);
        if !is_primary {
            if let Some(label) = span_label(s) {
                d.push_note(format!("note: {label} ({})", span_loc(s)));
            }
        }
    }

    let children: &[Value] = msg.get("children").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    for child in children {
        let clevel = child.get("level").and_then(Value::as_str).unwrap_or("note");
        let cmsg = child.get("message").and_then(Value::as_str).unwrap_or("").trim();
        let cspans: &[Value] = child.get("spans").and_then(Value::as_array).map_or(&[], Vec::as_slice);
        let fixes: Vec<Fix> = cspans.iter().filter_map(span_fix).collect();
        let mut note = format!("{clevel}: {cmsg}");
        if let [only] = fixes.as_slice() {
            if !only.replacement.contains('\n') && only.replacement.len() <= 120 {
                note.push_str(&format!(": `{}`", only.replacement));
            }
        } else if fixes.is_empty() {
            if let Some(s) = cspans.first() {
                let same_spot = span_file(s) == d.file.as_deref() && span_u32(s, "line_start") == d.line;
                if !same_spot {
                    note.push_str(&format!(" ({})", span_loc(s)));
                }
            }
        }
        if !cmsg.is_empty() {
            d.push_note(note);
        }
        d.fixes.extend(fixes);
    }
    d.fixes.dedup();
    if d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed") {
        let mut combined = d.message.clone();
        for n in &d.notes {
            combined.push('\n');
            combined.push_str(n);
        }
        for hint in linker_error_hints(&combined) {
            d.push_note(hint);
        }
    }
    Some(d)
}

/// Parse Cargo `--message-format=json*` lines into structured diagnostics, returning
/// them with every non-Cargo line (test harness output, program output) preserved.
pub fn parse_cargo_json_diagnostics(raw: &str) -> (Vec<CompilerDiagnostic>, String) {
    let mut diags: Vec<CompilerDiagnostic> = Vec::new();
    let mut non_json_lines = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            if !trimmed.is_empty() {
                non_json_lines.push(line.trim_end_matches('\r'));
            }
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            non_json_lines.push(line.trim_end_matches('\r'));
            continue;
        };
        match val.get("reason").and_then(Value::as_str) {
            Some("compiler-message") => {}
            Some("compiler-artifact" | "build-script-executed" | "build-finished") => continue,
            _ => {
                // Not a Cargo JSON message (e.g. JSON printed by a test): preserve in stdout.
                non_json_lines.push(line.trim_end_matches('\r'));
                continue;
            }
        }
        let Some(diag) = val.get("message").and_then(parse_rustc_message) else {
            continue;
        };
        // Summary lines ("aborting due to 2 previous errors", "N warnings emitted") add nothing.
        if diag.file.is_none()
            && (diag.message.starts_with("aborting due to")
                || diag.message.ends_with("warning emitted")
                || diag.message.ends_with("warnings emitted"))
        {
            continue;
        }
        push_diagnostic(&mut diags, diag);
    }

    (diags, non_json_lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Clang / clang-tidy / lld / CMake text output
// ---------------------------------------------------------------------------

/// Split a trailing ` [-Wflag]` / ` [check-name]` off a Clang message.
fn split_flag(msg: &str) -> (&str, Option<String>) {
    let msg = msg.trim();
    if let Some(open) = msg.rfind(" [") {
        if msg.ends_with(']') {
            let inner = &msg[open + 2..msg.len() - 1];
            if !inner.is_empty() && !inner.contains(' ') {
                // `-Werror,-Wunused-variable` → `-Wunused-variable`
                let code = inner.rsplit(',').next().unwrap_or(inner);
                return (msg[..open].trim_end(), Some(code.to_string()));
            }
        }
    }
    (msg, None)
}

/// `<file>:<line>[:<col>]: <level>: <message>`
fn parse_clang_line(line: &str) -> Option<CompilerDiagnostic> {
    for level in ["fatal error", "error", "warning", "note"] {
        let marker = format!(": {level}: ");
        let Some((lhs, rhs)) = line.split_once(&marker) else {
            continue;
        };
        // lhs is `<file>:<line>:<col>` or `<file>:<line>`; the file may itself
        // contain ':' (Windows `C:\...`), so peel numbers off the right only.
        let Some((rest, last)) = lhs.rsplit_once(':') else {
            continue;
        };
        let Ok(last) = last.trim().parse::<u32>() else {
            continue;
        };
        let with_line = rest
            .rsplit_once(':')
            .and_then(|(file, l)| Some((file, l.trim().parse::<u32>().ok()?)));
        let (file, line_no, col_no) = match with_line {
            Some((file, l)) if !file.is_empty() => (file, l, Some(last)),
            _ => (rest, last, None),
        };
        if file.trim().is_empty() {
            continue;
        }
        let (message, code) = split_flag(rhs);
        let mut d = CompilerDiagnostic::new(if level == "fatal error" { "error" } else { level }, message);
        d.file = Some(file.trim().to_string());
        d.line = Some(line_no);
        d.col = col_no;
        d.code = code;
        return Some(d);
    }
    None
}

/// `ld.lld: error: undefined symbol: foo`, `/usr/bin/clang++: error: no such file or directory: 'x.cpp'`, `nasm: fatal: ...`.
fn parse_tool_line(line: &str) -> Option<CompilerDiagnostic> {
    for level in ["fatal", "error", "warning"] {
        let marker = format!(": {level}: ");
        let Some((tool, msg)) = line.trim().split_once(&marker) else {
            continue;
        };
        let simple = !tool.is_empty()
            && tool
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/'))
            && !tool.ends_with('/');
        if !simple {
            continue;
        }
        let base = tool.rsplit('/').next().unwrap_or(tool);
        if base.is_empty() || !base.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        // Avoid matching source filenames that somehow slipped past `parse_clang_line`.
        let lower = base.to_ascii_lowercase();
        if matches!(
            lower.rsplit_once('.').map(|(_, ext)| ext),
            Some("c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "hh" | "rs" | "s" | "asm")
        ) {
            continue;
        }
        let code = if is_linker_name(&lower) { "linker" } else { "driver" };
        let norm_level = if level == "fatal" { "error" } else { level };
        let mut d = CompilerDiagnostic::new(norm_level, msg.trim());
        d.code = Some(code.to_string());
        return Some(d);
    }
    None
}

fn is_linker_name(lower_basename: &str) -> bool {
    !lower_basename.starts_with("clang")
        && (lower_basename == "ld"
            || lower_basename.starts_with("ld.")
            || lower_basename.ends_with("-ld")
            || lower_basename.contains("lld")
            || lower_basename == "mold")
}

fn is_ld_prefix(prefix: &str) -> bool {
    let p = prefix.trim();
    if p.is_empty() || p.contains(' ') {
        return false;
    }
    let base = p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
    is_linker_name(&base)
}

/// Extract optional `(file, line)` from a GNU `ld` location prefix like
/// `/path/main.c:5:(.text+0x15)` or `main.c:(.text+0x15)` or `(.text+0x15)`.
fn parse_gnu_ld_loc(loc: &str) -> (Option<String>, Option<u32>, Option<String>) {
    let loc = loc.trim().trim_end_matches(':');
    // Strip trailing `:(section+0x...)` or `(section+0x...)`.
    let before_sec = if let Some(idx) = loc.rfind(":(") {
        &loc[..idx]
    } else if loc.starts_with('(') && loc.ends_with(')') {
        ""
    } else {
        loc
    };
    let before_sec = before_sec.trim();
    if before_sec.is_empty() {
        return (None, None, None);
    }
    if let Some((f, l)) = before_sec.rsplit_once(':') {
        if let Ok(line_no) = l.trim().parse::<u32>() {
            let f = f.trim();
            if !f.is_empty() && !f.ends_with(".o") && !f.contains('(') {
                return (Some(f.to_string()), Some(line_no), None);
            }
        }
    }
    if before_sec.ends_with(".o") || before_sec.contains(".a(") || before_sec.contains('(') {
        return (None, None, Some(format!("in {before_sec}")));
    }
    (Some(before_sec.to_string()), None, None)
}

enum GnuLdLine {
    Context(String),
    Note(String),
    Diag(CompilerDiagnostic),
}

/// Parse GNU `ld` (and `x86_64-*-ld`) lines which do not use `: error: `.
fn parse_gnu_ld_line(line: &str) -> Option<GnuLdLine> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Check `undefined reference` / `multiple definition` BEFORE `first defined here`
    // because GNU ld often emits `multiple definition of 'x'; b.o: first defined here` on one line.
    for needle in [": undefined reference to ", ": multiple definition of "] {
        if let Some((lhs, rhs)) = trimmed.split_once(needle) {
            let msg_head = needle.trim_start_matches(": ");
            let message = format!("{msg_head}{}", rhs.trim());
            let mut loc_part = lhs.trim();
            let mut extra_note = None;
            if let Some((prefix, rest)) = loc_part.split_once(": ") {
                if is_ld_prefix(prefix) {
                    loc_part = rest.trim();
                    if let Some((ctx, after)) = loc_part.split_once(": in function ") {
                        if let Some((fn_part, tail)) = after.split_once("': ") {
                            extra_note = Some(format!("{ctx}: in function {fn_part}'"));
                            loc_part = tail.trim();
                        }
                    }
                }
            }
            let (file, line_no, loc_note) = parse_gnu_ld_loc(loc_part);
            let mut d = CompilerDiagnostic::new("error", message);
            d.code = Some("linker".into());
            d.file = file;
            d.line = line_no;
            if let Some(n) = extra_note {
                d.push_note(n);
            }
            if let Some(n) = loc_note {
                d.push_note(n);
            }
            return Some(GnuLdLine::Diag(d));
        }
    }

    // `foo.c:12: first defined here`
    if let Some((loc, _)) = trimmed.split_once(": first defined here") {
        let loc = loc.trim();
        let note = if loc.is_empty() {
            "first defined here".to_string()
        } else {
            format!("first defined here ({loc})")
        };
        return Some(GnuLdLine::Note(note));
    }

    // Lines prefixed directly with `/usr/bin/ld: ...`
    if let Some((prefix, rest)) = trimmed.split_once(": ") {
        if is_ld_prefix(prefix) {
            let rest = rest.trim();
            if rest.contains(": in function ") && rest.ends_with(':') {
                return Some(GnuLdLine::Context(rest.trim_end_matches(':').to_string()));
            }
            let lower = rest.to_ascii_lowercase();
            if lower.contains(": warning:") || lower.starts_with("warning:") {
                let msg = rest.strip_prefix("warning:").unwrap_or(rest).trim();
                let mut d = CompilerDiagnostic::new("warning", msg);
                d.code = Some("linker".into());
                return Some(GnuLdLine::Diag(d));
            }
            let is_ld_err = lower.starts_with("cannot find ")
                || lower.starts_with("cannot open ")
                || lower.starts_with("error adding symbols")
                || lower.starts_with("final link failed")
                || lower.starts_with("unrecognised ")
                || lower.starts_with("unrecognized ")
                || lower.starts_with("dso missing")
                || lower.contains("relocation ")
                || lower.contains("undefined reference to ")
                || lower.contains("multiple definition of ");
            if is_ld_err {
                let mut d = CompilerDiagnostic::new("error", rest);
                d.code = Some("linker".into());
                return Some(GnuLdLine::Diag(d));
            }
        }
    }

    None
}

/// Undo LLVM's `write_escaped` (`\\`, `\"`, `\n`, `\t`).
fn unescape_c(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `fix-it:"C:\\src\\a.cpp":{7:5-7:17}:"replacement"` (from `-fdiagnostics-parseable-fixits`).
fn parse_fixit_line(line: &str) -> Option<Fix> {
    let rest = line.trim().strip_prefix("fix-it:\"")?;
    let (file, rest) = rest.split_once("\":{")?;
    let (range, rest) = rest.split_once("}:\"")?;
    let (start, end) = range.split_once('-')?;
    let (l1, c1) = start.split_once(':')?;
    let (l2, c2) = end.split_once(':')?;
    let replacement = unescape_c(rest.strip_suffix('"')?);
    Some(Fix {
        file: unescape_c(file),
        line: l1.parse().ok()?,
        col: c1.parse().ok()?,
        end_line: l2.parse().ok()?,
        end_col: c2.parse().ok()?,
        replacement,
        applicability: None,
    })
}

/// `CMake Error at CMakeLists.txt:4 (add_executable):` → (level, file, line).
fn parse_cmake_header(line: &str) -> Option<(&'static str, Option<String>, Option<u32>)> {
    let (level, rest) = match line.strip_prefix("CMake Error") {
        Some(r) => ("error", r),
        None => ("warning", line.strip_prefix("CMake Warning")?),
    };
    // `CMake Warning (dev) at ...`
    let rest = rest.trim_start_matches(" (dev)").trim_start_matches(" (deprecated)");
    if let Some(loc) = rest.strip_prefix(" at ") {
        let loc = loc.split(" (").next().unwrap_or(loc).trim_end_matches(':');
        if let Some((file, l)) = loc.rsplit_once(':') {
            return Some((level, Some(file.to_string()), l.trim().parse().ok()));
        }
        return Some((level, Some(loc.to_string()), None));
    }
    Some((level, None, None))
}

/// `referenced by C:/x/main.o:(main)` → backslashes in the path part only
/// (symbol names such as `operator/` keep their slashes).
fn native_linker_note(note: &str) -> String {
    match note.split_once(":(") {
        Some((path, sym)) => format!("{}:({sym}", native_path(path)),
        None => native_path(note),
    }
}

/// Parse Clang, GCC, clang-tidy, GNU ld, lld, mold, compiler drivers and CMake messages.
/// Notes and fix-its are attached to the diagnostic they belong to; duplicates (the same
/// header warning in several translation units) are dropped.
pub fn parse_clang_diagnostics(raw: &str) -> Vec<CompilerDiagnostic> {
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut last: Option<usize> = None;
    let mut ld_context: Option<String> = None;
    let lines: Vec<&str> = raw.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(fix) = parse_fixit_line(line) {
            if let Some(idx) = last {
                if !out[idx].fixes.contains(&fix) {
                    out[idx].fixes.push(fix);
                }
            }
            continue;
        }
        if let Some((level, file, line_no)) = parse_cmake_header(line) {
            ld_context = None;
            // The message is the following indented block (until a non-indented line).
            let inline = line.split_once("):").map(|(_, m)| m.trim()).unwrap_or("");
            let inline = if inline.is_empty() {
                line.split_once(": ")
                    .map(|(_, m)| m.trim())
                    .filter(|_| file.is_none())
                    .unwrap_or("")
            } else {
                inline
            };
            let mut text: Vec<String> = Vec::new();
            if !inline.is_empty() {
                text.push(inline.to_string());
            }
            while i < lines.len() && (lines[i].starts_with(' ') || lines[i].trim().is_empty()) {
                if i + 1 < lines.len() && lines[i].trim().is_empty() && !lines[i + 1].starts_with(' ') {
                    break;
                }
                let t = lines[i].trim();
                if !t.is_empty() {
                    text.push(t.to_string());
                }
                i += 1;
            }
            let mut d = CompilerDiagnostic::new(level, text.join(" "));
            d.file = file;
            d.line = line_no;
            d.code = Some("cmake".into());
            last = push_diagnostic(&mut out, d);
            continue;
        }
        if let Some(d) = parse_clang_line(line) {
            ld_context = None;
            if d.level == "note" {
                if let Some(idx) = last {
                    let loc = match (&d.file, d.line) {
                        (Some(f), Some(l)) => format!(
                            " ({}:{l}{})",
                            native_path(f),
                            d.col.map(|c| format!(":{c}")).unwrap_or_default()
                        ),
                        _ => String::new(),
                    };
                    out[idx].push_note(format!("note: {}{loc}", d.message));
                }
                continue;
            }
            last = push_diagnostic(&mut out, d);
            continue;
        }
        if let Some(d) = parse_tool_line(line) {
            ld_context = None;
            last = push_diagnostic(&mut out, d);
            continue;
        }
        if let Some(ld_item) = parse_gnu_ld_line(line) {
            match ld_item {
                GnuLdLine::Context(ctx) => {
                    ld_context = Some(ctx);
                }
                GnuLdLine::Note(note) => {
                    if let Some(idx) = last {
                        if out[idx].code.as_deref() == Some("linker") {
                            out[idx].push_note(note);
                        }
                    }
                }
                GnuLdLine::Diag(mut d) => {
                    let attach_ctx =
                        d.message.starts_with("undefined reference") || d.message.starts_with("multiple definition");
                    if attach_ctx {
                        if let Some(ctx) = &ld_context {
                            d.push_note(ctx.clone());
                        }
                    } else {
                        ld_context = None;
                    }
                    last = push_diagnostic(&mut out, d);
                }
            }
            continue;
        }
        // `>>> referenced by main.o:(main)` continues an lld / mold error.
        if let Some(rest) = line.trim_start().strip_prefix(">>> ") {
            if let Some(idx) = last {
                if out[idx].code.as_deref() == Some("linker") {
                    out[idx].push_note(native_linker_note(rest.trim()));
                }
            }
        }
    }
    // Generic driver wrappers ("linker command failed", "ld returned 1 exit status")
    // only repeat the real linker errors once we already parsed them.
    if out.iter().any(|d| d.code.as_deref() == Some("linker")) {
        out.retain(|d| {
            !(d.code.as_deref() == Some("driver")
                && (d.message.starts_with("linker command failed") || d.message.starts_with("ld returned ")))
        });
    }
    for d in &mut out {
        if d.code.as_deref() == Some("linker") {
            let mut combined = d.message.clone();
            for n in &d.notes {
                combined.push('\n');
                combined.push_str(n);
            }
            for hint in linker_error_hints(&combined) {
                d.push_note(hint);
            }
        }
    }
    out
}

/// Detect common Linux/Unix linker failure causes and return actionable hints.
pub fn linker_error_hints(text: &str) -> Vec<String> {
    let mut hints = Vec::new();
    let lower = text.to_ascii_lowercase();

    // 1. Missing `-l<lib>` shared/static library.
    if lower.contains("cannot find -l") || lower.contains("unable to find library -l") {
        hints.push(
            "hint: library not found: install the system `-dev`/`-devel` package, pass `-L<dir>`, or inspect flags with `pkg-config --libs <lib>`".into(),
        );
    }

    // 2. Common POSIX standard library flags omitted (`-lm`, `-pthread`, `-ldl`).
    let math_syms = [
        "`sin'", "`cos'", "`tan'", "`sqrt'", "`pow'", "`log'", "`exp'", "`floor'", "`ceil'", "`fabs'", " sin", " cos",
        " sqrt", " pow",
    ];
    if (lower.contains("undefined reference") || lower.contains("undefined symbol"))
        && math_syms.iter().any(|s| lower.contains(s))
    {
        hints.push("hint: math functions require linking libm (`-lm`) on Linux/Unix".into());
    }
    if (lower.contains("undefined reference") || lower.contains("undefined symbol"))
        && (lower.contains("pthread_") || lower.contains("sem_init") || lower.contains("sem_wait"))
    {
        hints.push("hint: POSIX threads require `-pthread`".into());
    }
    if (lower.contains("undefined reference") || lower.contains("undefined symbol"))
        && (lower.contains("dlopen") || lower.contains("dlsym") || lower.contains("dlclose"))
    {
        hints.push("hint: dynamic loader functions may require `-ldl`".into());
    }

    // 3. Static linking conflict with dynamic runtime / sanitizers (`_DYNAMIC`) or PIE/PIC mismatch.
    if lower.contains("_dynamic") && (lower.contains("undefined reference") || lower.contains("undefined symbol")) {
        hints.push(
            "hint: `_DYNAMIC` is undefined in `-static` builds: sanitizers (ASan/UBSan) and shared runtimes require dynamic linking (remove `-static` / `static_link: true`)".into(),
        );
    }
    if lower.contains("recompile with -fpic") || lower.contains("cannot be used when making a pie") {
        hints.push(
            "hint: object was built without position-independent code: compile with `-fPIC` or link with `-no-pie`"
                .into(),
        );
    }

    // 4. Output file cannot be written on Unix (`Permission denied`, `Text file busy`, `Is a directory`).
    if is_output_write_error(&lower) {
        if lower.contains("text file busy") {
            hints.push(
                "hint: output binary is currently running (`ETXTBSY`): stop the running process before relinking"
                    .into(),
            );
        } else if lower.contains("is a directory") {
            hints.push("hint: output path is an existing directory: choose a different `-o` / `output` path".into());
        } else {
            hints.push("hint: cannot write output file: check directory/file permissions (`chmod`/`ls -ld`) or stop any process holding the path".into());
        }
    }

    hints
}

/// True when linker output indicates the output binary could not be opened for writing on Unix.
pub fn is_output_write_error(lower: &str) -> bool {
    let open_err =
        lower.contains("cannot open output file") || lower.contains("failed to open") || lower.contains("cannot open ");
    let cause = lower.contains("permission denied")
        || lower.contains("text file busy")
        || lower.contains("read-only file system")
        || lower.contains("is a directory");
    open_err && cause
}

// ---------------------------------------------------------------------------
// Tests: libtest (cargo test) and CTest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestFailure {
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// What the test printed before failing (`println!` output).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TestSummary {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<TestFailure>,
}

fn clip(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.len() <= max {
        return t.to_string();
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &t[..end])
}

/// Number before `word` in `"... 3 passed; 1 failed; ..."`.
fn count_before(text: &str, word: &str) -> Option<u32> {
    let idx = text.find(word)?;
    text[..idx].split_whitespace().last()?.parse().ok()
}

/// `src\main.rs:8:30` → (file, line, col).
fn split_location(loc: &str) -> Option<(String, u32, Option<u32>)> {
    let loc = loc.trim().trim_end_matches(':');
    let (rest, last) = loc.rsplit_once(':')?;
    let last: u32 = last.parse().ok()?;
    match rest.rsplit_once(':') {
        Some((file, l)) if l.parse::<u32>().is_ok() && !file.is_empty() => {
            Some((file.to_string(), l.parse().ok()?, Some(last)))
        }
        _ => Some((rest.to_string(), last, None)),
    }
}

/// Parse libtest's human output (all test binaries of a `cargo test` run).
pub fn parse_libtest(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let (mut line_pass, mut line_fail, mut line_ignored) = (0u32, 0u32, 0u32);
    let mut saw_result = false;
    let mut saw_any = false;
    let mut failed_names: Vec<String> = Vec::new();
    let mut blocks: Vec<(String, Vec<&str>)> = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(rest) = line.strip_prefix("test result: ") {
            saw_result = true;
            summary.passed += count_before(rest, " passed").unwrap_or(0);
            summary.failed += count_before(rest, " failed").unwrap_or(0);
            summary.ignored += count_before(rest, " ignored").unwrap_or(0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some((name, status)) = rest.rsplit_once(" ... ") {
                saw_any = true;
                let status = status.trim();
                if status.starts_with("ok") {
                    line_pass += 1;
                } else if status.starts_with("FAILED") {
                    line_fail += 1;
                    failed_names.push(name.trim().to_string());
                } else if status.starts_with("ignored") {
                    line_ignored += 1;
                }
            }
            continue;
        }
        if let Some(name) = line.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")) {
            let mut body = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                if l.starts_with("---- ") || l == "failures:" || l.starts_with("test result: ") {
                    break;
                }
                body.push(l);
                i += 1;
            }
            blocks.push((name.to_string(), body));
        }
    }
    if !saw_any && !saw_result {
        return None;
    }
    if !saw_result {
        summary.passed = line_pass;
        summary.failed = line_fail;
        summary.ignored = line_ignored;
    }
    for name in failed_names {
        let body = blocks
            .iter()
            .position(|(n, _)| *n == name)
            .map(|pos| blocks.remove(pos).1)
            .unwrap_or_default();
        let mut failure = TestFailure {
            name: name.clone(),
            message: String::new(),
            file: None,
            line: None,
            col: None,
            output: None,
        };
        let panic_idx = body.iter().position(|l| l.contains("panicked at "));
        let mut msg_lines: Vec<&str> = Vec::new();
        if let Some(pi) = panic_idx {
            let printed = clip(&body[..pi].join("\n"), MAX_FAILURE_MESSAGE);
            if !printed.is_empty() {
                failure.output = Some(printed);
            }
            let after = body[pi].split_once("panicked at ").map(|(_, r)| r).unwrap_or("");
            // 1.73+: `panicked at src\main.rs:8:30:` + message lines.
            // Older: `panicked at 'msg', src/main.rs:8:30`.
            if let Some(stripped) = after.strip_prefix('\'') {
                if let Some((msg, loc)) = stripped.rsplit_once("', ") {
                    msg_lines.push(msg);
                    if let Some((f, l, c)) = split_location(loc) {
                        failure.file = Some(f);
                        failure.line = Some(l);
                        failure.col = c;
                    }
                }
            } else if let Some((f, l, c)) = split_location(after) {
                failure.file = Some(f);
                failure.line = Some(l);
                failure.col = c;
            }
            for l in &body[pi + 1..] {
                if l.starts_with("note: run with `RUST_BACKTRACE") || l.starts_with("stack backtrace:") {
                    break;
                }
                msg_lines.push(l);
            }
        } else {
            msg_lines.extend(body.iter().copied());
        }
        failure.message = clip(&msg_lines.join("\n"), MAX_FAILURE_MESSAGE);
        if failure.message.is_empty() {
            failure.message = "test failed (no output captured)".into();
        }
        summary.failures.push(failure);
    }
    Some(summary)
}

/// Parse `ctest --output-on-failure` output.
pub fn parse_ctest(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let mut saw_any = false;
    let is_test_line = |l: &str| -> Option<(String, String)> {
        let t = l.trim_start();
        let (counter, rest) = t.split_once(" Test ")?;
        let (n, m) = counter.split_once('/')?;
        if n.trim().parse::<u32>().is_err() || m.trim().parse::<u32>().is_err() {
            return None;
        }
        let rest = rest.trim_start().strip_prefix('#')?;
        let (_, rest) = rest.split_once(": ")?;
        let name_end = rest.find(" .").or_else(|| rest.find("***")).unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_string();
        let status = rest[name_end..].trim_start_matches([' ', '.']).trim();
        // Strip the trailing "0.01 sec".
        let status = status
            .rsplit_once("   ")
            .map(|(s, t)| if t.trim().ends_with("sec") { s } else { status })
            .unwrap_or(status)
            .trim()
            .to_string();
        Some((name, status))
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let Some((name, status)) = is_test_line(line) else {
            continue;
        };
        saw_any = true;
        let st = status.trim_start_matches('*');
        if st.starts_with("Passed") {
            summary.passed += 1;
            continue;
        }
        if st.contains("Disabled") || st.starts_with("Skipped") {
            summary.ignored += 1;
            continue;
        }
        summary.failed += 1;
        let mut output = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            let t = l.trim_start();
            if is_test_line(l).is_some()
                || t.starts_with("Start ")
                    && t[6..]
                        .split(':')
                        .next()
                        .is_some_and(|n| n.trim().parse::<u32>().is_ok())
                || t.contains("% tests passed")
            {
                break;
            }
            output.push(l);
            i += 1;
        }
        let out_text = output.join("\n");
        let message = if out_text.trim().is_empty() {
            st.trim_end_matches(char::is_whitespace).to_string()
        } else {
            format!("{st}\n{}", out_text.trim())
        };
        summary.failures.push(TestFailure {
            name,
            message: clip(&message, MAX_FAILURE_MESSAGE),
            file: None,
            line: None,
            col: None,
            output: None,
        });
    }
    saw_any.then_some(summary)
}

/// Parse `meson test --print-errorlogs` output into a structured [`TestSummary`].
pub fn parse_meson_test(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let mut saw_any = false;
    let mut failed_names: Vec<(String, String)> = Vec::new();
    let mut detail_blocks: Vec<(String, Vec<&str>)> = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let t = line.trim();
        // Match `1/3 test_name   OK   0.01s` or `2/3 bad_test   FAIL   0.02s   exit status 1`.
        if let Some((counter, rest)) = t.split_once(' ') {
            if let Some((n, m)) = counter.split_once('/') {
                if n.parse::<u32>().is_ok() && m.parse::<u32>().is_ok() {
                    let tokens: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(status_idx) = tokens.iter().position(|tok| {
                        matches!(
                            *tok,
                            "OK" | "EXPECTEDFAIL" | "FAIL" | "UNEXPECTEDPASS" | "TIMEOUT" | "SKIP" | "ERROR"
                        )
                    }) {
                        saw_any = true;
                        let name = tokens[..status_idx].join(" ");
                        let status = tokens[status_idx];
                        match status {
                            "OK" | "EXPECTEDFAIL" => summary.passed += 1,
                            "SKIP" => summary.ignored += 1,
                            _ => {
                                summary.failed += 1;
                                let extra = tokens[status_idx..].join(" ");
                                failed_names.push((name, extra));
                            }
                        }
                        continue;
                    }
                }
            }
        }
        // Detail blocks under `--print-errorlogs`: `▶ 2/3 bad_test ...`
        if let Some(rest) = t.strip_prefix("▶ ").or_else(|| t.strip_prefix("> ")) {
            let header = rest.trim();
            let mut body = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                let lt = l.trim();
                if lt.starts_with("▶ ")
                    || lt.starts_with("Summary of Failures:")
                    || lt.starts_with("Ok:")
                    || lt.starts_with("Full log written to")
                {
                    break;
                }
                if !lt.is_empty() && !lt.chars().all(|c| c == '─' || c == '-') {
                    body.push(l);
                }
                i += 1;
            }
            detail_blocks.push((header.to_string(), body));
        }
    }

    if !saw_any {
        return None;
    }
    for (name, status_line) in failed_names {
        let mut msg = status_line;
        if let Some(pos) = detail_blocks.iter().position(|(h, _)| h.contains(&name)) {
            let (_, body) = detail_blocks.remove(pos);
            let joined = body.join("\n");
            if !joined.trim().is_empty() {
                msg = format!("{msg}\n{}", joined.trim());
            }
        }
        summary.failures.push(TestFailure {
            name,
            message: clip(&msg, MAX_FAILURE_MESSAGE),
            file: None,
            line: None,
            col: None,
            output: None,
        });
    }
    Some(summary)
}

// ---------------------------------------------------------------------------
// Sanitizers, rustfmt, LLDB and GDB output
// ---------------------------------------------------------------------------

/// The `SUMMARY: AddressSanitizer: heap-buffer-overflow <file>:4:39 in main` line that
/// ASan/UBSan/LSan print last, without the `SUMMARY: ` prefix.
pub fn sanitizer_summary(stderr: &str) -> Option<String> {
    let summaries: Vec<(&str, &str)> = stderr
        .lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("SUMMARY: ")?;
            let (tool, _) = rest.split_once(": ")?;
            tool.ends_with("Sanitizer").then_some((tool, rest))
        })
        .collect();
    // A memory error (ASan & co.) ends the program and matters most: its last SUMMARY.
    // ASan prints `dir\sub/file.cpp`: make the path consistently native.
    if let Some((_, rest)) = summaries.iter().rev().find(|(t, _)| *t != "UndefinedBehaviorSanitizer") {
        return Some(clip(&native_path(rest), 300));
    }
    // UBSan reports and keeps going (exit code 0): its `file:line:col: runtime error: ...`
    // lines say more than `SUMMARY: ... undefined-behavior file:line`.
    let mut hits = stderr.lines().filter(|l| l.contains(": runtime error: "));
    if let Some(first) = hits.next() {
        let more = hits.count();
        let extra = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        return Some(clip(
            &format!("UndefinedBehaviorSanitizer: {}{extra}", native_path(first.trim())),
            300,
        ));
    }
    summaries.last().map(|(_, rest)| clip(&native_path(rest), 300))
}

/// Drop the bulky, low-value parts of ASan/LSan/TSan/MSan reports: the shadow-memory dump and its
/// legend, `=====` rulers, libc startup frames and `(BuildId: ...)` suffixes. The error, the
/// project's stack frames, allocation sites and the program's own output are kept.
/// `None` when `text` has no sanitizer report or nothing was dropped.
pub fn compact_sanitizer_report(text: &str) -> Option<String> {
    if !text.lines().any(|l| l.contains("Sanitizer: ")) {
        return None;
    }
    #[derive(PartialEq)]
    enum Block {
        None,
        Shadow,
        Legend,
    }
    let mut block = Block::None;
    let mut dropped = false;
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if line.starts_with("Shadow bytes around the buggy address") {
            block = Block::Shadow;
            dropped = true;
            continue;
        }
        if line.starts_with("Shadow byte legend") {
            block = Block::Legend;
            dropped = true;
            continue;
        }
        let in_block = match block {
            Block::None => false,
            Block::Shadow => line.starts_with("  0x") || line.starts_with("=>0x"),
            Block::Legend => line.starts_with("  "),
        };
        if in_block {
            dropped = true;
            continue;
        }
        block = Block::None;

        let t = line.trim();
        let ruler = t.len() >= 60 && t.bytes().all(|b| b == b'=');
        let is_frame = t.starts_with('#') && t.contains(" 0x");
        let startup_frame = is_frame
            && [" in __libc_start_call_main", " in __libc_start_main", " in _start "]
                .iter()
                .any(|f| t.contains(f));
        if ruler || startup_frame {
            dropped = true;
            continue;
        }
        match line.rfind(" (BuildId: ") {
            Some(at) if is_frame => {
                dropped = true;
                out.push_str(&line[..at]);
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    dropped.then_some(out)
}

/// First line of `texts` that reports an error (`Error: no checks enabled.`,
/// `error: ...`, `fatal ...`), for summaries of failures nothing else explains.
pub fn first_error_line(texts: &[&str]) -> Option<String> {
    texts.iter().flat_map(|t| t.lines()).find_map(|l| {
        let t = l.trim();
        let lower = t.to_ascii_lowercase();
        let is_error = lower.starts_with("error")
            || lower.starts_with("fatal")
            || lower.contains(": error")
            || lower.contains(": fatal");
        (is_error && t.len() > 5).then(|| clip(t, 200))
    })
}

/// Remove ANSI color/charset escapes (`ESC[31m`, `ESC(B`).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if n.is_ascii_alphabetic() {
                            break;
                        }
                    }
                    continue;
                }
                Some('(' | ')') => {
                    chars.next();
                    let _ = chars.next();
                    continue;
                }
                _ => {}
            }
        }
        out.push(c);
    }
    out
}

/// `Diff in <file>:16:` (rustfmt 1.8+) or `Diff in <file> at line 16:` (older).
fn parse_rustfmt_header(line: &str) -> Option<(String, u32)> {
    let rest = line.trim_end().strip_prefix("Diff in ")?.strip_suffix(':')?;
    if let Some((file, l)) = rest.rsplit_once(" at line ") {
        return Some((file.to_string(), l.trim().parse().ok()?));
    }
    let (file, l) = rest.rsplit_once(':')?;
    Some((file.to_string(), l.trim().parse().ok()?))
}

/// Parse `cargo fmt --check` output: one diagnostic per unformatted hunk, with the
/// diff in `notes`.
pub fn parse_rustfmt_check(stdout: &str) -> Vec<CompilerDiagnostic> {
    let text = strip_ansi(stdout);
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut diff: Vec<&str> = Vec::new();
    let flush = |out: &mut Vec<CompilerDiagnostic>, diff: &mut Vec<&str>| {
        if let Some(d) = out.last_mut() {
            if !diff.is_empty() {
                let mut text = diff.join("\n");
                if text.len() > MAX_FAILURE_MESSAGE {
                    let mut end = MAX_FAILURE_MESSAGE;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    text.push('…');
                }
                d.notes.push(format!("diff:\n{}", text.trim_end()));
            }
        }
        diff.clear();
    };
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        if let Some((file, line_no)) = parse_rustfmt_header(line) {
            flush(&mut out, &mut diff);
            if out.len() >= MAX_DIAGNOSTICS {
                break;
            }
            let mut d = CompilerDiagnostic::new("error", "code is not rustfmt-formatted (run rust_cargo action=fmt)");
            d.file = Some(native_path(&file));
            d.line = Some(line_no);
            d.code = Some("rustfmt".into());
            out.push(d);
        } else if !out.is_empty() {
            diff.push(line);
        }
    }
    flush(&mut out, &mut diff);
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Frame {
    pub index: u32,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LldbOutcome {
    pub launched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub backtrace: Vec<Frame>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved_breakpoints: Vec<String>,
}

/// `frame #0: 0x00007ff7 crash.exe`deref(p=0x0) at crash.cpp:2:28`
fn parse_frame(line: &str) -> Option<Frame> {
    let t = line.trim_start().trim_start_matches('*').trim_start();
    let rest = t.strip_prefix("frame #")?;
    let (idx, rest) = rest.split_once(':')?;
    let index: u32 = idx.trim().parse().ok()?;
    let rest = rest.trim();
    // Drop the address.
    let rest = match rest.split_once(' ') {
        Some((addr, r)) if addr.starts_with("0x") => r.trim(),
        _ => rest,
    };
    let (module, func_part) = match rest.split_once('`') {
        Some((m, f)) => (Some(m.trim().to_string()), f),
        None => (None, rest),
    };
    let (function, loc) = match func_part.rsplit_once(" at ") {
        Some((f, l)) => (f.trim(), Some(l.trim())),
        None => (func_part.trim(), None),
    };
    let mut frame = Frame {
        index,
        function: function.to_string(),
        module,
        file: None,
        line: None,
        col: None,
    };
    if let Some((f, l, c)) = loc.and_then(split_location) {
        frame.file = Some(f);
        frame.line = Some(l);
        frame.col = c;
    }
    Some(frame)
}

fn extract_lldb_bp_spec(cmd: &str) -> String {
    let rest = cmd.strip_prefix("(lldb) breakpoint set ").unwrap_or(cmd).trim();
    if let Some(after) = rest.strip_prefix("--name ") {
        return after.trim().trim_matches('"').to_string();
    }
    if let Some(after_file) = rest.strip_prefix("--file ") {
        if let Some((f, l)) = after_file.split_once(" --line ") {
            return format!("{}:{}", f.trim().trim_matches('"'), l.trim());
        }
    }
    rest.to_string()
}

/// Extract stop reason, exit status, backtrace and frame variables from an `lldb -b` transcript.
pub fn parse_lldb(transcript: &str) -> LldbOutcome {
    let mut out = LldbOutcome::default();
    let lines: Vec<&str> = transcript.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut frames: Vec<Frame> = Vec::new();
    let mut in_vars = false;
    let mut last_bp_spec: Option<String> = None;
    for line in &lines {
        let t = line.trim();
        if t.starts_with("(lldb) ") {
            if t.starts_with("(lldb) breakpoint set ") {
                last_bp_spec = Some(extract_lldb_bp_spec(t));
            } else {
                last_bp_spec = None;
            }
            in_vars = t == "(lldb) frame variable" || t.starts_with("(lldb) frame variable ");
            if in_vars {
                out.variables.clear();
            }
            continue;
        }
        if t.contains("no locations (pending)") || t.contains("Unable to resolve breakpoint to any actual locations") {
            let label = last_bp_spec.clone().unwrap_or_else(|| t.to_string());
            if !out.unresolved_breakpoints.contains(&label) {
                out.unresolved_breakpoints.push(label);
            }
            continue;
        }
        if t.starts_with("Process ") && (t.contains(" launched") || t.contains(" stopped")) {
            out.launched = true;
        }
        if let Some(rest) = t.split_once(" exited with status = ").map(|(_, r)| r) {
            out.launched = true;
            out.exit_status = rest.split_whitespace().next().and_then(|n| n.parse().ok());
            in_vars = false;
            continue;
        }
        if let Some((_, reason)) = t.split_once("stop reason = ") {
            out.stop_reason = Some(reason.trim().to_string());
            continue;
        }
        if let Some(frame) = parse_frame(line) {
            // The stop print repeats frame #0; a later backtrace replaces it.
            if frame.index == 0 {
                frames.clear();
            }
            frames.push(frame);
            continue;
        }
        if in_vars && !t.is_empty() && out.variables.len() < 40 {
            out.variables.push(t.to_string());
        }
    }
    out.backtrace = frames;
    out
}

/// Sentinel lines echoed by `debug_run` around `info args` / `info locals` in GDB batch mode.
pub const GDB_VARS_BEGIN: &str = "---ANVIL-VARS---";
pub const GDB_VARS_END: &str = "---ANVIL-END-VARS---";

/// Parse a GDB backtrace frame line:
/// `#0  helper (x=20) at /path/dbg.c:1`
/// `#1  0x0000555555555169 in main () at /path/dbg.c:2`
/// `#2  0x00007ffff7... in __libc_start_main () from /lib64/libc.so.6`
fn parse_gdb_frame(line: &str) -> Option<Frame> {
    let t = line.trim_start();
    let rest = t.strip_prefix('#')?;
    let (idx_str, rest) = rest.split_once(char::is_whitespace)?;
    let index: u32 = idx_str.parse().ok()?;
    let mut rest = rest.trim_start();
    if let Some((addr, after)) = rest.split_once(" in ") {
        if addr.trim().starts_with("0x") {
            rest = after.trim_start();
        }
    }
    let (rest, module) = match rest.rsplit_once(" from ") {
        Some((before, m)) => (before.trim_end(), Some(m.trim().to_string())),
        None => (rest, None),
    };
    let (function, loc) = match rest.rsplit_once(" at ") {
        Some((f, l)) => (f.trim(), Some(l.trim())),
        None => (rest.trim(), None),
    };
    if function.is_empty() {
        return None;
    }
    let mut frame = Frame {
        index,
        function: function.to_string(),
        module,
        file: None,
        line: None,
        col: None,
    };
    if let Some((f, l, c)) = loc.and_then(split_location) {
        frame.file = Some(f);
        frame.line = Some(l);
        frame.col = c;
    }
    Some(frame)
}

/// GDB prints `[Inferior 1 (process N) exited with code 01]` in octal (with leading `0`).
fn parse_gdb_exit_code(raw: &str) -> Option<i32> {
    let s = raw.trim().trim_end_matches(']');
    if let Some(oct) = s.strip_prefix('0').filter(|r| !r.is_empty()) {
        i32::from_str_radix(oct, 8).ok()
    } else {
        s.parse().ok()
    }
}

/// Extract stop reason, exit status, backtrace and frame variables from a `gdb --batch` transcript.
pub fn parse_gdb(transcript: &str) -> LldbOutcome {
    let mut out = LldbOutcome::default();
    let mut in_vars = false;
    for line in transcript.lines().map(|l| l.trim_end_matches('\r')) {
        let t = line.trim();
        if t == GDB_VARS_BEGIN {
            in_vars = true;
            out.variables.clear();
            continue;
        }
        if t == GDB_VARS_END {
            in_vars = false;
            continue;
        }
        if in_vars {
            if !t.is_empty()
                && t != "No arguments."
                && t != "No locals."
                && !t.starts_with("No frame selected")
                && out.variables.len() < 40
            {
                out.variables.push(t.to_string());
            }
            continue;
        }
        if t.starts_with("Starting program:") || t.starts_with("[Thread debugging using ") {
            out.launched = true;
            continue;
        }
        if t.starts_with("[Inferior ") {
            out.launched = true;
            if t.contains("exited normally") {
                out.exit_status = Some(0);
            } else if let Some((_, code)) = t.split_once("exited with code ") {
                out.exit_status = parse_gdb_exit_code(code);
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("Program received signal ") {
            out.launched = true;
            out.stop_reason = Some(format!("signal {rest}"));
            continue;
        }
        if let Some((bp_head, _)) = t.split_once(", ") {
            if bp_head.starts_with("Breakpoint ") {
                out.launched = true;
                out.stop_reason = Some(bp_head.to_ascii_lowercase());
                continue;
            }
        }
        if (t.starts_with("Function \"") && t.ends_with("not defined."))
            || t.starts_with("No source file named ")
            || (t.starts_with("No line ") && t.contains(" in file "))
        {
            if !out.unresolved_breakpoints.contains(&t.to_string()) {
                out.unresolved_breakpoints.push(t.to_string());
            }
            continue;
        }
        if let Some(frame) = parse_gdb_frame(line) {
            out.launched = true;
            if frame.index == 0 {
                out.backtrace.clear();
            }
            out.backtrace.push(frame);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Valgrind & strace structured parsers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValgrindOutcome {
    pub error_count: u32,
    pub summary: Option<String>,
    pub leak_summary: Vec<String>,
    pub diagnostics: Vec<CompilerDiagnostic>,
}

fn strip_valgrind_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("==")?;
    let (pid, after) = rest.split_once("==")?;
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(after.strip_prefix(' ').unwrap_or(after))
}

fn parse_valgrind_frame_loc(frame_line: &str) -> Option<(String, u32)> {
    let trimmed = frame_line.trim();
    if !trimmed.starts_with("at 0x") && !trimmed.starts_with("by 0x") {
        return None;
    }
    let open = trimmed.rfind('(')?;
    let close = trimmed.rfind(')')?;
    if close <= open + 1 {
        return None;
    }
    let inner = &trimmed[open + 1..close];
    if inner.starts_with("in ") || inner.contains("vg_replace_") || inner.contains("vg_preload_") {
        return None;
    }
    let (file, line_str) = inner.rsplit_once(':')?;
    let line_no: u32 = line_str.trim().parse().ok()?;
    if file.is_empty() {
        return None;
    }
    Some((file.trim().to_string(), line_no))
}

/// Parse Valgrind Memcheck log output into structured diagnostics, error count and leak summary.
pub fn parse_valgrind(log: &str) -> ValgrindOutcome {
    let mut out = ValgrindOutcome::default();
    let stripped: Vec<&str> = log
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(strip_valgrind_prefix)
        .collect();

    let mut i = 0;
    while i < stripped.len() {
        let line = stripped[i];
        i += 1;
        let t = line.trim();
        if t.is_empty()
            || t.starts_with("Memcheck,")
            || t.starts_with("Copyright ")
            || t.starts_with("Using Valgrind")
            || t.starts_with("Command:")
            || t.starts_with("Parent PID:")
            || t.starts_with("For lists of detected")
            || t.starts_with("Rerun with ")
            || t.starts_with("More than ")
            || t.starts_with("All heap blocks were freed")
        {
            continue;
        }
        if let Some(rest) = t.strip_prefix("ERROR SUMMARY: ") {
            out.summary = Some(rest.to_string());
            if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse::<u32>().ok()) {
                out.error_count = n;
            }
            continue;
        }
        if t == "HEAP SUMMARY:" {
            while i < stripped.len() && stripped[i].starts_with(' ') && !stripped[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        if t == "LEAK SUMMARY:" {
            while i < stripped.len() && stripped[i].starts_with(' ') && !stripped[i].trim().is_empty() {
                let lt = stripped[i].trim();
                if !lt.starts_with("suppressed:") && !lt.contains(": 0 bytes in 0 blocks") {
                    out.leak_summary.push(lt.to_string());
                }
                i += 1;
            }
            continue;
        }
        // Individual finding block starts at column 0 after `==PID== `.
        if !line.starts_with(' ') {
            let mut diag = CompilerDiagnostic::new("error", t);
            diag.code = Some("valgrind".into());
            while i < stripped.len() {
                let next = stripped[i];
                let nt = next.trim();
                if nt.is_empty() || !next.starts_with(' ') {
                    break;
                }
                if diag.file.is_none() {
                    if let Some((f, l)) = parse_valgrind_frame_loc(nt) {
                        diag.file = Some(f);
                        diag.line = Some(l);
                    }
                }
                diag.push_note(nt.to_string());
                i += 1;
            }
            if !diag.notes.is_empty() || t.starts_with("Process terminating") {
                push_diagnostic(&mut out.diagnostics, diag);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StraceReport {
    pub total_syscalls: usize,
    pub failed_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_syscalls: Vec<String>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub loader_probes_omitted: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub noise_omitted: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

const MAX_STRACE_FAILURES: usize = 25;

fn strip_strace_pid(line: &str) -> &str {
    let t = line.trim_start();
    if let Some(pos) = t.find(|c: char| !c.is_ascii_digit()) {
        if pos > 0 && t[pos..].starts_with(' ') {
            return t[pos..].trim_start();
        }
    }
    t
}

fn is_loader_noise_syscall(call: &str) -> bool {
    let is_probe_call = call.starts_with("openat(")
        || call.starts_with("statx(")
        || call.starts_with("newfstatat(")
        || call.starts_with("access(");
    call.contains("/etc/ld.so.preload")
        || call.contains("/etc/ld.so.nohwcap")
        || call.contains("glibc-hwcaps/")
        || (is_probe_call
            && call.contains("= -1 ENOENT")
            && (call.contains("/tls/") || call.contains(".so\"") || call.contains(".so.")))
}

/// Routine non-error Linux runtime probes and context-free `strace -f` resumed fragments.
fn is_benign_runtime_noise(call: &str) -> bool {
    call.starts_with("<... ")
        || (call.starts_with("ioctl(")
            && (call.contains("TCGETS") || call.contains("TIOCGWINSZ"))
            && call.contains("ENOTTY"))
        || (call.starts_with("lseek(") && call.contains("ESPIPE"))
        || (call.starts_with("readlink(") && call.contains("EINVAL"))
}

/// Parse `strace -f` log output into syscall counts, crash/notable signals, and failed syscalls.
pub fn parse_strace(log: &str) -> StraceReport {
    let mut rep = StraceReport::default();
    for raw in log.lines().map(|l| l.trim_end_matches('\r')) {
        let body = strip_strace_pid(raw).trim();
        if body.is_empty() || body.starts_with("+++ ") {
            continue;
        }
        if body.starts_with("--- ") && body.ends_with(" ---") {
            let inner = body.trim_start_matches("--- ").trim_end_matches(" ---").trim();
            let sig_name = inner.split_whitespace().next().unwrap_or("");
            if !matches!(sig_name, "SIGCHLD" | "SIGWINCH" | "SIGCONT") {
                let clipped = clip(inner, 180);
                if rep.signals.len() < 16 && !rep.signals.contains(&clipped) {
                    rep.signals.push(clipped);
                }
            }
            continue;
        }
        let is_syscall = (body.contains('(') || body.starts_with("<... ")) && body.contains(" = ");
        if is_syscall {
            rep.total_syscalls += 1;
            if let Some((_, rhs)) = body.rsplit_once(" = ") {
                let rhs = rhs.trim();
                if rhs.starts_with("-1 ") {
                    if is_loader_noise_syscall(body) {
                        rep.loader_probes_omitted += 1;
                        continue;
                    }
                    if is_benign_runtime_noise(body) {
                        rep.noise_omitted += 1;
                        continue;
                    }
                    rep.failed_count += 1;
                    if rep.failed_syscalls.len() < MAX_STRACE_FAILURES {
                        rep.failed_syscalls.push(clip(body, 220));
                    } else {
                        rep.truncated = true;
                    }
                }
            }
        }
    }
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_compiler_messages_with_label_help_and_fix() {
        let msg = serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error", "code": {"code": "E0308"}, "message": "mismatched types",
                "spans": [
                    {"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 21,
                     "column_end": 22, "is_primary": true, "label": "expected `String`, found `i32`"},
                    {"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 12,
                     "column_end": 18, "is_primary": false, "label": "expected due to this"}
                ],
                "children": [{
                    "level": "help", "message": "try using a conversion method",
                    "spans": [{"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 22,
                               "column_end": 22, "is_primary": true, "suggested_replacement": ".to_string()",
                               "suggestion_applicability": "MaybeIncorrect"}],
                    "children": []
                }]
            }
        });
        let sample = format!(
            "{{\"reason\":\"compiler-artifact\"}}\n{msg}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"
        );
        let (diags, rest) = parse_cargo_json_diagnostics(&sample);
        assert!(rest.is_empty());
        assert_eq!(diags.len(), 1);
        let d = &diags[0];
        assert_eq!(
            (d.file.as_deref(), d.line, d.col),
            (Some("src/main.rs"), Some(4), Some(21))
        );
        assert_eq!(d.code.as_deref(), Some("E0308"));
        assert_eq!(d.label.as_deref(), Some("expected `String`, found `i32`"));
        assert!(
            d.notes
                .iter()
                .any(|n| n == "help: try using a conversion method: `.to_string()`"),
            "{d:?}"
        );
        assert!(
            d.notes
                .iter()
                .any(|n| n.starts_with("note: expected due to this (src/main.rs:4:12)")),
            "{d:?}"
        );
        assert_eq!(d.fixes.len(), 1);
        assert_eq!(d.fixes[0].replacement, ".to_string()");
        assert_eq!((d.fixes[0].col, d.fixes[0].end_col), (22, 22));
        assert!(d.short().contains("mismatched types (expected `String`, found `i32`)"));
    }

    #[test]
    fn cargo_parser_drops_summaries_and_deduplicates() {
        let warn = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"code\":{\"code\":\"unused_variables\"},\"message\":\"unused variable: `x`\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":2,\"column_start\":9,\"is_primary\":true}],\"children\":[]}}\n";
        let summary = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"message\":\"1 warning emitted\",\"spans\":[],\"children\":[]}}\n";
        let sample = format!("{warn}{warn}{summary}running 1 test\n{{\"custom\":true}}\ntest works ... ok\n");
        let (diags, rest) = parse_cargo_json_diagnostics(&sample);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(
            rest.contains("running 1 test") && rest.contains("{\"custom\":true}"),
            "{rest}"
        );
    }

    #[test]
    fn errors_are_never_evicted_by_many_warnings() {
        let mut raw = String::new();
        for i in 1..=MAX_DIAGNOSTICS + 5 {
            raw.push_str(&format!(
                "{{\"reason\":\"compiler-message\",\"message\":{{\"level\":\"warning\",\"message\":\"w{i}\",\"spans\":[{{\"file_name\":\"src/lib.rs\",\"line_start\":{i},\"column_start\":1,\"is_primary\":true}}],\"children\":[]}}}}\n"
            ));
        }
        raw.push_str(
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"code\":{\"code\":\"E0425\"},\"message\":\"boom\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":999,\"column_start\":1,\"is_primary\":true}],\"children\":[]}}\n",
        );
        let (diags, _) = parse_cargo_json_diagnostics(&raw);
        assert_eq!(diags.len(), MAX_DIAGNOSTICS);
        assert!(
            diags.iter().any(|d| d.level == "error" && d.message == "boom"),
            "error must evict a trailing warning instead of being dropped"
        );

        let mut clang = String::new();
        for i in 1..=MAX_DIAGNOSTICS + 5 {
            clang.push_str(&format!("src/a.c:{i}:1: warning: unused {i} [-Wunused]\n"));
        }
        clang.push_str("src/a.c:999:1: error: undeclared identifier 'x'\n");
        let cdiags = parse_clang_diagnostics(&clang);
        assert_eq!(cdiags.len(), MAX_DIAGNOSTICS);
        assert!(
            cdiags
                .iter()
                .any(|d| d.level == "error" && d.message.contains("undeclared")),
            "clang error must not be dropped after MAX_DIAGNOSTICS warnings"
        );
    }

    #[test]
    fn parses_clang_lines_codes_notes_and_fixits() {
        let sample = concat!(
            "/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
            "    6 |     int unused = 5;\n",
            "/proj/main.c:12:5: error: use of undeclared identifier 'foo'; did you mean 'for'?\n",
            "fix-it:\"/proj/main.c\":{12:5-12:8}:\"for\"\n",
            "/proj/util.h:3:5: note: 'for' declared here\n",
            "/src/a.c:7: error: boom\n",
            "/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 3, "{diags:?}");
        assert_eq!(diags[0].code.as_deref(), Some("-Wunused-variable"));
        assert_eq!(diags[0].message, "unused variable 'unused'");
        assert_eq!(diags[1].file.as_deref(), Some("/proj/main.c"));
        assert_eq!(diags[1].fixes.len(), 1);
        assert_eq!(diags[1].fixes[0].replacement, "for");
        assert_eq!(diags[1].fixes[0].file, "/proj/main.c");
        assert_eq!(
            diags[1].notes,
            vec!["note: 'for' declared here (/proj/util.h:3:5)".to_string()]
        );
        assert_eq!((diags[2].line, diags[2].col), (Some(7), None));
    }

    #[test]
    fn parses_gnu_ld_lld_mold_and_driver_errors() {
        let lld_sample = concat!(
            "main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
            "/usr/bin/ld.lld: error: undefined symbol: add(int, int)\n",
            ">>> referenced by /tmp/main-ea6ae1.o:(main)\n",
            "\n",
            "mold: error: undefined symbol: greet()\n",
            ">>> referenced by main.o:(main)\n",
            "/usr/bin/clang-21: error: linker command failed with exit code 1 (use -v to see invocation)\n",
            "/usr/bin/clang++: error: no such file or directory: 'missing.cpp'\n",
            "ninja: build stopped: subcommand failed.\n",
        );
        let diags = parse_clang_diagnostics(lld_sample);
        assert_eq!(diags.len(), 4, "{diags:?}");
        assert_eq!(diags[1].code.as_deref(), Some("linker"));
        assert_eq!(diags[1].level, "error");
        assert_eq!(diags[1].message, "undefined symbol: add(int, int)");
        assert_eq!(
            diags[1].notes,
            vec!["referenced by /tmp/main-ea6ae1.o:(main)".to_string()]
        );
        assert_eq!(diags[2].code.as_deref(), Some("linker"));
        assert_eq!(diags[3].code.as_deref(), Some("driver"));
        assert!(diags.iter().all(|d| !d.message.starts_with("linker command failed")));

        // GNU ld (default Linux linker for gcc and clang).
        let gnu_ld_sample = concat!(
            "/usr/bin/ld: /tmp/main-abc123.o: in function `main':\n",
            "/work/app/main.c:7:(.text+0x15): undefined reference to `missing_fn'\n",
            "/usr/bin/ld: /tmp/a.o:(.text+0x0): multiple definition of `dup'; /tmp/b.o: first defined here\n",
            "/work/app/other.c:3: first defined here\n",
            "/usr/bin/ld: cannot find -lfoo: No such file or directory\n",
            "collect2: error: ld returned 1 exit status\n",
            "clang: error: linker command failed with exit code 1 (use -v to see invocation)\n",
        );
        let gdiags = parse_clang_diagnostics(gnu_ld_sample);
        assert_eq!(gdiags.len(), 3, "{gdiags:?}");
        assert_eq!(gdiags[0].code.as_deref(), Some("linker"));
        assert_eq!(gdiags[0].file.as_deref(), Some("/work/app/main.c"));
        assert_eq!(gdiags[0].line, Some(7));
        assert!(gdiags[0].message.contains("undefined reference to `missing_fn'"));
        assert!(gdiags[0].notes.iter().any(|n| n.contains("in function `main'")));
        assert!(gdiags[1].notes.iter().any(|n| n.contains("first defined here")));
        assert!(gdiags[2].message.contains("cannot find -lfoo"));
        assert!(gdiags[2].notes.iter().any(|n| n.contains("pkg-config")));
        assert!(gdiags.iter().all(|d| d.code.as_deref() == Some("linker")));
    }

    #[test]
    fn attaches_unix_linker_hints_without_windows_baggage() {
        let math = "/usr/bin/ld: /tmp/m.o: in function `main':\nm.c:(.text+0x10): undefined reference to `sin'\n";
        let d = parse_clang_diagnostics(math);
        assert!(d[0].notes.iter().any(|n| n.contains("-lm")), "{d:?}");

        let pth = "ld.lld: error: undefined symbol: pthread_create\n";
        let d = parse_clang_diagnostics(pth);
        assert!(d[0].notes.iter().any(|n| n.contains("-pthread")), "{d:?}");

        let dyn_sym = "(.text+0x52): undefined reference to `_DYNAMIC'\n";
        let d = parse_clang_diagnostics(dyn_sym);
        assert!(d[0].notes.iter().any(|n| n.contains("dynamic linking")), "{d:?}");

        let perm = "ld.lld: error: cannot open output file /tmp/out: Permission denied\n";
        let d = parse_clang_diagnostics(perm);
        assert!(d[0].notes.iter().any(|n| n.contains("permissions")), "{d:?}");
        assert!(!d[0]
            .notes
            .iter()
            .any(|n| n.contains("Windows Defender") || n.contains("Add-MpPreference")));

        let busy = "/usr/bin/ld: cannot open output file ./app: Text file busy\n";
        let d = parse_clang_diagnostics(busy);
        assert!(d[0].notes.iter().any(|n| n.contains("ETXTBSY")), "{d:?}");
    }

    #[test]
    fn parses_cmake_errors() {
        let sample = concat!(
            "-- Configuring incomplete, errors occurred!\n",
            "CMake Error at CMakeLists.txt:4 (add_executable):\n",
            "  Cannot find source file:\n",
            "\n",
            "    src/nope.cpp\n",
            "\n",
            "\n",
            "CMake Error: The source directory \"/tmp/x\" does not exist.\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert_eq!(diags[0].file.as_deref(), Some("CMakeLists.txt"));
        assert_eq!(diags[0].line, Some(4));
        assert_eq!(diags[0].message, "Cannot find source file: src/nope.cpp");
        assert_eq!(diags[1].message, "The source directory \"/tmp/x\" does not exist.");
    }

    #[test]
    fn absolutizes_relative_paths_against_bases_and_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let member = ws.join("member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("other/src")).unwrap();
        std::fs::write(ws.join("other/src/lib.rs"), "").unwrap();
        // Cargo reports `other/src/lib.rs` relative to the workspace root, not the member.
        let got = absolutize("other/src/lib.rs", &[&member]);
        assert_eq!(got, ws.join("other").join("src").join("lib.rs").display().to_string());
        assert_eq!(absolutize("/a/b.rs", &[&member]), "/a/b.rs");
        assert_eq!(
            absolutize("src/none.rs", &[&member]),
            member.join("src").join("none.rs").display().to_string()
        );
    }

    #[test]
    fn parses_libtest_failures_with_location() {
        let out = concat!(
            "running 3 tests\n",
            "test tests::ok_one ... ok\n",
            "test tests::t ... FAILED\n",
            "test tests::skip ... ignored\n",
            "\n",
            "failures:\n",
            "\n",
            "---- tests::t stdout ----\n",
            "computing 2 + 2\n",
            "thread 'tests::t' panicked at src/main.rs:8:30:\n",
            "assertion `left == right` failed\n",
            "  left: 4\n",
            " right: 5\n",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
            "\n",
            "\n",
            "failures:\n",
            "    tests::t\n",
            "\n",
            "test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
        );
        let s = parse_libtest(out).unwrap();
        assert_eq!((s.passed, s.failed, s.ignored), (1, 1, 1));
        assert_eq!(s.failures.len(), 1);
        let f = &s.failures[0];
        assert_eq!(f.name, "tests::t");
        assert_eq!(
            (f.file.as_deref(), f.line, f.col),
            (Some("src/main.rs"), Some(8), Some(30))
        );
        assert!(
            f.message.starts_with("assertion `left == right` failed"),
            "{}",
            f.message
        );
        assert!(f.message.contains("right: 5") && !f.message.contains("RUST_BACKTRACE"));
        assert_eq!(f.output.as_deref(), Some("computing 2 + 2"));
        assert!(parse_libtest("Compiling foo\n").is_none());
    }

    #[test]
    fn parses_ctest_output() {
        let out = concat!(
            "Test project /work/p/build\n",
            "    Start 1: ok_test\n",
            "1/3 Test #1: ok_test ..........................   Passed    0.01 sec\n",
            "    Start 2: bad\n",
            "2/3 Test #2: bad ..............................***Failed    0.02 sec\n",
            "expected 3 got 4\n",
            "    Start 3: crash\n",
            "3/3 Test #3: crash ............................***Exception: SegFault  0.01 sec\n",
            "\n",
            "33% tests passed, 2 tests failed out of 3\n",
        );
        let s = parse_ctest(out).unwrap();
        assert_eq!((s.passed, s.failed), (1, 2));
        assert_eq!(s.failures[0].name, "bad");
        assert!(s.failures[0].message.starts_with("Failed"), "{}", s.failures[0].message);
        assert!(s.failures[0].message.contains("expected 3 got 4"));
        assert_eq!(s.failures[1].name, "crash");
        assert!(
            s.failures[1].message.starts_with("Exception: SegFault"),
            "{:?}",
            s.failures[1]
        );
        assert!(parse_ctest("No tests were found!!!\n").is_none());
    }

    #[test]
    fn parses_lldb_and_gdb_linux_transcripts() {
        let t = concat!(
            "(lldb) target create \"./crash\"\n",
            "(lldb) run\n",
            "Process 7360 launched: '/tmp/crash' (x86_64)\n",
            "Process 7360 stopped\n",
            "* thread #1, name = 'crash', stop reason = signal SIGSEGV: address not mapped to object (fault address=0x0)\n",
            "    frame #0: 0x000055555555513c crash`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
            "(lldb) thread backtrace\n",
            "* thread #1, name = 'crash', stop reason = signal SIGSEGV: address not mapped to object (fault address=0x0)\n",
            "  * frame #0: 0x000055555555513c crash`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
            "    frame #1: 0x0000555555555169 crash`main at crash.cpp:3:64\n",
            "    frame #2: 0x00007ffff7decbfc libc.so.6`__libc_start_main + 23\n",
            "(lldb) frame variable\n",
            "(int *) p = 0x0000000000000000\n",
            "(lldb) quit\n",
        );
        let o = parse_lldb(t);
        assert!(o.launched);
        assert!(o.stop_reason.as_deref().unwrap().starts_with("signal SIGSEGV"));
        assert_eq!(o.backtrace.len(), 3);
        assert_eq!(o.backtrace[0].function, "deref(p=0x0000000000000000)");
        assert_eq!(o.backtrace[0].module.as_deref(), Some("crash"));
        assert_eq!(
            (o.backtrace[1].file.as_deref(), o.backtrace[1].line),
            (Some("crash.cpp"), Some(3))
        );
        assert_eq!(o.backtrace[2].file, None);
        assert_eq!(o.variables, vec!["(int *) p = 0x0000000000000000".to_string()]);

        let exited = parse_lldb("Process 1 launched: 'x'\nProcess 1 exited with status = 3 (0x00000003)\n");
        assert_eq!(exited.exit_status, Some(3));
        assert!(exited.backtrace.is_empty());

        // GDB crash + breakpoint + octal exit status.
        let gdb_crash = concat!(
            "[Thread debugging using libthread_db enabled]\n",
            "Program received signal SIGSEGV, Segmentation fault.\n",
            "0x000055555555513c in deref (p=0x0) at /tmp/crash.c:1\n",
            "#0  0x000055555555513c in deref (p=0x0) at /tmp/crash.c:1\n",
            "#1  0x0000555555555158 in main () at /tmp/crash.c:2\n",
            "---ANVIL-VARS---\n",
            "p = 0x0\n",
            "No locals.\n",
            "---ANVIL-END-VARS---\n",
        );
        let go = parse_gdb(gdb_crash);
        assert!(go.launched);
        assert!(go.stop_reason.as_deref().unwrap().contains("SIGSEGV"));
        assert_eq!(go.backtrace.len(), 2);
        assert_eq!(go.backtrace[0].file.as_deref(), Some("/tmp/crash.c"));
        assert_eq!(go.backtrace[0].line, Some(1));
        assert_eq!(go.variables, vec!["p = 0x0".to_string()]);

        let gdb_exit = parse_gdb("[Inferior 1 (process 9) exited with code 012]\n");
        assert!(gdb_exit.launched);
        assert_eq!(gdb_exit.exit_status, Some(10));
    }

    #[test]
    fn extracts_sanitizer_summaries_and_error_lines() {
        let asan = "==1==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n    #0 main\nSUMMARY: AddressSanitizer: heap-buffer-overflow /work/oob.cpp:4:39 in main\nShadow bytes\n==1==ABORTING";
        assert_eq!(
            sanitizer_summary(asan).as_deref(),
            Some("AddressSanitizer: heap-buffer-overflow /work/oob.cpp:4:39 in main")
        );
        assert_eq!(sanitizer_summary("SUMMARY: 3 tests passed"), None);
        let ubsan =
            "ub.c:6:5: runtime error: signed integer overflow: 2147483647 + 1 cannot be represented in type 'int'\n\
                     SUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:6:5 \n\
                     ub.c:7:13: runtime error: shift exponent 32 is too large for 32-bit type 'int'\n\
                     SUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:7:13 \n";
        assert_eq!(
            sanitizer_summary(ubsan).as_deref(),
            Some("UndefinedBehaviorSanitizer: ub.c:6:5: runtime error: signed integer overflow: 2147483647 + 1 cannot be represented in type 'int' (+1 more)")
        );
        let both = format!("{ubsan}SUMMARY: AddressSanitizer: heap-buffer-overflow a.c:1:2 in main\n");
        assert_eq!(
            sanitizer_summary(&both).as_deref(),
            Some("AddressSanitizer: heap-buffer-overflow a.c:1:2 in main")
        );

        let help = "USAGE: clang-tidy [options] <source0>\n  --checks=<string> - error checks";
        assert_eq!(
            first_error_line(&["Error: no checks enabled.\n", help]).as_deref(),
            Some("Error: no checks enabled.")
        );
        assert_eq!(first_error_line(&["Compiling x\nFinished"]), None);
    }

    #[test]
    fn parses_rustfmt_check_diffs() {
        let out = "Diff in /work/src/main.rs:16:\n mod tests {\n\u{1b}[31m-    fn a() { x(); }\n\u{1b}[0m\u{1b}(B\u{1b}[32m+    fn a() {\n\u{1b}[0m\u{1b}(B }\nDiff in /work/src/lib.rs at line 3:\n-x\n+y\n";
        let d = parse_rustfmt_check(out);
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].file.as_deref(), d[0].line, d[0].level.as_str()),
            (Some("/work/src/main.rs"), Some(16), "error")
        );
        assert_eq!(d[0].code.as_deref(), Some("rustfmt"));
        assert_eq!(
            d[0].notes,
            vec!["diff:\n mod tests {\n-    fn a() { x(); }\n+    fn a() {\n }".to_string()]
        );
        assert_eq!((d[1].file.as_deref(), d[1].line), (Some("/work/src/lib.rs"), Some(3)));
        assert!(parse_rustfmt_check("").is_empty());
    }

    #[test]
    fn parses_valgrind_strace_meson_nasm_and_unresolved_breakpoints() {
        let vg = concat!(
            "==4243== Memcheck, a memory error detector\n",
            "==4243== Invalid write of size 4\n",
            "==4243==    at 0x4001191: main (/work/t.c:3)\n",
            "==4243==  Address 0x4a5e050 is 0 bytes after a block of size 16 alloc'd\n",
            "==4243==    at 0x48487C4: malloc (vg_replace_malloc.c:446)\n",
            "==4243==    by 0x4001188: main (/work/t.c:2)\n",
            "==4243== \n",
            "==4243== 16 bytes in 1 blocks are definitely lost in loss record 1 of 1\n",
            "==4243==    at 0x48487C4: malloc (vg_replace_malloc.c:446)\n",
            "==4243==    by 0x4001188: main (/work/t.c:2)\n",
            "==4243== \n",
            "==4243== LEAK SUMMARY:\n",
            "==4243==    definitely lost: 16 bytes in 1 blocks\n",
            "==4243==    indirectly lost: 0 bytes in 0 blocks\n",
            "==4243== ERROR SUMMARY: 2 errors from 2 contexts (suppressed: 0 from 0)\n",
        );
        let parsed_vg = parse_valgrind(vg);
        assert_eq!(parsed_vg.error_count, 2);
        assert_eq!(parsed_vg.diagnostics.len(), 2, "{parsed_vg:?}");
        assert_eq!(parsed_vg.diagnostics[0].file.as_deref(), Some("/work/t.c"));
        assert_eq!(parsed_vg.diagnostics[0].line, Some(3));
        // Second diagnostic skips vg_replace_malloc.c and points directly to user frame /work/t.c:2.
        assert_eq!(parsed_vg.diagnostics[1].file.as_deref(), Some("/work/t.c"));
        assert_eq!(parsed_vg.diagnostics[1].line, Some(2));
        assert_eq!(parsed_vg.leak_summary, vec!["definitely lost: 16 bytes in 1 blocks"]);

        let st = concat!(
            "100  execve(\"./app\", [\"./app\"], 0x0) = 0\n",
            "100  access(\"/etc/ld.so.preload\", R_OK) = -1 ENOENT (No such file)\n",
            "100  openat(AT_FDCWD, \"/usr/lib/glibc-hwcaps/x86-64-v3/libc.so.6\", O_RDONLY) = -1 ENOENT (No such file)\n",
            "100  openat(AT_FDCWD, \"/usr/lib/llvm-19/lib/libstdc++.so.6\", O_RDONLY|O_CLOEXEC) = -1 ENOENT (No such file)\n",
            "100  ioctl(2, TCGETS, 0x7ffc) = -1 ENOTTY (Inappropriate ioctl)\n",
            "100  lseek(2, 0, SEEK_CUR) = -1 ESPIPE (Illegal seek)\n",
            "100  readlink(\"/home\", 0x7ffc, 1023) = -1 EINVAL (Invalid argument)\n",
            "100  <... openat resumed>) = -1 ENOENT (No such file)\n",
            "100  openat(AT_FDCWD, \"/etc/myapp.conf\", O_RDONLY) = -1 ENOENT (No such file)\n",
            "100  --- SIGCHLD {si_signo=SIGCHLD} ---\n",
            "100  --- SIGSEGV {si_signo=SIGSEGV, si_addr=NULL} ---\n",
            "100  +++ killed by SIGSEGV +++\n",
        );
        let parsed_st = parse_strace(st);
        assert_eq!(parsed_st.total_syscalls, 9);
        assert_eq!(parsed_st.loader_probes_omitted, 3);
        assert_eq!(parsed_st.noise_omitted, 4);
        assert_eq!(parsed_st.failed_count, 1);
        assert!(parsed_st.failed_syscalls[0].contains("/etc/myapp.conf"));
        assert_eq!(parsed_st.signals.len(), 1);
        assert!(parsed_st.signals[0].starts_with("SIGSEGV"));

        let meson = concat!(
            "1/3 unit_ok      OK              0.01s\n",
            "2/3 unit_bad     FAIL            0.02s   exit status 1\n",
            "3/3 unit_skip    SKIP            0.00s\n",
            "▶ 2/3 unit_bad\n",
            "assertion failed: 1 == 2\n",
            "Summary of Failures:\n",
        );
        let mt = parse_meson_test(meson).unwrap();
        assert_eq!((mt.passed, mt.failed, mt.ignored), (1, 1, 1));
        assert_eq!(mt.failures[0].name, "unit_bad");
        assert!(mt.failures[0].message.contains("assertion failed: 1 == 2"));

        let nasm = "prog.asm:4: error: parser: instruction expected\nnasm: fatal: unable to open input file `x.asm'\n";
        let ndiags = parse_clang_diagnostics(nasm);
        assert_eq!(ndiags.len(), 2, "{ndiags:?}");
        assert_eq!((ndiags[0].file.as_deref(), ndiags[0].line), (Some("prog.asm"), Some(4)));
        assert_eq!(ndiags[1].level, "error");

        let lldb_bp = concat!(
            "(lldb) breakpoint set --name ghost_fn\n",
            "Breakpoint 1: no locations (pending).\n",
            "WARNING:  Unable to resolve breakpoint to any actual locations.\n",
            "(lldb) run\n",
            "Process 1 launched: './app'\n",
            "Process 1 exited with status = 0\n",
        );
        let lo = parse_lldb(lldb_bp);
        assert_eq!(lo.unresolved_breakpoints, vec!["ghost_fn".to_string()]);

        let gdb_bp = "Function \"ghost_fn\" not defined.\n[Inferior 1 (process 2) exited normally]\n";
        let go = parse_gdb(gdb_bp);
        assert_eq!(
            go.unresolved_breakpoints,
            vec!["Function \"ghost_fn\" not defined.".to_string()]
        );
    }

    #[test]
    fn compacts_sanitizer_reports_but_keeps_the_useful_parts() {
        let asan = concat!(
            "program says hi\n",
            "=================================================================\n",
            "==3566==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x502000000020\n",
            "WRITE of size 4 at 0x502000000020 thread T0\n",
            "    #0 0x55b84eee78f1 in main /p/bug.c:6:14\n",
            "    #1 0x7f3705e46ca7 in __libc_start_call_main csu/libc_start_call_main.h:58:16\n",
            "    #2 0x55b84ee06350 in _start (/p/bug+0x2c350) (BuildId: 5fc4)\n",
            "\n",
            "allocated by thread T0 here:\n",
            "    #0 0x55b84eea6183 in malloc (/p/bug+0xcc183) (BuildId: 5fc4)\n",
            "    #1 0x55b84eee7898 in main /p/bug.c:4:14\n",
            "\n",
            "SUMMARY: AddressSanitizer: heap-buffer-overflow /p/bug.c:6:14 in main\n",
            "Shadow bytes around the buggy address:\n",
            "  0x501ffffffd80: 00 00 00 00\n",
            "=>0x502000000000: fa fa 00 00[fa]fa\n",
            "Shadow byte legend (one shadow byte represents 8 application bytes):\n",
            "  Addressable:           00\n",
            "  Right alloca redzone:    cb\n",
            "==3566==ABORTING\n",
            "  0x10: program output after the report\n",
        );
        let expected = concat!(
            "program says hi\n",
            "==3566==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x502000000020\n",
            "WRITE of size 4 at 0x502000000020 thread T0\n",
            "    #0 0x55b84eee78f1 in main /p/bug.c:6:14\n",
            "\n",
            "allocated by thread T0 here:\n",
            "    #0 0x55b84eea6183 in malloc (/p/bug+0xcc183)\n",
            "    #1 0x55b84eee7898 in main /p/bug.c:4:14\n",
            "\n",
            "SUMMARY: AddressSanitizer: heap-buffer-overflow /p/bug.c:6:14 in main\n",
            "==3566==ABORTING\n",
            "  0x10: program output after the report\n",
        );
        assert_eq!(compact_sanitizer_report(asan).as_deref(), Some(expected));
        // Ordinary program output is never touched.
        assert_eq!(
            compact_sanitizer_report("Shadow bytes around the buggy address:\n  0x1: 00\n"),
            None
        );
    }
}
