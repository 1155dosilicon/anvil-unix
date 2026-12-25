//! Toolchain execution for `anvil-unix` MCP tools (`rust_cargo`, `cc_build`,
//! `cc_test`, `cc_lint_format`, `run_program`, `debug_run`) over host Unix tools.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvil_core::process::{active_call, describe_crash_status, disable_core_dumps, run_captured, Captured, RunOptions};
use anvil_core::tools::{find_tool, is_executable, is_network_failure, tool_env_vars};
use serde::Serialize;
use serde_json::Value;

use crate::diag::{
    absolutize, absolutize_diagnostics, absolutize_location, clip_log, compact_sanitizer_report, first_error_line,
    fold_clang_format, is_system_path, limit_backtrace, merge_valgrind, meson_results, parse_cargo_json_diagnostics,
    parse_clang_diagnostics, parse_ctest, parse_gdb, parse_libtest_run, parse_lldb, parse_meson_test, parse_rustc_text,
    parse_rustfmt_check, parse_strace, parse_valgrind, sanitizer_summary, stopped_early, strip_ansi, unfinished_tests,
    CompilerDiagnostic, Frame, InterruptedRun, LibtestRun, LldbOutcome, StraceReport, TestFailure, TestSummary,
    BACKTRACE_REQUEST, GDB_BREAK, GDB_BT_BEGIN, GDB_BT_END, GDB_PANIC_BEGIN, GDB_VARS_BEGIN, GDB_VARS_END, NO_OUTPUT,
};

mod cargo;
mod cc;
mod cc_test;
mod cmake;
mod debug;
mod lint;
mod make;
mod meson;
mod program;
#[cfg(test)]
mod tests;

pub use cargo::*;
pub use cc::*;
pub use cc_test::*;
pub use cmake::*;
pub use debug::*;
pub use lint::*;
use make::*;
use meson::*;
pub use program::*;

const MAX_STDOUT_BYTES: usize = 16_000;
const MAX_STDERR_BYTES: usize = 16_000;
const MAX_DIAGNOSTICS: usize = 200;
const COMPACT_DIAG_ERRORS: usize = 15;
const COMPACT_DIAG_WARNINGS: usize = 10;
/// Failed tests shown with details, and named, in compact and verbose reports.
const COMPACT_TEST_FAILURES: (usize, usize) = (10, 40);
const VERBOSE_TEST_FAILURES: (usize, usize) = (50, 200);
const COMPACT_PROGRAM_OUTPUT: usize = 8_000;
const COMPACT_STRACE_PROGRAM_OUTPUT: usize = 2_000;

/// Callback invoked for streaming MCP progress notifications.
pub type ProgressCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Per-call runtime plumbing supplied by the MCP transport.
#[derive(Clone, Default)]
pub struct CallContext {
    pub cancel: Arc<AtomicBool>,
    pub progress: Option<ProgressCallback>,
    pub verbose: bool,
}

