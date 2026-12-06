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

/// `ld.lld: error: undefined symbol: foo`, `clang++: error: no such file or directory: 'x.cpp'`.
fn parse_tool_line(line: &str) -> Option<CompilerDiagnostic> {
    for level in ["error", "warning"] {
        let marker = format!(": {level}: ");
        let Some((tool, msg)) = line.trim().split_once(&marker) else {
            continue;
        };
        let simple = !tool.is_empty()
            && tool
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
            && tool.chars().any(|c| c.is_ascii_alphabetic());
        if !simple {
            continue;
        }
        let lower = tool.to_ascii_lowercase();
        let code = if lower.contains("ld") && !lower.starts_with("clang") || lower == "lld-link" {
            "linker"
        } else {
            "driver"
        };
        let mut d = CompilerDiagnostic::new(level, msg.trim());
        d.code = Some(code.to_string());
        return Some(d);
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

/// Parse Clang, clang-tidy, lld, the Clang driver and CMake messages. Notes and
/// fix-its are attached to the diagnostic they belong to; duplicates (the same
/// header warning in several translation units) are dropped.
pub fn parse_clang_diagnostics(raw: &str) -> Vec<CompilerDiagnostic> {
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut last: Option<usize> = None;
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
            last = push_diagnostic(&mut out, d);
            continue;
        }
        // `>>> referenced by main.o:(main)` continues an lld error.
        if let Some(rest) = line.trim_start().strip_prefix(">>> ") {
            if let Some(idx) = last {
                if out[idx].code.as_deref() == Some("linker") {
                    out[idx].push_note(native_linker_note(rest.trim()));
                }
            }
        }
    }
    // "linker command failed with exit code 1" only repeats the real linker errors.
    if out.iter().any(|d| d.code.as_deref() == Some("linker")) {
        out.retain(|d| !(d.code.as_deref() == Some("driver") && d.message.starts_with("linker command failed")));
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

/// Detect Windows-specific linker failure causes (MSVC static CRT, MSVC C++ name mangling,
/// UCRT/msvcrt mismatch, kernel stack probe, locked `.exe`/`.dll`) and return actionable hints.
pub fn linker_error_hints(text: &str) -> Vec<String> {
    let mut hints = Vec::new();
    let lower = text.to_ascii_lowercase();

    // 1. MSVC C++ name mangling (`?foo@@YAHH@Z` or `__imp_?foo@@...`) in an undefined symbol.
    let has_msvc_mangling = text.split_whitespace().any(|tok| {
        let clean = tok.trim_matches(|c: char| matches!(c, '\'' | '"' | ',' | ';' | '(' | ')' | '`'));
        let sym = clean.strip_prefix("__imp_").unwrap_or(clean);
        sym.starts_with('?') && sym.contains("@@")
    });
    if has_msvc_mangling {
        hints.push(
            "hint: MSVC C++ name mangling detected (?...@@...): MSVC and Clang/llvm-mingw use incompatible C++ ABIs (MSVC vs Itanium); expose an `extern \"C\"` boundary in a DLL or recompile the C++ library with Anvil's clang++".into(),
        );
    }

    // 2. MSVC static library CRT / `/GS` security cookie / MSVC EH symbols.
    let msvc_static_markers = [
        "__security_cookie",
        "__gshandlercheck",
        "__cxxframehandler3",
        "__cxxframehandler4",
        "_cxxthrowexception",
        "libcmt",
        "oldnames",
        "msvcprt",
    ];
    if msvc_static_markers.iter().any(|m| lower.contains(m)) {
        hints.push(
            "hint: MSVC static CRT/runtime symbol detected: MSVC static .lib files (/MD, /MT, /GS) are not link-compatible with llvm-mingw; use a DLL (+ `gendef`/`llvm-lib` to generate an import lib) or rebuild the static library with `/GS- /Zl` and without `/GL`".into(),
        );
    }

    // 3. `link-self-contained=yes` on gnullvm (`_gnu_exception_handler`).
    if lower.contains("_gnu_exception_handler") {
        hints.push(
            "hint: CRT startup mismatch (`_gnu_exception_handler`): do not pass `-C link-self-contained=yes` on `x86_64-pc-windows-gnullvm` (use it only on legacy `x86_64-pc-windows-gnu`)".into(),
        );
    }

    // 4. UCRT vs msvcrt.dll mismatch (`windows-gnu` + Clang UCRT objects).
    let crt_mismatch_markers = [
        "__acrt_iob_func",
        "__iob_func",
        "__imp__stat64i32",
        "__imp__fstat64i32",
        "__imp__dupenv_s",
    ];
    if crt_mismatch_markers.iter().any(|m| lower.contains(m)) {
        hints.push(
            "hint: C runtime mismatch between msvcrt.dll and UCRT: Anvil's Clang and default Rust (`x86_64-pc-windows-gnullvm`) target UCRT, while legacy `x86_64-pc-windows-gnu` links msvcrt.dll; build both halves for UCRT".into(),
        );
    }

    // 5. Kernel-mode / freestanding stack probe (`___chkstk_ms`).
    if lower.contains("___chkstk_ms") || lower.contains("__chkstk_ms") {
        hints.push(
            "hint: undefined stack probe (`___chkstk_ms`): for kernel-mode or `-nostdlib` builds, pass `-mno-stack-arg-probe` and keep stack frames small".into(),
        );
    }

    // 6. Locked output binary (`Permission denied` / `Access is denied`).
    if is_output_locked_message(&lower) {
        hints.push(
            "hint: output file is locked: stop any running instance of the program, or if Windows Defender is holding a transient lock, exclude the build directory with `Add-MpPreference`".into(),
        );
    }

    hints
}

/// True when linker output indicates the output `.exe`/`.dll` could not be opened for writing.
pub fn is_output_locked_message(lower: &str) -> bool {
    let open_err = lower.contains("cannot open output file")
        || lower.contains("failed to open")
        || lower.contains("cannot open ")
        || lower.contains("lnk1104");
    let access_err = lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("process cannot access the file")
        || lower.contains("os error 5")
        || lower.contains("os error 32");
    open_err && access_err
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
            .find(|(n, _)| *n == name)
            .map(|(_, b)| b.as_slice())
            .unwrap_or(&[]);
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

// ---------------------------------------------------------------------------
// Windows crash codes and LLDB output
// ---------------------------------------------------------------------------

/// Human description of a Windows NTSTATUS exit code that means the process crashed.
pub fn describe_crash(code: i32) -> Option<String> {
    let status = code as u32;
    let what = match status {
        0xC000_0005 => "access violation (null or invalid pointer)",
        0xC000_00FD => "stack overflow (infinite recursion?)",
        0xC000_0094 => "integer division by zero",
        0xC000_0095 => "integer overflow",
        0xC000_001D => "illegal instruction",
        0xC000_0409 => "fail-fast: stack buffer overrun, abort() or Rust panic=abort",
        0xC000_0135 => "a required DLL was not found (link statically or put the DLL next to the .exe)",
        0xC000_0139 => "DLL entry point not found (DLL version mismatch)",
        0xC000_007B => "invalid image format (32/64-bit DLL mismatch)",
        0xC000_013A => "terminated by Ctrl+C",
        0xC000_0374 => "heap corruption",
        0x8000_0003 => "breakpoint / assertion trap (__debugbreak, __builtin_trap)",
        0xC000_0602 => "unknown C++ exception / fail-fast",
        _ => return None,
    };
    Some(format!("{what} (0x{status:08X})"))
}

/// `STATUS_DLL_NOT_FOUND` as a process exit code.
pub const STATUS_DLL_NOT_FOUND: i32 = 0xC000_0135u32 as i32;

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

/// Remove ANSI color escapes (`ESC[31m`).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `\\?\C:\a` → `C:\a`, `\\?\UNC\srv\share` → `\\srv\share`.
pub fn strip_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
}

/// `Diff in <file>:16:` (rustfmt 1.8+) or `Diff in <file> at line 16:` (older).
fn parse_rustfmt_header(line: &str) -> Option<(String, u32)> {
    let rest = line.trim_end().strip_prefix("Diff in ")?.strip_suffix(':')?;
    if let Some((file, l)) = rest.rsplit_once(" at line ") {
        return Some((strip_verbatim(file), l.trim().parse().ok()?));
    }
    let (file, l) = rest.rsplit_once(':')?;
    Some((strip_verbatim(file), l.trim().parse().ok()?))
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

/// Extract stop reason, exit status, backtrace and frame variables from an `lldb -b` transcript.
pub fn parse_lldb(transcript: &str) -> LldbOutcome {
    let mut out = LldbOutcome::default();
    let lines: Vec<&str> = transcript.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut frames: Vec<Frame> = Vec::new();
    let mut in_vars = false;
    for line in &lines {
        let t = line.trim();
        if t.starts_with("(lldb) ") {
            in_vars = t == "(lldb) frame variable" || t.starts_with("(lldb) frame variable ");
            if in_vars {
                out.variables.clear();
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
            "C:/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\r\n",
            "    6 |     int unused = 5;\r\n",
            "C:\\proj\\main.c:12:5: error: use of undeclared identifier 'foo'; did you mean 'for'?\n",
            "fix-it:\"C:\\\\proj\\\\main.c\":{12:5-12:8}:\"for\"\n",
            "C:\\proj\\util.h:3:5: note: 'for' declared here\n",
            "/src/a.c:7: error: boom\n",
            "C:/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 3, "{diags:?}");
        assert_eq!(diags[0].code.as_deref(), Some("-Wunused-variable"));
        assert_eq!(diags[0].message, "unused variable 'unused'");
        assert_eq!(diags[1].file.as_deref(), Some(r"C:\proj\main.c"));
        assert_eq!(diags[1].fixes.len(), 1);
        assert_eq!(diags[1].fixes[0].replacement, "for");
        assert_eq!(diags[1].fixes[0].file, r"C:\proj\main.c");
        assert_eq!(
            diags[1].notes,
            vec![r"note: 'for' declared here (C:\proj\util.h:3:5)".to_string()]
        );
        assert_eq!((diags[2].line, diags[2].col), (Some(7), None));
    }

    #[test]
    fn parses_linker_and_driver_errors() {
        let sample = concat!(
            "main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\r\n",
            "ld.lld: error: undefined symbol: add(int, int)\r\n",
            ">>> referenced by /tmp/main-ea6ae1.o:(main)\n",
            "\r\n",
            "ld.lld: error: undefined symbol: greet()\r\n",
            ">>> referenced by main.o:(main)\r\n",
            "clang-20: error: linker command failed with exit code 1 (use -v to see invocation)\r\n",
            "clang++: error: no such file or directory: 'missing.cpp'\n",
            "ninja: build stopped: subcommand failed.\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 4, "{diags:?}");
        assert_eq!(diags[1].code.as_deref(), Some("linker"));
        assert_eq!(diags[1].level, "error");
        assert_eq!(diags[1].message, "undefined symbol: add(int, int)");
        assert_eq!(
            diags[1].notes,
            vec!["referenced by /tmp/main-ea6ae1.o:(main)".to_string()]
        );
        assert_eq!(diags[3].code.as_deref(), Some("driver"));
        assert!(diags.iter().all(|d| !d.message.starts_with("linker command failed")));
    }

    #[test]
    fn attaches_windows_linker_hints_for_msvc_crt_mangling_and_locks() {
        let msvc_mangled = "ld.lld: error: undefined symbol: ?compute@@YAHHH@Z\n>>> referenced by main.o:(main)\n";
        let d = parse_clang_diagnostics(msvc_mangled);
        assert!(d[0].notes.iter().any(|n| n.contains("MSVC C++ name mangling")), "{d:?}");

        let msvc_gs = "ld.lld: error: undefined symbol: __security_cookie\n>>> referenced by vendor.lib(a.obj)\n";
        let d = parse_clang_diagnostics(msvc_gs);
        assert!(d[0].notes.iter().any(|n| n.contains("MSVC static CRT")), "{d:?}");

        let crt = "ld.lld: error: undefined symbol: __acrt_iob_func\n";
        let d = parse_clang_diagnostics(crt);
        assert!(d[0].notes.iter().any(|n| n.contains("msvcrt.dll and UCRT")), "{d:?}");

        let gnullvm_sc = "ld.lld: error: undefined symbol: _gnu_exception_handler\n";
        let d = parse_clang_diagnostics(gnullvm_sc);
        assert!(
            d[0].notes.iter().any(|n| n.contains("link-self-contained=yes")),
            "{d:?}"
        );

        let chkstk = "ld.lld: error: undefined symbol: ___chkstk_ms\n";
        let d = parse_clang_diagnostics(chkstk);
        assert!(d[0].notes.iter().any(|n| n.contains("-mno-stack-arg-probe")), "{d:?}");

        let locked = "ld.lld: error: failed to open app.exe: permission denied\n";
        let d = parse_clang_diagnostics(locked);
        assert!(d[0].notes.iter().any(|n| n.contains("output file is locked")), "{d:?}");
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
            "CMake Error: The source directory \"C:/x\" does not exist.\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert_eq!(diags[0].file.as_deref(), Some("CMakeLists.txt"));
        assert_eq!(diags[0].line, Some(4));
        assert_eq!(diags[0].message, "Cannot find source file: src/nope.cpp");
        assert_eq!(diags[1].message, "The source directory \"C:/x\" does not exist.");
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
            "thread 'tests::t' panicked at src\\main.rs:8:30:\n",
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
            (Some(r"src\main.rs"), Some(8), Some(30))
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
            "Test project C:/p/build\n",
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
    fn parses_lldb_crash_transcript() {
        let t = concat!(
            "(lldb) target create \"./crash.exe\"\n",
            "(lldb) run\n",
            "Process 7360 launched: 'C:\\p\\crash.exe' (x86_64)\n",
            "Process 7360 stopped\n",
            "* thread #1, stop reason = Exception 0xc0000005 encountered at address 0x7ff7eabe13c9: Access violation reading location 0x00000000\n",
            "    frame #0: 0x00007ff7eabe13c9 crash.exe`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
            "(lldb) thread backtrace\n",
            "* thread #1, stop reason = Exception 0xc0000005 encountered\n",
            "  * frame #0: 0x00007ff7eabe13c9 crash.exe`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
            "    frame #1: 0x00007ff7eabe1403 crash.exe`main at crash.cpp:3:64\n",
            "    frame #4: 0x00007ffc2378dda7 kernel32.dll`BaseThreadInitThunk + 23\n",
            "(lldb) frame variable\n",
            "(int *) p = 0x0000000000000000\n",
            "(lldb) quit\n",
        );
        let o = parse_lldb(t);
        assert!(o.launched);
        assert!(o.stop_reason.as_deref().unwrap().starts_with("Exception 0xc0000005"));
        assert_eq!(o.backtrace.len(), 3);
        assert_eq!(o.backtrace[0].function, "deref(p=0x0000000000000000)");
        assert_eq!(o.backtrace[0].module.as_deref(), Some("crash.exe"));
        assert_eq!(
            (o.backtrace[1].file.as_deref(), o.backtrace[1].line),
            (Some("crash.cpp"), Some(3))
        );
        assert_eq!(o.backtrace[2].file, None);
        assert_eq!(o.variables, vec!["(int *) p = 0x0000000000000000".to_string()]);

        let exited = parse_lldb("Process 1 launched: 'x'\nProcess 1 exited with status = 3 (0x00000003)\n");
        assert_eq!(exited.exit_status, Some(3));
        assert!(exited.backtrace.is_empty());
    }

    #[test]
    fn describes_windows_crash_codes() {
        assert!(describe_crash(-1073741819).unwrap().contains("access violation"));
        assert!(describe_crash(STATUS_DLL_NOT_FOUND).unwrap().contains("DLL"));
        assert_eq!(describe_crash(1), None);
    }

    #[test]
    fn extracts_sanitizer_summaries_and_error_lines() {
        let asan = "==1==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n    #0 main\nSUMMARY: AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main\nShadow bytes\n==1==ABORTING";
        assert_eq!(
            sanitizer_summary(asan).as_deref(),
            Some("AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main")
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
        let out = "Diff in \\\\?\\C:\\w\\src\\main.rs:16:\n mod tests {\n\u{1b}[31m-    fn a() { x(); }\n\u{1b}[0m\u{1b}[32m+    fn a() {\n\u{1b}[0m }\nDiff in C:\\w\\src\\lib.rs at line 3:\n-x\n+y\n";
        let d = parse_rustfmt_check(out);
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].file.as_deref(), d[0].line, d[0].level.as_str()),
            (Some("C:\\w\\src\\main.rs"), Some(16), "error")
        );
        assert_eq!(d[0].code.as_deref(), Some("rustfmt"));
        assert_eq!(
            d[0].notes,
            vec!["diff:\n mod tests {\n-    fn a() { x(); }\n+    fn a() {\n }".to_string()]
        );
        assert_eq!((d[1].file.as_deref(), d[1].line), (Some("C:\\w\\src\\lib.rs"), Some(3)));
        assert!(parse_rustfmt_check("").is_empty());
        assert_eq!(strip_verbatim(r"\\?\UNC\srv\s\a.rs"), r"\\srv\s\a.rs");
    }
}
