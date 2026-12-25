//! Clang, GCC, linker and CMake text output.

use super::*;

/// Split a trailing ` [-Wflag]` / ` [check-name]` off a Clang message.
pub(super) fn split_flag(msg: &str) -> (&str, Option<String>) {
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
pub(super) fn parse_clang_line(line: &str) -> Option<CompilerDiagnostic> {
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
        d.file = Some(native_path(file.trim()));
        d.line = Some(line_no);
        d.col = col_no;
        d.code = code;
        return Some(d);
    }
    None
}

/// `ld.lld: error: undefined symbol: foo`, `/usr/bin/clang++: error: no such file or directory: 'x.cpp'`, `nasm: fatal: ...`.
pub(super) fn parse_tool_line(line: &str) -> Option<CompilerDiagnostic> {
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

pub(super) fn is_linker_name(lower_basename: &str) -> bool {
    !lower_basename.starts_with("clang")
        && (lower_basename == "ld"
            || lower_basename.starts_with("ld.")
            || lower_basename.ends_with("-ld")
            || lower_basename.contains("lld")
            || lower_basename == "mold")
}

pub(super) fn is_ld_prefix(prefix: &str) -> bool {
    let p = prefix.trim();
    if p.is_empty() || p.contains(' ') {
        return false;
    }
    let base = p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
    is_linker_name(&base)
}

/// Extract optional `(file, line)` from a GNU `ld` location prefix like
/// `/path/main.c:5:(.text+0x15)` or `main.c:(.text+0x15)` or `(.text+0x15)`.
pub(super) fn parse_gnu_ld_loc(loc: &str) -> (Option<String>, Option<u32>, Option<String>) {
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

pub(super) enum GnuLdLine {
    Context(String),
    Note(String),
    Diag(Box<CompilerDiagnostic>),
}

/// Parse GNU `ld` (and `x86_64-*-ld`) lines which do not use `: error: `.
pub(super) fn parse_gnu_ld_line(line: &str) -> Option<GnuLdLine> {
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
            return Some(GnuLdLine::Diag(Box::new(d)));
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
                return Some(GnuLdLine::Diag(Box::new(d)));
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
                return Some(GnuLdLine::Diag(Box::new(d)));
            }
        }
    }

    None
}