impl CallContext {
    fn emit(&self, msg: &str) {
        if let Some(p) = &self.progress {
            p(msg);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunKind {
    /// The user's own program: keeps the user's locale.
    Program,
    /// A tool whose messages are parsed.
    Tool,
    /// A [`RunKind::Tool`] that can still answer when the program it controls reaches the time limit.
    Debugger,
}

fn run_cmd_inner(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
    stdin: Option<&[u8]>,
    extra_env: &BTreeMap<String, String>,
    kind: RunKind,
    ctx: &CallContext,
) -> Result<Captured, String> {
    for (k, v) in tool_env_vars() {
        cmd.env(k, v);
    }
    if kind != RunKind::Program {
        // Keep compiler, linker, debugger and strace messages in English so structured
        // parsers work on non-English locales (while preserving UTF-8 via LC_CTYPE).
        cmd.env("LC_MESSAGES", "C");
        cmd.env("LANGUAGE", "C");
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    // Sent even while the command prints nothing: clients renew their own time limit with it.
    let tick_cb = |elapsed: Duration, line: &str| {
        let line = clip_line(line, 120);
        let sep = if line.is_empty() { "" } else { ": " };
        ctx.emit(&format!("{label} ({}s){sep}{line}", elapsed.as_secs()));
    };
    let mut opts = RunOptions::new(timeout);
    opts.cancel = Some(&ctx.cancel);
    opts.stdin = stdin;
    opts.interrupt_traced = kind == RunKind::Debugger;
    if ctx.progress.is_some() {
        opts.on_tick = Some(&tick_cb);
    }
    run_captured(cmd, &opts).map_err(|e| format!("failed to run `{label}`: {e}"))
}

fn run_cmd(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
    stdin: Option<&[u8]>,
    extra_env: &BTreeMap<String, String>,
    ctx: &CallContext,
) -> Result<Captured, String> {
    run_cmd_inner(cmd, timeout, label, stdin, extra_env, RunKind::Tool, ctx)
}

fn clip_line(line: &str, max: usize) -> String {
    let line = line.trim();
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let head: String = line.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolchainRunReport {
    pub ok: bool,
    pub summary: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash: Option<String>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub executables: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compile_commands: Option<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<CompilerDiagnostic>,
    /// Diagnostics counted in `summary` but left out of `diagnostics`.
    #[serde(skip_serializing_if = "is_zero")]
    pub errors_omitted: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub warnings_omitted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strace: Option<StraceReport>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub output_omitted: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Internal hint telling `ToolRegistry` to refresh `clangd` when `compile_commands.json` changed.
    #[serde(skip)]
    pub refresh_clangd: bool,
}

struct RunParts {
    tool: String,
    action: String,
    command: Vec<String>,
    cwd: PathBuf,
    cap: Captured,
    stdout: String,
    stderr: String,
    diagnostics: Vec<CompilerDiagnostic>,
    tests: Option<TestSummary>,
    strace: Option<StraceReport>,
    output: Option<PathBuf>,
    executables: Vec<PathBuf>,
    compile_commands: Option<PathBuf>,
    warnings: Vec<String>,
    keep_program_output: bool,
    ok_override: Option<bool>,
    issue_override: Option<String>,
    refresh_clangd: bool,
}

fn clean_text(text: &str) -> String {
    strip_ansi(text).replace("\r\n", "\n")
}

/// Bytes `c` takes inside a JSON string: what the client really pays for control characters.
fn json_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c < '\u{20}' => 6,
        c => c.len_utf8(),
    }
}

/// Keep the beginning (the first error is often there) and the end of `text`, at most `max` bytes
/// once encoded as JSON. `lost` is what the capture already dropped from the middle.
fn clip_middle(text: &str, max: usize, lost: u64) -> (String, bool) {
    if text.chars().map(json_len).sum::<usize>() <= max {
        return (text.to_string(), lost > 0);
    }
    let head_budget = max / 3;
    let mut used = 0;
    let mut head_end = 0;
    for (at, c) in text.char_indices() {
        used += json_len(c);
        if used > head_budget {
            break;
        }
        head_end = at + c.len_utf8();
    }
    used = 0;
    let mut tail_start = text.len();
    for (at, c) in text.char_indices().rev() {
        used += json_len(c);
        if used > max - head_budget {
            break;
        }
        tail_start = at;
    }
    // Prefer whole lines when that costs little.
    if let Some(nl) = text[..head_end].rfind('\n').filter(|&nl| nl >= head_end / 2) {
        head_end = nl + 1;
    }
    let tail = &text[tail_start..];
    if !text[..tail_start].ends_with('\n') {
        if let Some(nl) = tail.find('\n').filter(|&nl| nl < tail.len() / 2) {
            tail_start += nl + 1;
        }
    }
    let head = &text[..head_end];
    let sep = if head.ends_with('\n') { "" } else { "\n" };
    let omitted = (tail_start - head_end) as u64 + lost;
    (
        format!("{head}{sep}...[truncated {omitted} bytes]...\n{}", &text[tail_start..]),
        true,
    )
}

fn finish_report(ctx: &CallContext, mut p: RunParts) -> ToolchainRunReport {
    let exit_code = p.cap.code();
    let signal = p.cap.signal();
    let timed_out = p.cap.timed_out();
    let cancelled = p.cap.cancelled;
    let crash = p.cap.status.and_then(describe_crash_status);
    let san = p
        .issue_override
        .clone()
        .or_else(|| sanitizer_summary(&p.stderr))
        // Test runners replay the output of the tests on stdout. A program's own stdout is data.
        .or_else(|| (!p.keep_program_output).then(|| sanitizer_summary(&p.stdout)).flatten());

    if !p.cap.leftover.is_empty() {
        p.warnings.push(format!(
            "killed background process(es) still running when the command ended: {}",
            p.cap.leftover.join(", ")
        ));
    }
    if p.cap.survivors > 0 {
        p.warnings.push(format!(
            "{} process(es) could not be killed and may still run",
            p.cap.survivors
        ));
    }

    // A run that tested nothing, or that lost a test on the way, did not succeed whatever
    // the exit code says.
    let tests_incomplete = p
        .tests
        .as_ref()
        .is_some_and(|t| t.nothing_ran.is_some() || t.unfinished > 0 || t.failed > 0);
    let ok = p
        .ok_override
        .unwrap_or_else(|| p.cap.success() && crash.is_none() && san.is_none())
        && !tests_incomplete;

    // Prioritize errors ahead of warnings so warnings never crowd out errors.
    p.diagnostics.sort_by_key(|d| match d.level.as_str() {
        "error" | "fatal" => 0,
        "warning" => 1,
        _ => 2,
    });
    let errors = p
        .diagnostics
        .iter()
        .filter(|d| matches!(d.level.as_str(), "error" | "fatal"))
        .count();
    let total_warnings = p.diagnostics.iter().filter(|d| d.level == "warning").count();

    let (max_errors, max_warnings) = if ctx.verbose {
        (MAX_DIAGNOSTICS, MAX_DIAGNOSTICS)
    } else {
        (COMPACT_DIAG_ERRORS, COMPACT_DIAG_WARNINGS)
    };
    let (mut kept_errors, mut kept_warnings) = (0usize, 0usize);
    p.diagnostics.retain(|d| {
        let (kept, max) = match d.level.as_str() {
            "error" | "fatal" => (&mut kept_errors, max_errors),
            "warning" => (&mut kept_warnings, max_warnings),
            _ => return true,
        };
        *kept += 1;
        *kept <= max
    });
    let errors_omitted = errors.saturating_sub(max_errors);
    let warnings_omitted = total_warnings.saturating_sub(max_warnings);
    for (i, d) in p.diagnostics.iter_mut().enumerate() {
        if d.code.as_deref() == Some("valgrind") {
            // Stack frames, in order: every one of the first few matters.
            d.notes_omitted += d.notes.len().saturating_sub(8);
            d.notes.truncate(8);
        } else if ctx.verbose {
            d.trim_notes(30);
        } else {
            // Inside a system header the project line says more than the library's chain.
            let located = d.user_location.is_some() && d.file.as_deref().is_some_and(is_system_path);
            d.trim_notes(match (i, located) {
                (_, true) => 2,
                (0..5, false) => 6,
                _ => 3,
            });
            d.clip_text(600, 500);
        }
    }
    if let Some(t) = &mut p.tests {
        let (details, names) = if ctx.verbose {
            VERBOSE_TEST_FAILURES
        } else {
            COMPACT_TEST_FAILURES
        };
        t.compact(details, names);
    }

    if p.output.is_none() && p.executables.len() == 1 {
        p.output = p.executables.first().cloned();
    }

    let summary = build_summary(&p, ok, errors, total_warnings, crash.as_deref(), san.as_deref());

    // The shadow-memory dump dwarfs the useful part of a sanitizer report. Compact before
    // truncating, so the error at the top is not what gets cut.
    let mut report_compacted = false;
    if !ctx.verbose {
        for text in [&mut p.stdout, &mut p.stderr] {
            if let Some(short) = compact_sanitizer_report(text) {
                *text = short;
                report_compacted = true;
            }
        }
    }

    let (stdout, stderr, truncated, output_omitted) = if ctx.verbose {
        let (so, t1) = clip_middle(&p.stdout, MAX_STDOUT_BYTES, p.cap.stdout_omitted);
        let (se, t2) = clip_middle(&p.stderr, MAX_STDERR_BYTES, p.cap.stderr_omitted);
        (so, se, t1 || t2 || p.cap.binary, false)
    } else if p.keep_program_output {
        let cap = if p.strace.is_some() {
            COMPACT_STRACE_PROGRAM_OUTPUT
        } else {
            COMPACT_PROGRAM_OUTPUT
        };
        let (so, t1) = clip_middle(&p.stdout, cap, p.cap.stdout_omitted);
        let (se, t2) = clip_middle(&p.stderr, cap, p.cap.stderr_omitted);
        (so, se, t1 || t2 || p.cap.binary, report_compacted)
    } else {
        // On failure, only suppress raw stdout/stderr if structured error diagnostics
        // or test failures actually explain why the command failed.
        let has_structured_failure = errors > 0
            || p.tests
                .as_ref()
                .is_some_and(|t| t.failed > 0 || t.nothing_ran.is_some());
        if ok || has_structured_failure {
            let omitted = !p.stdout.trim().is_empty() || !p.stderr.trim().is_empty();
            (String::new(), String::new(), false, omitted)
        } else {
            let (so, t1) = clip_middle(&p.stdout, 4_000, p.cap.stdout_omitted);
            let (se, t2) = clip_middle(&p.stderr, 4_000, p.cap.stderr_omitted);
            (so, se, t1 || t2 || p.cap.binary, report_compacted)
        }
    };

    ToolchainRunReport {
        ok,
        summary,
        tool: p.tool,
        command: if ctx.verbose { p.command } else { Vec::new() },
        commands: Vec::new(),
        cwd: if ctx.verbose { Some(p.cwd) } else { None },
        exit_code,
        signal,
        timed_out,
        cancelled,
        crash: crash.or(san),
        elapsed_ms: p.cap.elapsed.as_millis() as u64,
        output: p.output,
        executables: if p.executables.len() > 1 {
            p.executables
        } else {
            Vec::new()
        },
        compile_commands: p.compile_commands,
        diagnostics: p.diagnostics,
        errors_omitted,
        warnings_omitted,
        tests: p.tests,
        strace: p.strace,
        stdout,
        stderr,
        truncated,
        output_omitted,
        warnings: p.warnings,
        refresh_clangd: p.refresh_clangd,
    }
}

fn build_summary(
    p: &RunParts,
    ok: bool,
    errors: usize,
    warnings: usize,
    crash: Option<&str>,
    san: Option<&str>,
) -> String {
    if p.cap.cancelled {
        return format!("{} cancelled.", p.action);
    }
    if p.cap.timed_out() {
        let mut msg = format!("{} timed out after {:.0}s", p.action, p.cap.elapsed.as_secs_f64());
        if let Some(t) = &p.tests {
            msg.push_str(&format!(" ({} failed, {} passed until then)", t.failed, t.passed));
            if !t.running.is_empty() {
                let more = t.running.len().saturating_sub(5);
                msg.push_str(&format!(
                    "; still running: {}",
                    t.running[..t.running.len() - more].join(", ")
                ));
                if more > 0 {
                    msg.push_str(&format!(" (+{more} more)"));
                }
            }
        }
        msg.push('.');
        return msg;
    }
    if let Some(t) = p.tests.as_ref() {
        if let Some(why) = &t.nothing_ran {
            return format!("{}: {why}.", p.action);
        }
        if t.failed > 0 {
            let unfinished = if t.unfinished > 0 {
                format!(", {} without a result", t.unfinished)
            } else {
                String::new()
            };
            let first = t
                .failures
                .first()
                .map(|f| {
                    // A crash explains the missing results, so it goes in the summary.
                    let crash = f.message.lines().next().filter(|l| l.starts_with("test process"));
                    let crash = crash.map(|l| format!(": {l}")).unwrap_or_default();
                    format!(" First failure: {}{crash}", f.name)
                })
                .unwrap_or_default();
            return format!(
                "{} failed ({} failed, {} passed{unfinished}).{first}",
                p.action, t.failed, t.passed
            );
        }
    }
    if let Some(c) = crash {
        return format!("{} crashed: {c}.", p.action);
    }
    if let Some(s) = san {
        if s.starts_with("Valgrind:") {
            return format!("{} reported {s}.", p.action);
        }
        return format!("{} reported sanitizer issue: {s}.", p.action);
    }
    if let Some(t) = &p.tests {
        if ok && t.passed == 0 {
            return format!("{} ran no tests ({} ignored).", p.action, t.ignored);
        }
        if ok {
            return format!("{} passed ({} passed, {} ignored).", p.action, t.passed, t.ignored);
        }
        // Test runner exited non-zero without recording a failed test (e.g. SIGABRT/SIGSEGV crash).
        let detail = first_error_line(&[&p.stderr, &p.stdout])
            .map(|l| format!(": {}", clip_line(&l, 160)))
            .unwrap_or_default();
        let code = p.cap.code().map(|c| format!("; exit {c}")).unwrap_or_default();
        return format!(
            "{} failed abnormally ({} passed before failure{code}){detail}",
            p.action, t.passed
        );
    }
    if ok {
        let mut msg = format!("{} succeeded", p.action);
        if let Some(st) = &p.strace {
            msg.push_str(&format!(
                " ({} syscall(s), {} failed)",
                st.total_syscalls, st.failed_count
            ));
        }
        if warnings > 0 {
            msg.push_str(&format!(" with {warnings} warning(s)"));
        }
        if let Some(out) = &p.output {
            msg.push_str(&format!(" -> {}", out.display()));
        }
        msg.push('.');
        return msg;
    }
    if errors > 0 {
        let first = p
            .diagnostics
            .iter()
            .find(|d| matches!(d.level.as_str(), "error" | "fatal"))
            .map(|d| format!(" First error: {}", d.short()))
            .unwrap_or_default();
        if p.diagnostics.iter().all(is_format_error) {
            let first = first.replacen(" First error:", " First:", 1);
            return format!("{} failed: {errors} file(s) need formatting.{first}", p.action);
        }
        let at_least = if stopped_early(&p.stdout)
            || stopped_early(&p.stderr)
            || p.cap.stdout_omitted + p.cap.stderr_omitted > 0
        {
            "at least "
        } else {
            ""
        };
        return format!("{} failed with {at_least}{errors} error(s).{first}", p.action);
    }
    let detail = first_error_line(&[&p.stderr, &p.stdout])
        .map(|l| format!(": {}", clip_line(&l, 160)))
        .unwrap_or_default();
    let code = p.cap.code().map(|c| format!(" (exit {c})")).unwrap_or_default();
    format!("{} failed{code}{detail}", p.action)
}

fn is_format_error(d: &CompilerDiagnostic) -> bool {
    matches!(d.code.as_deref(), Some("rustfmt" | "clang-format"))
}

/// Tests run at the same time by default.
fn default_test_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

fn require_tool(name: &str) -> Result<PathBuf, String> {
    find_tool(name).ok_or_else(|| format!("`{name}` not found on PATH (or ~/.cargo/bin, ~/.local/bin)"))
}

fn full_command(program: &Path, args: &[String]) -> Vec<String> {
    let mut v = Vec::with_capacity(args.len() + 1);
    v.push(program.display().to_string());
    v.extend(args.iter().cloned());
    v
}

// ---------------------------------------------------------------------------
// rust_cargo
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unit {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn long_output_keeps_both_ends_within_a_json_budget() {
        assert_eq!(clip_middle("short\n", 100, 0), ("short\n".into(), false));

        let text = format!("REAL ERROR: line 3\n{}THE END\n", "debug 1\n".repeat(5000));
        let (clipped, cut) = clip_middle(&text, 8_000, 0);
        assert!(cut);
        assert!(clipped.starts_with("REAL ERROR: line 3\n") && clipped.ends_with("THE END\n"));
        assert!(clipped.contains("debug 1\n...[truncated "), "whole lines are kept");
        let omitted: usize = clipped
            .split_once("[truncated ")
            .and_then(|(_, r)| r.split_once(' ')?.0.parse().ok())
            .unwrap();
        let marker = format!("...[truncated {omitted} bytes]...\n").len();
        assert_eq!(clipped.len() - marker + omitted, text.len());

        // Escapes count for what they cost, and characters are never split.
        for text in ["\u{1}".repeat(9_000), "é\"".repeat(9_000), "x".repeat(20_000)] {
            let (clipped, _) = clip_middle(&text, 8_000, 0);
            let encoded = serde_json::to_string(&clipped).unwrap().len();
            assert!((7_000..8_060).contains(&encoded), "{encoded}");
        }
        // What the capture lost is part of the count.
        assert!(clip_middle(&"x".repeat(200), 100, 1_000)
            .0
            .contains("[truncated 1100 bytes]"));
    }

    #[test]
    fn progress_is_sent_for_a_silent_command() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&seen);
        let ctx = CallContext {
            progress: Some(Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_string()))),
            ..CallContext::default()
        };
        let mut cmd = Command::new("sleep");
        cmd.arg("2.3");
        run_cmd(&mut cmd, Duration::from_secs(20), "sleep", None, &BTreeMap::new(), &ctx).unwrap();
        assert_eq!(*seen.lock().unwrap(), ["sleep (2s)"]);
    }
}
