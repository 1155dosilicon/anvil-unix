//! Toolchain execution for `anvil-unix` MCP tools (`rust_cargo`, `cc_build`,
//! `cc_test`, `cc_lint_format`, `run_program`, `debug_run`) over host Unix tools.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvil_core::process::{describe_crash_status, run_captured, Captured, RunOptions};
use anvil_core::tools::{find_tool, is_executable, is_network_failure, tool_env_vars};
use serde::Serialize;
use serde_json::Value;

use crate::diag::{
    absolutize, absolutize_diagnostics, absolutize_location, clip_log, compact_sanitizer_report, first_error_line,
    fold_clang_format, is_system_path, meson_results, parse_cargo_json_diagnostics, parse_clang_diagnostics,
    parse_ctest, parse_gdb, parse_libtest_run, parse_lldb, parse_meson_test, parse_rustc_text, parse_rustfmt_check,
    parse_strace, parse_valgrind, sanitizer_summary, stopped_early, strip_ansi, unfinished_tests, CompilerDiagnostic,
    Frame, LibtestRun, LldbOutcome, StraceReport, TestFailure, TestSummary, GDB_VARS_BEGIN, GDB_VARS_END, NO_OUTPUT,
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

const MAX_STDOUT_CHARS: usize = 16_000;
const MAX_STDERR_CHARS: usize = 16_000;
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

    fn run_opts<'a>(&'a self, timeout: Duration, label: &'a str, stdin: Option<&'a [u8]>) -> RunOptions<'a> {
        let mut opts = RunOptions::new(timeout);
        opts.cancel = Some(&self.cancel);
        opts.stdin = stdin;
        if let Some(progress) = &self.progress {
            let progress = Arc::clone(progress);
            // Store tick via closure on stack? RunOptions borrows TickFn, so we handle simple ticks
            // in `run_cmd` instead.
            let _ = (progress, label);
        }
        opts
    }
}

fn run_cmd_inner(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
    stdin: Option<&[u8]>,
    extra_env: &BTreeMap<String, String>,
    force_c_locale: bool,
    ctx: &CallContext,
) -> Result<Captured, String> {
    for (k, v) in tool_env_vars() {
        cmd.env(k, v);
    }
    if force_c_locale {
        // Keep compiler, linker, debugger and strace messages in English so structured
        // parsers work on non-English locales (while preserving UTF-8 via LC_CTYPE).
        cmd.env("LC_MESSAGES", "C");
        cmd.env("LANGUAGE", "C");
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let tick_cb = |elapsed: Duration, line: &str| {
        if !line.is_empty() {
            ctx.emit(&format!("{label} ({}s): {}", elapsed.as_secs(), clip_line(line, 120)));
        }
    };
    let mut opts = ctx.run_opts(timeout, label, stdin);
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
    run_cmd_inner(cmd, timeout, label, stdin, extra_env, true, ctx)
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

fn truncate_tail(text: &str, max_chars: usize) -> (String, bool) {
    let count = text.chars().count();
    if count <= max_chars {
        return (text.to_string(), false);
    }
    let skip = count - max_chars;
    let tail: String = text.chars().skip(skip).collect();
    (format!("...[truncated {skip} chars]...\n{tail}"), true)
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
        .or_else(|| sanitizer_summary(&p.stdout));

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
        let (so, t1) = truncate_tail(&p.stdout, MAX_STDOUT_CHARS);
        let (se, t2) = truncate_tail(&p.stderr, MAX_STDERR_CHARS);
        (so, se, t1 || t2, false)
    } else if p.keep_program_output {
        let cap = if p.strace.is_some() {
            COMPACT_STRACE_PROGRAM_OUTPUT
        } else {
            COMPACT_PROGRAM_OUTPUT
        };
        let (so, t1) = truncate_tail(&p.stdout, cap);
        let (se, t2) = truncate_tail(&p.stderr, cap);
        (so, se, t1 || t2, report_compacted)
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
            let (so, t1) = truncate_tail(&p.stdout, 4_000);
            let (se, t2) = truncate_tail(&p.stderr, 4_000);
            (so, se, t1 || t2, report_compacted)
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
        let at_least = if stopped_early(&p.stdout) || stopped_early(&p.stderr) {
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