/// Undo LLVM's `write_escaped` (`\\`, `\"`, `\n`, `\t`).
pub(super) fn unescape_c(raw: &str) -> String {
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
pub(super) fn parse_fixit_line(line: &str) -> Option<Fix> {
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
pub(super) fn parse_cmake_header(line: &str) -> Option<(&'static str, Option<String>, Option<u32>)> {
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
pub(super) fn native_linker_note(note: &str) -> String {
    match note.split_once(":(") {
        Some((path, sym)) => format!("{}:({sym}", native_path(path)),
        None => native_path(note),
    }
}

/// `t.cpp:6:8:   required from here` (GCC instantiation chain) → `t.cpp:6:8`.
fn gcc_required_from(line: &str) -> Option<String> {
    let (loc, text) = line.split_once(":   ")?;
    let known = ["required ", "recursively required ", "in 'constexpr' expansion"];
    if !known.iter().any(|k| text.starts_with(k)) {
        return None;
    }
    split_location(loc).map(|_| loc.trim().to_string())
}

/// `x.h: In instantiation of '...':`, `x.cpp: In function '...':`, `x.cpp: At global scope:`:
/// whatever instantiation chain came before no longer applies.
fn is_gcc_scope_header(line: &str) -> bool {
    line.ends_with(':') && !line.starts_with(' ') && (line.contains(": In ") || line.contains(": At global scope"))
}

/// Point a diagnostic at the project line GCC says the instantiation came from.
fn attach_gcc_origin(d: &mut CompilerDiagnostic, required_from: &[String]) {
    let mut user = required_from.iter().filter(|l| !is_system_path(l));
    let Some(first) = user.next() else {
        return;
    };
    let last = user.next_back().unwrap_or(first);
    // Inside a system header the nearest project line matters; inside a project template,
    // the line that instantiated it.
    let in_system = d.file.as_deref().is_some_and(is_system_path);
    d.user_location = Some(if in_system { first } else { last }.clone());
    if in_system && last != first {
        d.push_note(format!("note: required from here ({last})"));
    }
}

/// Same as [`attach_gcc_origin`] for Clang, which reports the chain as notes.
fn attach_clang_origin(d: &mut CompilerDiagnostic) {
    if d.user_location.is_some() {
        return;
    }
    let is_user = |n: &&String| note_location(n).is_some_and(|l| !is_system_path(l));
    let is_chain = |n: &&String| n.contains("requested here") || n.contains("required here");
    let in_system = d.file.as_deref().is_some_and(is_system_path);
    let mut chain = d.notes.iter().filter(is_chain).filter(is_user);
    let found = if in_system {
        chain.next().or_else(|| d.notes.iter().find(is_user))
    } else {
        chain.next_back()
    };
    d.user_location = found.and_then(|n| note_location(n)).map(str::to_string);
}

/// True when the tool itself says it did not report (or build) everything, so the number of
/// errors is only a lower bound.
pub fn stopped_early(text: &str) -> bool {
    let mut last_step: Option<(u32, u32)> = None;
    for line in text.lines() {
        if line.contains("too many errors emitted, stopping now")
            || line.contains("compilation terminated due to -fmax-errors")
            || line.contains("compilation terminated due to -Wfatal-errors")
            || line.contains("build failed, waiting for other jobs to finish")
            || (line.starts_with("make") && line.contains(": *** ["))
        {
            return true;
        }
        if let Some((n, m)) = line
            .strip_prefix('[')
            .and_then(|r| r.split_once(']'))
            .and_then(|(step, _)| step.split_once('/'))
        {
            if let (Ok(n), Ok(m)) = (n.trim().parse(), m.trim().parse()) {
                last_step = Some((n, m));
            }
        }
        if line.starts_with("ninja: build stopped") && last_step.is_some_and(|(n, m)| n < m) {
            return true;
        }
    }
    false
}

/// Parse Clang, GCC, clang-tidy, GNU ld, lld, mold, compiler drivers and CMake messages.
/// Notes and fix-its are attached to the diagnostic they belong to; duplicates (the same
/// header warning in several translation units) are dropped.
pub fn parse_clang_diagnostics(raw: &str) -> Vec<CompilerDiagnostic> {
    let mut sink = DiagSink::default();
    let mut last: Option<usize> = None;
    let mut ld_context: Option<String> = None;
    // GCC prints the instantiation chain before the errors it applies to, and only once.
    let mut required_from: Vec<String> = Vec::new();
    let lines: Vec<&str> = raw.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(fix) = parse_fixit_line(line) {
            if let Some(idx) = last {
                if !sink.out[idx].fixes.contains(&fix) {
                    sink.out[idx].fixes.push(fix);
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
            last = Some(sink.push(d));
            continue;
        }
        if let Some(loc) = gcc_required_from(line) {
            required_from.push(loc);
            continue;
        }
        if is_gcc_scope_header(line) {
            required_from.clear();
            continue;
        }
        if let Some(mut d) = parse_clang_line(line) {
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
                    // clang-analyzer repeats the warning itself as its first note.
                    let owner = &mut sink.out[idx];
                    if d.message != owner.message || d.line != owner.line {
                        owner.push_note(format!("note: {}{loc}", d.message));
                    }
                }
                continue;
            }
            attach_gcc_origin(&mut d, &required_from);
            last = Some(sink.push(d));
            continue;
        }
        if let Some(d) = parse_tool_line(line) {
            ld_context = None;
            last = Some(sink.push(d));
            continue;
        }
        if let Some(ld_item) = parse_gnu_ld_line(line) {
            match ld_item {
                GnuLdLine::Context(ctx) => {
                    ld_context = Some(ctx);
                }
                GnuLdLine::Note(note) => {
                    if let Some(idx) = last {
                        if sink.out[idx].code.as_deref() == Some("linker") {
                            sink.out[idx].push_note(note);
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
                    last = Some(sink.push(*d));
                }
            }
            continue;
        }
        // `>>> referenced by main.o:(main)` continues an lld / mold error.
        if let Some(rest) = line.trim_start().strip_prefix(">>> ") {
            if let Some(idx) = last {
                if sink.out[idx].code.as_deref() == Some("linker") {
                    sink.out[idx].push_note(native_linker_note(rest.trim()));
                }
            }
        }
    }
    let mut out = sink.out;
    for d in &mut out {
        attach_clang_origin(d);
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

#[cfg(test)]
mod origin_tests {
    use super::*;

    #[test]
    fn gcc_template_errors_point_at_the_project_line() {
        let out = concat!(
            "/usr/include/c++/16/bits/stl_algo.h: In instantiation of 'void std::sort(_RAIter, _RAIter)':\n",
            "/usr/include/c++/16/bits/stl_algo.h:4817:18:   required from 'void std::sort(_RAIter, _RAIter)'\n",
            "util.h:9:3:   required from 'void order(T&) [with T = P]'\n",
            "t2.cpp:6:8:   required from here\n",
            "/usr/include/c++/16/bits/stl_algo.h:91:17: error: no match for call\n",
            // GCC does not repeat the chain while it stays the same.
            "/usr/include/c++/16/bits/stl_algo.h:93:21: error: no match for call\n",
            "t2.cpp: In function 'int main()':\n",
            "t2.cpp:9:1: error: 'x' was not declared in this scope\n",
        );
        let d = parse_clang_diagnostics(out);
        assert_eq!(d.len(), 3, "{d:?}");
        for e in &d[..2] {
            assert_eq!(e.user_location.as_deref(), Some("util.h:9:3"));
            assert_eq!(e.notes, vec!["note: required from here (t2.cpp:6:8)".to_string()]);
        }
        assert!(d[0].short().ends_with("(from util.h:9:3)"));
        assert_eq!(d[2].user_location, None);
    }

    #[test]
    fn trimmed_clang_notes_keep_the_origin() {
        let mut out = String::from("deep.cpp:5:62: error: no member named 'v'\n");
        for i in 0..9 {
            out.push_str(&format!(
                "deep.cpp:4:71: note: in instantiation of 'Q<{i}>' requested here\n"
            ));
        }
        out.push_str("deep.cpp:8:25: note: in instantiation of 'Q<9>' requested here\n");
        out.push_str("deep.cpp:1:1: note: candidate template ignored: nope\n");
        let mut d = parse_clang_diagnostics(&out).remove(0);
        assert_eq!(d.user_location.as_deref(), Some("deep.cpp:8:25"));
        d.trim_notes(6);
        assert!(d.notes.iter().any(|n| n.contains("deep.cpp:8:25")), "{d:?}");
        assert_eq!(d.notes.len() + d.notes_omitted, 11);
        assert!(d.notes.len() <= 6);
    }

    #[test]
    fn knows_when_the_error_count_is_partial() {
        assert!(stopped_early(
            "fatal error: too many errors emitted, stopping now [-ferror-limit=]"
        ));
        assert!(stopped_early(
            "[2/9] Building x.o\nFAILED: x.o\nninja: build stopped: subcommand failed."
        ));
        assert!(!stopped_early(
            "[9/9] Linking app\nninja: build stopped: subcommand failed."
        ));
        assert!(!stopped_early("a.c:1:1: error: boom\n1 error generated."));
    }
}
