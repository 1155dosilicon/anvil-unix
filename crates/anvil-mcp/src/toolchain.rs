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
    absolutize_diagnostics, compact_sanitizer_report, first_error_line, parse_cargo_json_diagnostics,
    parse_clang_diagnostics, parse_ctest, parse_gdb, parse_libtest, parse_lldb, parse_meson_test, parse_rustfmt_check,
    parse_strace, parse_valgrind, sanitizer_summary, strip_ansi, CompilerDiagnostic, Frame, LldbOutcome, StraceReport,
    TestSummary, GDB_VARS_BEGIN, GDB_VARS_END,
};

const MAX_STDOUT_CHARS: usize = 16_000;
const MAX_STDERR_CHARS: usize = 16_000;
const MAX_DIAGNOSTICS: usize = 200;
const COMPACT_DIAG_WARNINGS: usize = 10;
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

    let ok = p
        .ok_override
        .unwrap_or_else(|| p.cap.success() && crash.is_none() && san.is_none());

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

    let mut warnings_omitted = 0usize;
    if !ctx.verbose {
        let mut kept_warn = 0usize;
        let mut filtered = Vec::with_capacity(p.diagnostics.len());
        for d in p.diagnostics {
            if d.level == "warning" {
                if kept_warn < COMPACT_DIAG_WARNINGS {
                    kept_warn += 1;
                    filtered.push(d);
                } else {
                    warnings_omitted += 1;
                }
            } else {
                filtered.push(d);
            }
        }
        p.diagnostics = filtered;
    }
    if p.diagnostics.len() > MAX_DIAGNOSTICS {
        let dropped = p.diagnostics.len() - MAX_DIAGNOSTICS;
        p.diagnostics.truncate(MAX_DIAGNOSTICS);
        p.warnings.push(format!("{dropped} additional diagnostic(s) truncated"));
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
        let has_structured_failure = errors > 0 || p.tests.as_ref().is_some_and(|t| t.failed > 0);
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
        return format!("{} timed out after {:.0}s.", p.action, p.cap.elapsed.as_secs_f64());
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
        if ok {
            return format!("{} passed ({} passed, {} ignored).", p.action, t.passed, t.ignored);
        }
        if t.failed > 0 {
            let first = t
                .failures
                .first()
                .map(|f| format!(" First failure: {}", f.name))
                .unwrap_or_default();
            return format!("{} failed ({} failed, {} passed).{first}", p.action, t.failed, t.passed);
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
        return format!("{} failed with {errors} error(s).{first}", p.action);
    }
    let detail = first_error_line(&[&p.stderr, &p.stdout])
        .map(|l| format!(": {}", clip_line(&l, 160)))
        .unwrap_or_default();
    let code = p.cap.code().map(|c| format!(" (exit {c})")).unwrap_or_default();
    format!("{} failed{code}{detail}", p.action)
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

#[derive(Debug, Clone)]
pub struct CargoRequest {
    pub action: String,
    pub workspace: PathBuf,
    pub release: bool,
    pub package: Option<String>,
    pub test_filter: Option<String>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

fn cargo_built_executables(stdout: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        if let Some(exe) = v.get("executable").and_then(Value::as_str) {
            let p = PathBuf::from(exe);
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

pub fn run_cargo(req: &CargoRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !req.workspace.is_dir() {
        return Err(format!("workspace does not exist: {}", req.workspace.display()));
    }
    let cargo = require_tool("cargo")?;

    let mut args: Vec<String> = Vec::new();
    let uses_json = matches!(req.action.as_str(), "check" | "build" | "test" | "clippy" | "doc");
    match req.action.as_str() {
        "check" => args.extend(["check".into(), "--message-format=json".into()]),
        "build" => args.extend(["build".into(), "--message-format=json".into()]),
        "test" => args.extend(["test".into(), "--message-format=json".into()]),
        "clippy" => args.extend(["clippy".into(), "--message-format=json".into()]),
        "doc" => args.extend(["doc".into(), "--no-deps".into(), "--message-format=json".into()]),
        "fmt_check" => args.extend(["fmt".into(), "--check".into()]),
        "fmt" => args.push("fmt".into()),
        other => {
            return Err(format!(
                "unsupported cargo action `{other}` (use check, build, test, clippy, doc, fmt_check, fmt)"
            ))
        }
    }

    if let Some(pkg) = &req.package {
        args.push("-p".into());
        args.push(pkg.clone());
    }
    if req.release && matches!(req.action.as_str(), "check" | "build" | "test" | "clippy" | "doc") {
        args.push("--release".into());
    }
    if req.action == "test" {
        if let Some(filter) = &req.test_filter {
            args.push(filter.clone());
        }
    }
    args.extend(req.extra_args.iter().cloned());

    let mut cmd = Command::new(&cargo);
    cmd.args(&args).current_dir(&req.workspace);
    let label = format!("cargo {}", req.action);
    let mut cap = run_cmd(&mut cmd, req.timeout, &label, None, &req.env, ctx)?;

    let mut warnings = Vec::new();
    if !cap.success() && !args.iter().any(|a| a == "--offline") && is_network_failure(&cap.stderr) {
        let mut offline_args = args.clone();
        offline_args.insert(0, "--offline".into());
        let mut offline_cmd = Command::new(&cargo);
        offline_cmd.args(&offline_args).current_dir(&req.workspace);
        if let Ok(cap2) = run_cmd(&mut offline_cmd, req.timeout, &label, None, &req.env, ctx) {
            cap = cap2;
            args = offline_args;
            warnings.push("crates.io unreachable; retried with --offline".into());
        }
    }

    let raw_stdout = clean_text(&cap.stdout);
    let raw_stderr = clean_text(&cap.stderr);

    let mut executables = Vec::new();
    let (mut diagnostics, plain_stdout) = if uses_json {
        if req.action == "build" {
            executables = cargo_built_executables(&raw_stdout);
        }
        parse_cargo_json_diagnostics(&raw_stdout)
    } else if req.action == "fmt_check" {
        (parse_rustfmt_check(&raw_stdout), raw_stdout.clone())
    } else {
        (Vec::new(), raw_stdout.clone())
    };
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);

    let tests = if req.action == "test" {
        parse_libtest(&plain_stdout)
    } else {
        None
    };

    Ok(finish_report(
        ctx,
        RunParts {
            tool: "cargo".into(),
            action: label,
            command: full_command(&cargo, &args),
            cwd: req.workspace.clone(),
            cap,
            stdout: plain_stdout,
            stderr: raw_stderr,
            diagnostics,
            tests,
            strace: None,
            output: None,
            executables,
            compile_commands: None,
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    ))
}

// ---------------------------------------------------------------------------
// cc_build & cc_test
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CcBuildRequest {
    pub workspace: PathBuf,
    pub files: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub build_dir: String,
    pub build_dir_explicit: bool,
    pub build_type: String,
    pub target: Option<String>,
    pub compiler: Option<String>,
    pub sanitizers: Vec<String>,
    pub build_system: Option<String>,
    pub static_link: Option<bool>,
    pub reconfigure: bool,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

fn is_cpp_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "ixx" | "cppm")
    )
}

fn is_nasm_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("asm" | "nasm")
    )
}

fn has_sanitizer_flag(extra_args: &[String]) -> bool {
    extra_args.iter().any(|a| a.contains("-fsanitize"))
}

fn normalize_sanitizers(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split(',') {
            let norm = match part.trim().to_ascii_lowercase().as_str() {
                "" => continue,
                "address" | "asan" => "address",
                "undefined" | "ubsan" => "undefined",
                "leak" | "lsan" => "leak",
                "thread" | "tsan" => "thread",
                "memory" | "msan" => "memory",
                other => {
                    return Err(format!(
                        "unsupported sanitizer `{other}` (use address, undefined, leak, thread, or memory)"
                    ))
                }
            };
            let s = norm.to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    let has = |k: &str| out.iter().any(|s| s == k);
    if has("thread") && (has("address") || has("leak") || has("memory")) {
        return Err("`thread` sanitizer cannot be combined with `address`, `leak`, or `memory` on Linux".into());
    }
    if has("address") && has("memory") {
        return Err("`address` and `memory` sanitizers cannot be combined".into());
    }
    Ok(out)
}

fn resolve_cc_compiler(requested: Option<&str>, is_cpp: bool) -> Result<(PathBuf, bool), String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some("clang") | Some("clang++") => {
            let name = if is_cpp { "clang++" } else { "clang" };
            Ok((require_tool(name)?, true))
        }
        Some("gcc") | Some("g++") => {
            let name = if is_cpp { "g++" } else { "gcc" };
            Ok((require_tool(name)?, false))
        }
        Some(other) => Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
        None => {
            if is_cpp {
                if let Some(p) = find_tool("clang++") {
                    Ok((p, true))
                } else if let Some(p) = find_tool("g++") {
                    Ok((p, false))
                } else {
                    Err("neither `clang++` nor `g++` found on PATH".into())
                }
            } else if let Some(p) = find_tool("clang") {
                Ok((p, true))
            } else if let Some(p) = find_tool("gcc") {
                Ok((p, false))
            } else {
                Err("neither `clang` nor `gcc` found on PATH".into())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildSystem {
    CMake,
    Meson,
    Make,
}

fn detect_build_system(workspace: &Path, requested: Option<&str>) -> Result<BuildSystem, String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("auto") => {
            if workspace.join("CMakeLists.txt").is_file() {
                Ok(BuildSystem::CMake)
            } else if workspace.join("meson.build").is_file() {
                Ok(BuildSystem::Meson)
            } else if has_makefile(workspace) {
                Ok(BuildSystem::Make)
            } else {
                Err(format!(
                    "no CMakeLists.txt, meson.build, or Makefile in {} (pass `files: [...]` to compile source files directly)",
                    workspace.display()
                ))
            }
        }
        Some("cmake") => Ok(BuildSystem::CMake),
        Some("meson") => Ok(BuildSystem::Meson),
        Some("make") => Ok(BuildSystem::Make),
        Some(other) => Err(format!(
            "unsupported build_system `{other}` (use `auto`, `cmake`, `meson`, or `make`)"
        )),
    }
}

fn has_makefile(workspace: &Path) -> bool {
    ["GNUmakefile", "Makefile", "makefile"]
        .iter()
        .any(|name| workspace.join(name).is_file())
}

fn effective_build_dir(req: &CcBuildRequest, sanitizers: &[String]) -> PathBuf {
    let dir_name = if !req.build_dir_explicit && !sanitizers.is_empty() && req.build_dir == "build" {
        "build-san"
    } else {
        req.build_dir.as_str()
    };
    if Path::new(dir_name).is_absolute() {
        PathBuf::from(dir_name)
    } else {
        req.workspace.join(dir_name)
    }
}

fn is_non_linking_mode(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|a| matches!(a.as_str(), "-c" | "-S" | "-E" | "-fsyntax-only" | "-M" | "-MM"))
}

fn wants_default_debug_info(extra_args: &[String]) -> bool {
    !extra_args.iter().any(|a| a == "-g0" || a.starts_with("-g"))
}

fn extra_args_output(extra_args: &[String]) -> Option<PathBuf> {
    let mut it = extra_args.iter();
    while let Some(arg) = it.next() {
        if arg == "-o" {
            return it.next().map(PathBuf::from);
        }
        if let Some(rest) = arg.strip_prefix("-o") {
            if !rest.is_empty() {
                return Some(PathBuf::from(rest));
            }
        }
    }
    None
}

pub fn run_cc_build(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !req.files.is_empty() {
        return compile_cc_files(req, ctx);
    }
    match detect_build_system(&req.workspace, req.build_system.as_deref())? {
        BuildSystem::CMake => build_cmake_project(req, ctx),
        BuildSystem::Meson => build_meson_project(req, ctx),
        BuildSystem::Make => build_make_project(req, ctx),
    }
}

fn nasm_defines_entry(path: &Path, symbol: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let label = format!("{symbol}:");
    text.lines().any(|l| {
        let code = l.split(';').next().unwrap_or("").trim();
        code == label
            || code.starts_with(&format!("{label} "))
            || code.starts_with(&format!("{label}\t"))
            || (code.starts_with("global ") && code.split_whitespace().any(|w| w == symbol))
    })
}

fn compile_nasm_files(
    req: &CcBuildRequest,
    nasm_files: &[PathBuf],
    cc_files: &[PathBuf],
    sanitizers: &[String],
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let nasm = require_tool("nasm")?;
    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let compile_only = is_non_linking_mode(&req.extra_args);
    let _obj_tmp = if compile_only {
        None
    } else {
        Some(tempfile::tempdir().map_err(|e| format!("failed to create temp dir for objects: {e}"))?)
    };

    let started = Instant::now();
    let mut obj_paths = Vec::with_capacity(nasm_files.len());
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let mut last_cmd = Vec::new();
    let mut all_cmds: Vec<Vec<String>> = Vec::with_capacity(nasm_files.len() + 1);

    for (idx, asm) in nasm_files.iter().enumerate() {
        let obj = if let Some(tmp) = &_obj_tmp {
            let stem = asm.file_stem().and_then(|s| s.to_str()).unwrap_or("asm");
            tmp.path().join(format!("{stem}_{idx}.o"))
        } else if nasm_files.len() == 1 && cc_files.is_empty() {
            if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
                if p.is_absolute() {
                    p
                } else {
                    req.workspace.join(p)
                }
            } else {
                asm.with_extension("o")
            }
        } else {
            asm.with_extension("o")
        };

        let mut nasm_args = vec!["-f".into(), "elf64".into(), "-g".into(), "-F".into(), "dwarf".into()];
        // Forward preprocessor/include flags (`-I`, `-D`) to NASM so `%include` and macros work.
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                nasm_args.push(arg.clone());
                if let Some(val) = extra_it.next() {
                    nasm_args.push(val.clone());
                }
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                nasm_args.push(arg.clone());
            }
        }
        nasm_args.extend([asm.display().to_string(), "-o".into(), obj.display().to_string()]);
        last_cmd = full_command(&nasm, &nasm_args);
        all_cmds.push(last_cmd.clone());
        let mut cmd = Command::new(&nasm);
        cmd.args(&nasm_args).current_dir(&req.workspace);
        let cap = run_cmd(&mut cmd, req.timeout, "nasm", None, &req.env, ctx)?;
        let out = clean_text(&cap.stdout);
        let err = clean_text(&cap.stderr);
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
        diagnostics.extend(parse_clang_diagnostics(&err));
        if !cap.success() {
            absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
            return Ok(finish_report(
                ctx,
                RunParts {
                    tool: "nasm".into(),
                    action: "nasm assemble".into(),
                    command: last_cmd,
                    cwd: req.workspace.clone(),
                    cap,
                    stdout: combined_stdout,
                    stderr: combined_stderr,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ));
        }
        obj_paths.push(obj);
    }

    if compile_only && cc_files.is_empty() {
        let mut fake_cmd = Command::new("true");
        let mut cap = run_cmd(
            &mut fake_cmd,
            Duration::from_secs(5),
            "nasm",
            None,
            &BTreeMap::new(),
            ctx,
        )?;
        cap.elapsed = started.elapsed();
        absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
        let output = (obj_paths.len() == 1).then(|| obj_paths[0].clone());
        return Ok(finish_report(
            ctx,
            RunParts {
                tool: "nasm".into(),
                action: "nasm assemble".into(),
                command: last_cmd,
                cwd: req.workspace.clone(),
                cap,
                stdout: combined_stdout,
                stderr: combined_stderr,
                diagnostics,
                tests: None,
                strace: None,
                output,
                executables: if obj_paths.len() > 1 { obj_paths } else { Vec::new() },
                compile_commands: None,
                warnings: Vec::new(),
                keep_program_output: false,
                ok_override: None,
                issue_override: None,
                refresh_clangd: false,
            },
        ));
    }

    let first = &req.files[0];
    let stem = first.file_stem().and_then(|s| s.to_str()).unwrap_or("a.out");
    let out_path = if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
        if p.is_absolute() {
            p
        } else {
            req.workspace.join(p)
        }
    } else {
        first.parent().unwrap_or(&req.workspace).join(stem)
    };

    let standalone_start = cc_files.is_empty()
        && nasm_files.iter().any(|f| nasm_defines_entry(f, "_start"))
        && !nasm_files.iter().any(|f| nasm_defines_entry(f, "main"));

    let (linker, mut link_args, tool_name) = if standalone_start {
        let ld = find_tool("ld")
            .or_else(|| find_tool("ld.lld"))
            .ok_or_else(|| "neither `ld` nor `ld.lld` found on PATH for standalone NASM link".to_string())?;
        let mut args: Vec<String> = obj_paths.iter().map(|p| p.display().to_string()).collect();
        // Do not forward NASM preprocessor flags (`-I`, `-D`) to `ld` (`-I` means dynamic-linker in ld).
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                let _ = extra_it.next();
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                continue;
            } else {
                args.push(arg.clone());
            }
        }
        if extra_out.is_none() {
            args.push("-o".into());
            args.push(out_path.display().to_string());
        }
        let name = ld.file_name().and_then(|s| s.to_str()).unwrap_or("ld").to_string();
        (ld, args, name)
    } else {
        let is_cpp = cc_files.iter().any(|f| is_cpp_source(f));
        let (cc, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;
        let mut args: Vec<String> = Vec::new();
        if is_clang {
            args.push("-fdiagnostics-parseable-fixits".into());
            args.push("-fno-color-diagnostics".into());
        }
        if wants_default_debug_info(&req.extra_args) {
            args.push("-g".into());
        }
        if !sanitizers.is_empty() {
            args.push(format!("-fsanitize={}", sanitizers.join(",")));
            args.push("-fno-omit-frame-pointer".into());
        }
        if !req
            .extra_args
            .iter()
            .any(|a| matches!(a.as_str(), "-pie" | "-no-pie" | "-shared"))
        {
            args.push("-no-pie".into());
        }
        for f in cc_files {
            args.push(f.display().to_string());
        }
        for obj in &obj_paths {
            args.push(obj.display().to_string());
        }
        args.extend(req.extra_args.iter().cloned());
        if extra_out.is_none() {
            args.push("-o".into());
            args.push(out_path.display().to_string());
        }
        let name = cc.file_name().and_then(|s| s.to_str()).unwrap_or("cc").to_string();
        (cc, args, name)
    };

    let mut link_cmd = Command::new(&linker);
    link_cmd.args(&link_args).current_dir(&req.workspace);
    let mut cap = run_cmd(
        &mut link_cmd,
        req.timeout,
        &format!("nasm+{tool_name}"),
        None,
        &req.env,
        ctx,
    )?;
    cap.elapsed = started.elapsed();
    let out = clean_text(&cap.stdout);
    let err = clean_text(&cap.stderr);
    combined_stdout.push_str(&out);
    combined_stderr.push_str(&err);
    diagnostics.extend(parse_clang_diagnostics(&err));
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
    let output = if cap.success() && out_path.is_file() {
        Some(out_path)
    } else {
        None
    };

    link_args.insert(0, linker.display().to_string());
    all_cmds.push(link_args.clone());
    let mut report = finish_report(
        ctx,
        RunParts {
            tool: format!("nasm+{tool_name}"),
            action: "nasm build".into(),
            command: link_args,
            cwd: req.workspace.clone(),
            cap,
            stdout: combined_stdout,
            stderr: combined_stderr,
            diagnostics,
            tests: None,
            strace: None,
            output,
            executables: Vec::new(),
            compile_commands: None,
            warnings: Vec::new(),
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    );
    if ctx.verbose && all_cmds.len() > 1 {
        report.commands = all_cmds;
    }
    Ok(report)
}

fn compile_cc_files(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    for f in &req.files {
        if !f.is_file() {
            return Err(format!("source file does not exist: {}", f.display()));
        }
    }
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let (nasm_files, cc_files): (Vec<PathBuf>, Vec<PathBuf>) =
        req.files.iter().cloned().partition(|f| is_nasm_source(f));
    if !nasm_files.is_empty() {
        return compile_nasm_files(req, &nasm_files, &cc_files, &sanitizers, ctx);
    }

    let is_cpp = req.files.iter().any(|f| is_cpp_source(f));
    let (compiler, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;

    let mut args: Vec<String> = Vec::new();
    if is_clang {
        args.push("-fdiagnostics-parseable-fixits".into());
        args.push("-fno-color-diagnostics".into());
    }
    if !req.extra_args.iter().any(|a| a == "-Wall" || a == "-w") {
        args.push("-Wall".into());
    }
    if !req.extra_args.iter().any(|a| a == "-Wextra" || a == "-w") {
        args.push("-Wextra".into());
    }
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !sanitizers.is_empty() {
        if !has_sanitizer_flag(&req.extra_args) {
            args.push(format!("-fsanitize={}", sanitizers.join(",")));
        }
        if !req.extra_args.iter().any(|a| a == "-fno-omit-frame-pointer") {
            args.push("-fno-omit-frame-pointer".into());
        }
    }

    let has_any_san = !sanitizers.is_empty() || has_sanitizer_flag(&req.extra_args);
    let mut warnings = Vec::new();
    if req.static_link == Some(true) {
        if has_any_san {
            warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
        } else if !req.extra_args.iter().any(|a| a == "-static") {
            args.push("-static".into());
        }
    }

    for f in &req.files {
        args.push(f.display().to_string());
    }
    args.extend(req.extra_args.iter().cloned());

    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let non_linking = is_non_linking_mode(&req.extra_args);
    let out_path = if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
        Some(if p.is_absolute() { p } else { req.workspace.join(p) })
    } else if non_linking {
        // Respect compiler default output(s) for `-c`, `-S`, `-E`, `-fsyntax-only`
        // (avoids `cannot specify -o when generating multiple output files`).
        None
    } else {
        let first = &req.files[0];
        let stem = first.file_stem().and_then(|s| s.to_str()).unwrap_or("a.out");
        Some(first.parent().unwrap_or(&req.workspace).join(stem))
    };
    if extra_out.is_none() {
        if let Some(p) = &out_path {
            args.push("-o".into());
            args.push(p.display().to_string());
        }
    }

    let mut cmd = Command::new(&compiler);
    cmd.args(&args).current_dir(&req.workspace);
    let tool_name = compiler
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cc")
        .to_string();
    let cap = run_cmd(&mut cmd, req.timeout, &tool_name, None, &req.env, ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut diagnostics = parse_clang_diagnostics(&stderr);
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);

    let output = if cap.success() {
        out_path.filter(|p| p.is_file())
    } else {
        None
    };

    Ok(finish_report(
        ctx,
        RunParts {
            tool: tool_name.clone(),
            action: format!("{tool_name} build"),
            command: full_command(&compiler, &args),
            cwd: req.workspace.clone(),
            cap,
            stdout,
            stderr,
            diagnostics,
            tests: None,
            strace: None,
            output,
            executables: Vec::new(),
            compile_commands: None,
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    ))
}

fn read_cmake_cache_value(build_dir: &Path, name: &str) -> Option<String> {
    let content = std::fs::read_to_string(build_dir.join("CMakeCache.txt")).ok()?;
    let prefix = format!("{name}:");
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            if let Some((_, val)) = rest.split_once('=') {
                return Some(val.trim().to_string());
            }
        }
    }
    None
}

/// Build type already configured in the build dir `req` resolves to, so a call without an
/// explicit `build_type` does not silently turn a Release tree into a Debug one.
pub fn configured_cmake_build_type(req: &CcBuildRequest) -> Option<String> {
    let sanitizers = normalize_sanitizers(&req.sanitizers).ok()?;
    read_cmake_cache_value(&effective_build_dir(req, &sanitizers), "CMAKE_BUILD_TYPE").filter(|t| !t.is_empty())
}

/// `-DNAME:TYPE=VALUE` for the options a user set in an existing cache, to carry them over
/// when the cache has to be deleted. Compilers, flags and detected paths are left out: they
/// belong to the old toolchain and CMake finds them again.
fn cmake_user_options(build_dir: &Path) -> Vec<String> {
    const KEPT_CMAKE_VARS: [&str; 4] = [
        "CMAKE_INSTALL_PREFIX",
        "CMAKE_PREFIX_PATH",
        "CMAKE_MODULE_PATH",
        "CMAKE_TOOLCHAIN_FILE",
    ];
    let Ok(content) = std::fs::read_to_string(build_dir.join("CMakeCache.txt")) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|l| !l.starts_with(['#', '/']))
        .filter_map(|l| {
            let (key, value) = l.split_once('=')?;
            let (name, kind) = key.rsplit_once(':')?;
            let keep = if name.starts_with("CMAKE_") {
                KEPT_CMAKE_VARS.contains(&name)
            } else {
                matches!(kind, "BOOL" | "STRING" | "UNINITIALIZED")
            };
            (keep && !name.starts_with('"')).then(|| format!("-D{name}:{kind}={value}"))
        })
        .collect()
}

fn has_static_flag(flags: &str) -> bool {
    flags.split_whitespace().any(|t| t == "-static")
}

fn compiler_matches_cache(cached: &str, requested: &str) -> bool {
    let base = Path::new(cached)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cached)
        .to_ascii_lowercase();
    match requested.trim().to_ascii_lowercase().as_str() {
        "clang" | "clang++" => base.starts_with("clang"),
        "gcc" | "g++" => {
            base.starts_with("gcc") || base.starts_with("g++") || base.ends_with("-gcc") || base.ends_with("-g++")
        }
        _ => true,
    }
}

fn can_skip_cmake_configure(build_path: &Path, req: &CcBuildRequest, sanitizers: &[String]) -> bool {
    if req.reconfigure || !req.extra_args.is_empty() {
        return false;
    }
    if !build_path.join("CMakeCache.txt").is_file() {
        return false;
    }
    let generator = read_cmake_cache_value(build_path, "CMAKE_GENERATOR").unwrap_or_default();
    let has_build_file = match generator.as_str() {
        "Ninja" | "Ninja Multi-Config" => build_path.join("build.ninja").is_file(),
        "Unix Makefiles" => build_path.join("Makefile").is_file(),
        _ => build_path.join("build.ninja").is_file() || build_path.join("Makefile").is_file(),
    };
    if !has_build_file {
        return false;
    }
    if let Some(comp) = req.compiler.as_deref() {
        let cached_c = read_cmake_cache_value(build_path, "CMAKE_C_COMPILER").unwrap_or_default();
        let cached_cxx = read_cmake_cache_value(build_path, "CMAKE_CXX_COMPILER").unwrap_or_default();
        if (!cached_c.is_empty() && !compiler_matches_cache(&cached_c, comp))
            || (!cached_cxx.is_empty() && !compiler_matches_cache(&cached_cxx, comp))
        {
            return false;
        }
    }
    let cached_linker_flags = read_cmake_cache_value(build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
    let expected_san = (!sanitizers.is_empty()).then(|| format!("-fsanitize={}", sanitizers.join(",")));
    match &expected_san {
        Some(flag) => {
            if !cached_linker_flags.split_whitespace().any(|t| t == flag) {
                return false;
            }
        }
        None => {
            if cached_linker_flags.contains("-fsanitize=") {
                return false;
            }
        }
    }
    if let Some(want_static) = req.static_link {
        let is_static = has_static_flag(&cached_linker_flags);
        if want_static != is_static {
            return false;
        }
    }
    let cached_type = read_cmake_cache_value(build_path, "CMAKE_BUILD_TYPE").unwrap_or_default();
    cached_type.eq_ignore_ascii_case(&req.build_type)
}

fn built_executables(build_dir: &Path) -> Vec<PathBuf> {
    let mut exes = Vec::new();
    let mut stack = vec![build_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if path.is_dir() {
                if name_s == "CMakeFiles" || name_s.starts_with('.') {
                    continue;
                }
                stack.push(path);
            } else if is_executable(&path) {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if matches!(ext, "so" | "a" | "o" | "sh" | "py" | "cmake") || name_s.contains(".so.") {
                    continue;
                }
                exes.push(path);
            }
        }
    }
    exes.sort();
    exes
}

fn build_cmake_project(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !req.workspace.join("CMakeLists.txt").is_file() {
        return Err(format!(
            "no CMakeLists.txt in {} (pass `files: [...]` to compile source files directly)",
            req.workspace.display()
        ));
    }
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let cmake = require_tool("cmake")?;
    let ninja = find_tool("ninja");
    let build_path = effective_build_dir(req, &sanitizers);

    let mut warnings = Vec::new();
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let started = Instant::now();
    let mut did_configure = false;

    if !can_skip_cmake_configure(&build_path, req, &sanitizers) {
        did_configure = true;
        let cached_generator = read_cmake_cache_value(&build_path, "CMAKE_GENERATOR");
        let cached_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
        let desired_generator = if ninja.is_some() {
            Some("Ninja")
        } else {
            warnings.push("ninja not found; using CMake default generator".into());
            None
        };
        // Avoid CMake generator/compiler/sanitizer cache mismatch errors when reconfiguring.
        let cached_compiler = |name: &str| {
            read_cmake_cache_value(&build_path, name)
                .filter(|v| !v.is_empty() && !v.ends_with("-NOTFOUND"))
                .map(PathBuf::from)
        };
        let cached_c = cached_compiler("CMAKE_C_COMPILER");
        let cached_cxx = cached_compiler("CMAKE_CXX_COMPILER");
        let requested_compiler = req.compiler.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let compiler_changed = requested_compiler.is_some_and(|comp| {
            [&cached_c, &cached_cxx]
                .into_iter()
                .flatten()
                .any(|c| !compiler_matches_cache(&c.to_string_lossy(), comp))
        });
        let clearing_sanitizers = sanitizers.is_empty() && cached_linker_flags.contains("-fsanitize=");
        let mut kept_options = Vec::new();
        let mut cache_kept = build_path.join("CMakeCache.txt").is_file();
        if compiler_changed
            || clearing_sanitizers
            || cached_generator
                .as_deref()
                .zip(desired_generator)
                .is_some_and(|(cached, desired)| cached != desired && req.reconfigure)
        {
            kept_options = cmake_user_options(&build_path);
            let _ = std::fs::remove_file(build_path.join("CMakeCache.txt"));
            cache_kept = false;
        }
        let mut cfg_args: Vec<String> = vec![
            "-S".into(),
            req.workspace.display().to_string(),
            "-B".into(),
            build_path.display().to_string(),
            format!("-DCMAKE_BUILD_TYPE={}", req.build_type),
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
        ];
        if let Some(gen) = desired_generator {
            let keep_cached = cached_generator
                .as_deref()
                .is_some_and(|c| c != gen && !req.reconfigure && !compiler_changed);
            if !keep_cached {
                cfg_args.extend(["-G".into(), gen.into()]);
            }
        }
        cfg_args.extend(kept_options);
        // Passing a compiler other than the cached one makes CMake throw the whole cache away
        // (user options and build type included), so an existing choice is left alone.
        let has_cached_compiler = cached_c.is_some() || cached_cxx.is_some();
        let (cc_tool, cxx_tool) = match requested_compiler {
            Some("gcc" | "g++" | "clang" | "clang++") | None if has_cached_compiler && cache_kept => (None, None),
            None if has_cached_compiler => (cached_c, cached_cxx),
            Some("gcc") | Some("g++") => (Some(require_tool("gcc")?), find_tool("g++")),
            Some("clang") | Some("clang++") => (Some(require_tool("clang")?), find_tool("clang++")),
            Some(other) => return Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
            None => (find_tool("clang"), find_tool("clang++")),
        };
        if let Some(cc) = cc_tool {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_COMPILER=")) {
                cfg_args.push(format!("-DCMAKE_C_COMPILER={}", cc.display()));
            }
        }
        if let Some(cxx) = cxx_tool {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_COMPILER=")) {
                cfg_args.push(format!("-DCMAKE_CXX_COMPILER={}", cxx.display()));
            }
        }
        let san_flag = (!sanitizers.is_empty()).then(|| format!("-fsanitize={}", sanitizers.join(",")));
        let base_flags = match &san_flag {
            Some(sf) => format!("-Wall -Wextra -fdiagnostics-parseable-fixits {sf} -fno-omit-frame-pointer"),
            None => "-Wall -Wextra -fdiagnostics-parseable-fixits".into(),
        };
        if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS_INIT=")) {
            cfg_args.push(format!("-DCMAKE_C_FLAGS_INIT={base_flags}"));
        }
        if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS_INIT=")) {
            cfg_args.push(format!("-DCMAKE_CXX_FLAGS_INIT={base_flags}"));
        }
        // When sanitizers are requested on an existing build dir, `*_INIT` is ignored by CMake cache,
        // so also set `CMAKE_C_FLAGS` / `CMAKE_CXX_FLAGS` explicitly unless caller overrode them.
        if let Some(sf) = &san_flag {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=")) {
                cfg_args.push(format!("-DCMAKE_C_FLAGS={base_flags}"));
            }
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=")) {
                cfg_args.push(format!("-DCMAKE_CXX_FLAGS={base_flags}"));
            }
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS")) {
                cfg_args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={sf}"));
            }
            if !req
                .extra_args
                .iter()
                .any(|a| a.starts_with("-DCMAKE_SHARED_LINKER_FLAGS"))
            {
                cfg_args.push(format!("-DCMAKE_SHARED_LINKER_FLAGS={sf}"));
            }
        }
        let has_any_san = san_flag.is_some() || has_sanitizer_flag(&req.extra_args);
        if req.static_link == Some(true) {
            if has_any_san {
                warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
            } else if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS")) {
                cfg_args.push("-DCMAKE_EXE_LINKER_FLAGS=-static".into());
            }
        } else if req.static_link == Some(false)
            && has_static_flag(&cached_linker_flags)
            && san_flag.is_none()
            && !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS"))
        {
            let cleaned: Vec<&str> = cached_linker_flags
                .split_whitespace()
                .filter(|t| *t != "-static")
                .collect();
            cfg_args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={}", cleaned.join(" ")));
        }
        cfg_args.extend(req.extra_args.iter().cloned());

        let mut cfg_cmd = Command::new(&cmake);
        cfg_cmd.args(&cfg_args).current_dir(&req.workspace);
        let cfg_cap = run_cmd(&mut cfg_cmd, req.timeout, "cmake configure", None, &req.env, ctx)?;
        let out = clean_text(&cfg_cap.stdout);
        let err = clean_text(&cfg_cap.stderr);
        if !cfg_cap.success() {
            diagnostics.extend(parse_clang_diagnostics(&err));
            absolutize_diagnostics(&mut diagnostics, &[build_path.as_path(), req.workspace.as_path()]);
            return Ok(finish_report(
                ctx,
                RunParts {
                    tool: "cmake".into(),
                    action: "cmake configure".into(),
                    command: full_command(&cmake, &cfg_args),
                    cwd: req.workspace.clone(),
                    cap: cfg_cap,
                    stdout: out,
                    stderr: err,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings,
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ));
        }
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
    }

    let mut build_args = vec!["--build".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        build_args.push("--target".into());
        build_args.push(target.clone());
    }
    let mut build_cmd = Command::new(&cmake);
    build_cmd.args(&build_args).current_dir(&req.workspace);
    let mut cap = run_cmd(&mut build_cmd, req.timeout, "cmake build", None, &req.env, ctx)?;
    cap.elapsed = started.elapsed();

    let b_out = clean_text(&cap.stdout);
    let b_err = clean_text(&cap.stderr);
    combined_stdout.push_str(&b_out);
    combined_stderr.push_str(&b_err);

    diagnostics.extend(parse_clang_diagnostics(&format!("{b_out}\n{b_err}")));
    absolutize_diagnostics(&mut diagnostics, &[build_path.as_path(), req.workspace.as_path()]);

    let compile_commands = build_path
        .join("compile_commands.json")
        .is_file()
        .then(|| build_path.join("compile_commands.json"));
    let executables = if cap.success() {
        built_executables(&build_path)
    } else {
        Vec::new()
    };

    Ok(finish_report(
        ctx,
        RunParts {
            tool: "cmake".into(),
            action: "cmake build".into(),
            command: full_command(&cmake, &build_args),
            cwd: req.workspace.clone(),
            cap,
            stdout: combined_stdout,
            stderr: combined_stderr,
            diagnostics,
            tests: None,
            strace: None,
            output: None,
            executables,
            compile_commands: compile_commands.clone(),
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: did_configure && compile_commands.is_some(),
        },
    ))
}

fn meson_buildtype(build_type: &str) -> &'static str {
    match build_type.trim().to_ascii_lowercase().as_str() {
        "release" => "release",
        "relwithdebinfo" | "debugoptimized" => "debugoptimized",
        "minsizerel" | "minsize" => "minsize",
        _ => "debug",
    }
}

fn build_meson_project(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !req.workspace.join("meson.build").is_file() {
        return Err(format!("no meson.build in {}", req.workspace.display()));
    }
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let meson = require_tool("meson")?;
    let build_path = effective_build_dir(req, &sanitizers);

    let mut warnings = Vec::new();
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let started = Instant::now();
    let mut did_configure = false;

    let already_init = build_path.join("meson-private").is_dir();
    let needs_setup = !build_path.join("build.ninja").is_file() || req.reconfigure || !req.extra_args.is_empty();
    if needs_setup {
        did_configure = true;
        let mut setup_args = vec!["setup".into(), build_path.display().to_string()];
        if already_init {
            setup_args.push("--reconfigure".into());
        }
        setup_args.push(format!("--buildtype={}", meson_buildtype(&req.build_type)));
        if !sanitizers.is_empty() {
            setup_args.push(format!("-Db_sanitize={}", sanitizers.join(",")));
        }
        setup_args.extend(req.extra_args.iter().cloned());

        let mut env = req.env.clone();
        if let Some(comp) = req.compiler.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            match comp {
                "clang" | "clang++" => {
                    env.entry("CC".into()).or_insert_with(|| "clang".into());
                    env.entry("CXX".into()).or_insert_with(|| "clang++".into());
                }
                "gcc" | "g++" => {
                    env.entry("CC".into()).or_insert_with(|| "gcc".into());
                    env.entry("CXX".into()).or_insert_with(|| "g++".into());
                }
                other => return Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
            }
        }
        if req.static_link == Some(true) && !sanitizers.is_empty() {
            warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
        }

        let mut setup_cmd = Command::new(&meson);
        setup_cmd.args(&setup_args).current_dir(&req.workspace);
        let cfg_cap = run_cmd(&mut setup_cmd, req.timeout, "meson setup", None, &env, ctx)?;
        let out = clean_text(&cfg_cap.stdout);
        let err = clean_text(&cfg_cap.stderr);
        if !cfg_cap.success() {
            diagnostics.extend(parse_clang_diagnostics(&format!("{out}\n{err}")));
            absolutize_diagnostics(&mut diagnostics, &[build_path.as_path(), req.workspace.as_path()]);
            return Ok(finish_report(
                ctx,
                RunParts {
                    tool: "meson".into(),
                    action: "meson setup".into(),
                    command: full_command(&meson, &setup_args),
                    cwd: req.workspace.clone(),
                    cap: cfg_cap,
                    stdout: out,
                    stderr: err,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings,
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ));
        }
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
    }

    let mut compile_args = vec!["compile".into(), "-C".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        compile_args.push(target.clone());
    }
    let mut compile_cmd = Command::new(&meson);
    compile_cmd.args(&compile_args).current_dir(&req.workspace);
    let mut cap = run_cmd(&mut compile_cmd, req.timeout, "meson compile", None, &req.env, ctx)?;
    cap.elapsed = started.elapsed();
    let b_out = clean_text(&cap.stdout);
    let b_err = clean_text(&cap.stderr);
    combined_stdout.push_str(&b_out);
    combined_stderr.push_str(&b_err);
    diagnostics.extend(parse_clang_diagnostics(&format!("{b_out}\n{b_err}")));
    absolutize_diagnostics(&mut diagnostics, &[build_path.as_path(), req.workspace.as_path()]);

    let compile_commands = build_path
        .join("compile_commands.json")
        .is_file()
        .then(|| build_path.join("compile_commands.json"));
    let executables = if cap.success() {
        built_executables(&build_path)
    } else {
        Vec::new()
    };

    Ok(finish_report(
        ctx,
        RunParts {
            tool: "meson".into(),
            action: "meson build".into(),
            command: full_command(&meson, &compile_args),
            cwd: req.workspace.clone(),
            cap,
            stdout: combined_stdout,
            stderr: combined_stderr,
            diagnostics,
            tests: None,
            strace: None,
            output: None,
            executables,
            compile_commands: compile_commands.clone(),
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: did_configure && compile_commands.is_some(),
        },
    ))
}

fn build_make_project(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !has_makefile(&req.workspace) {
        return Err(format!("no Makefile in {}", req.workspace.display()));
    }
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let make = require_tool("make")?;
    let jobs = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut args = vec![format!("-j{jobs}")];
    if let Some(target) = &req.target {
        args.push(target.clone());
    }
    if let Some(comp) = req.compiler.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        match comp {
            "clang" | "clang++" => {
                args.push("CC=clang".into());
                args.push("CXX=clang++".into());
            }
            "gcc" | "g++" => {
                args.push("CC=gcc".into());
                args.push("CXX=g++".into());
            }
            other => return Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
        }
    }
    args.extend(req.extra_args.iter().cloned());

    let mut warnings = Vec::new();
    if !sanitizers.is_empty() {
        warnings.push(format!(
            "`sanitizers` is not injected automatically into Makefile builds (pass CFLAGS/LDFLAGS in `extra_args` or `env` for `-fsanitize={}`)",
            sanitizers.join(",")
        ));
    }

    let mut cmd = Command::new(&make);
    cmd.args(&args).current_dir(&req.workspace);
    let cap = run_cmd(&mut cmd, req.timeout, "make", None, &req.env, ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut diagnostics = parse_clang_diagnostics(&format!("{stdout}\n{stderr}"));
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
    let compile_commands = find_compile_db_dir(&req.workspace, None).map(|d| d.join("compile_commands.json"));

    Ok(finish_report(
        ctx,
        RunParts {
            tool: "make".into(),
            action: "make build".into(),
            command: full_command(&make, &args),
            cwd: req.workspace.clone(),
            cap,
            stdout,
            stderr,
            diagnostics,
            tests: None,
            strace: None,
            output: None,
            executables: Vec::new(),
            compile_commands,
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    ))
}

#[derive(Debug, Clone)]
pub struct CcTestRequest {
    pub build: CcBuildRequest,
    pub build_first: bool,
    pub filter: Option<String>,
}

fn makefile_test_target(workspace: &Path) -> &'static str {
    for name in ["GNUmakefile", "Makefile", "makefile"] {
        if let Ok(content) = std::fs::read_to_string(workspace.join(name)) {
            let has_target = |t: &str| {
                let prefix = format!("{t}:");
                content.lines().any(|l| l.starts_with(&prefix))
            };
            if has_target("test") {
                return "test";
            }
            if has_target("check") {
                return "check";
            }
        }
    }
    "test"
}

pub fn run_cc_test(req: &CcTestRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    let sys = detect_build_system(&req.build.workspace, req.build.build_system.as_deref())?;
    let sanitizers = normalize_sanitizers(&req.build.sanitizers)?;
    let mut refresh_clangd = false;
    if req.build_first {
        let build_report = match sys {
            BuildSystem::CMake => build_cmake_project(&req.build, ctx)?,
            BuildSystem::Meson => build_meson_project(&req.build, ctx)?,
            BuildSystem::Make => build_make_project(&req.build, ctx)?,
        };
        refresh_clangd = build_report.refresh_clangd;
        if !build_report.ok {
            return Ok(build_report);
        }
    }

    match sys {
        BuildSystem::CMake => {
            let ctest = require_tool("ctest")?;
            let build_path = effective_build_dir(&req.build, &sanitizers);
            let mut args = vec![
                "--test-dir".into(),
                build_path.display().to_string(),
                "--output-on-failure".into(),
            ];
            if let Some(f) = &req.filter {
                args.push("-R".into());
                args.push(f.clone());
            }
            let mut cmd = Command::new(&ctest);
            cmd.args(&args).current_dir(&req.build.workspace);
            let cap = run_cmd(&mut cmd, req.build.timeout, "ctest", None, &req.build.env, ctx)?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let tests = parse_ctest(&stdout);

            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "ctest".into(),
                    action: "ctest".into(),
                    command: full_command(&ctest, &args),
                    cwd: req.build.workspace.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics: Vec::new(),
                    tests,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd,
                },
            ))
        }
        BuildSystem::Meson => {
            let meson = require_tool("meson")?;
            let build_path = effective_build_dir(&req.build, &sanitizers);
            let mut args = vec![
                "test".into(),
                "-C".into(),
                build_path.display().to_string(),
                "--print-errorlogs".into(),
            ];
            if let Some(f) = &req.filter {
                args.push(f.clone());
            }
            let mut cmd = Command::new(&meson);
            cmd.args(&args).current_dir(&req.build.workspace);
            let cap = run_cmd(&mut cmd, req.build.timeout, "meson test", None, &req.build.env, ctx)?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let tests = parse_meson_test(&format!("{stdout}\n{stderr}"));
            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "meson".into(),
                    action: "meson test".into(),
                    command: full_command(&meson, &args),
                    cwd: req.build.workspace.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics: Vec::new(),
                    tests,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd,
                },
            ))
        }
        BuildSystem::Make => {
            let make = require_tool("make")?;
            let target = makefile_test_target(&req.build.workspace);
            let mut args = vec![target.to_string()];
            args.extend(req.build.extra_args.iter().cloned());
            let mut cmd = Command::new(&make);
            cmd.args(&args).current_dir(&req.build.workspace);
            let cap = run_cmd(
                &mut cmd,
                req.build.timeout,
                &format!("make {target}"),
                None,
                &req.build.env,
                ctx,
            )?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let mut diagnostics = parse_clang_diagnostics(&format!("{stdout}\n{stderr}"));
            absolutize_diagnostics(&mut diagnostics, &[req.build.workspace.as_path()]);
            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "make".into(),
                    action: format!("make {target}"),
                    command: full_command(&make, &args),
                    cwd: req.build.workspace.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: true,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// cc_lint_format
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CcLintFormatRequest {
    pub workspace: PathBuf,
    pub tool: String,
    pub mode: String,
    pub files: Vec<String>,
    pub build_dir: Option<String>,
    pub extra_args: Vec<String>,
    pub timeout: Duration,
}

fn has_clang_tidy_config(files: &[PathBuf], workspace: &Path) -> bool {
    let start = files.first().and_then(|f| f.parent()).unwrap_or(workspace);
    start
        .ancestors()
        .any(|d| d.join(".clang-tidy").is_file() || d.join("_clang-tidy").is_file())
}

fn find_compile_db_dir(workspace: &Path, explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(b) = explicit {
        let p = if Path::new(b).is_absolute() {
            PathBuf::from(b)
        } else {
            workspace.join(b)
        };
        if p.join("compile_commands.json").is_file() {
            return Some(p);
        }
    }
    for rel in ["", "build", "build-san", "builddir", "out/build"] {
        let p = if rel.is_empty() {
            workspace.to_path_buf()
        } else {
            workspace.join(rel)
        };
        if p.join("compile_commands.json").is_file() {
            return Some(p);
        }
    }
    None
}

pub fn run_cc_lint_format(req: &CcLintFormatRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    let resolved_files: Vec<PathBuf> = req
        .files
        .iter()
        .map(|f| {
            let p = PathBuf::from(f);
            if p.is_absolute() {
                p
            } else {
                req.workspace.join(p)
            }
        })
        .collect();
    for f in &resolved_files {
        if !f.is_file() {
            return Err(format!("file does not exist: {}", f.display()));
        }
    }

    let fix = match req.mode.as_str() {
        "check" => false,
        "fix" => true,
        other => return Err(format!("unsupported mode `{other}` (use `check` or `fix`)")),
    };

    match req.tool.as_str() {
        "clang-format" => {
            let bin = require_tool("clang-format")?;
            let mut args: Vec<String> = if fix {
                vec!["-i".into()]
            } else {
                vec!["--dry-run".into(), "--Werror".into()]
            };
            args.extend(req.extra_args.iter().cloned());
            args.extend(resolved_files.iter().map(|f| f.display().to_string()));
            let mut cmd = Command::new(&bin);
            cmd.args(&args).current_dir(&req.workspace);
            let empty_env = BTreeMap::new();
            let cap = run_cmd(&mut cmd, req.timeout, "clang-format", None, &empty_env, ctx)?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let mut diagnostics = parse_clang_diagnostics(&stderr);
            absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "clang-format".into(),
                    action: format!("clang-format ({})", req.mode),
                    command: full_command(&bin, &args),
                    cwd: req.workspace.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ))
        }
        "clang-tidy" => {
            let bin = require_tool("clang-tidy")?;
            let mut args: Vec<String> = Vec::new();
            let (tidy_extra, compiler_extra): (&[String], &[String]) =
                match req.extra_args.iter().position(|a| a == "--") {
                    Some(idx) => (&req.extra_args[..idx], &req.extra_args[idx + 1..]),
                    None => (req.extra_args.as_slice(), &[]),
                };
            let user_set_checks = tidy_extra
                .iter()
                .any(|a| a == "-checks" || a == "--checks" || a.starts_with("-checks=") || a.starts_with("--checks="));
            let db_dir = find_compile_db_dir(&req.workspace, req.build_dir.as_deref());
            if let Some(db) = &db_dir {
                args.push("-p".into());
                args.push(db.display().to_string());
            }
            if !user_set_checks && !has_clang_tidy_config(&resolved_files, &req.workspace) {
                args.push("-checks=clang-analyzer-*,bugprone-*,performance-*,portability-*".into());
            }
            if fix {
                args.push("--fix".into());
                args.push("--fix-errors".into());
            }
            args.extend(tidy_extra.iter().cloned());
            args.extend(resolved_files.iter().map(|f| f.display().to_string()));
            if db_dir.is_none() || !compiler_extra.is_empty() {
                args.push("--".into());
                if db_dir.is_none() && !compiler_extra.iter().any(|a| a.starts_with("-std=")) {
                    if resolved_files.iter().any(|f| is_cpp_source(f)) {
                        args.push("-std=c++20".into());
                    } else {
                        args.push("-std=c17".into());
                    }
                }
                args.extend(compiler_extra.iter().cloned());
            }
            let mut cmd = Command::new(&bin);
            cmd.args(&args).current_dir(&req.workspace);
            let empty_env = BTreeMap::new();
            let cap = run_cmd(&mut cmd, req.timeout, "clang-tidy", None, &empty_env, ctx)?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let mut diagnostics = parse_clang_diagnostics(&format!("{stdout}\n{stderr}"));
            absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "clang-tidy".into(),
                    action: format!("clang-tidy ({})", req.mode),
                    command: full_command(&bin, &args),
                    cwd: req.workspace.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ))
        }
        other => Err(format!(
            "unsupported tool `{other}` (use `clang-format` or `clang-tidy`)"
        )),
    }
}

// ---------------------------------------------------------------------------
// run_program
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ProgramRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
    /// `"direct"` (default), `"valgrind"`, or `"strace"`.
    pub runner: String,
    pub timeout: Duration,
}

pub fn resolve_program(program: &Path, cwd: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() {
        if !program.is_file() {
            return Err(format!("program does not exist: {}", program.display()));
        }
        if !is_executable(program) {
            return Err(format!(
                "program is not executable: {} (check permissions / chmod +x)",
                program.display()
            ));
        }
        return Ok(program.to_path_buf());
    }
    let joined = cwd.join(program);
    if is_executable(&joined) {
        return Ok(joined);
    }
    if program.components().count() == 1 {
        if let Some(found) = find_tool(&program.to_string_lossy()) {
            return Ok(found);
        }
    }
    if joined.is_file() {
        return Err(format!(
            "program is not executable: {} (check permissions / chmod +x)",
            joined.display()
        ));
    }
    Err(format!(
        "program not found: {} (checked {})",
        program.display(),
        joined.display()
    ))
}

pub fn run_program(req: &ProgramRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    let exe = resolve_program(&req.program, &req.cwd)?;
    let label = exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("program")
        .to_string();

    match req.runner.as_str() {
        "" | "direct" => {
            let mut cmd = Command::new(&exe);
            cmd.args(&req.args).current_dir(&req.cwd);
            let cap = run_cmd_inner(
                &mut cmd,
                req.timeout,
                &label,
                req.stdin.as_deref().map(str::as_bytes),
                &req.env,
                false,
                ctx,
            )?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let mut warnings = Vec::new();
            if stderr.contains("error while loading shared libraries:") {
                warnings
                    .push("missing shared library detected; inspect with `ldd` or check LD_LIBRARY_PATH/RPATH".into());
            }

            Ok(finish_report(
                ctx,
                RunParts {
                    tool: label.clone(),
                    action: format!("run `{label}`"),
                    command: full_command(&exe, &req.args),
                    cwd: req.cwd.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics: Vec::new(),
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings,
                    keep_program_output: true,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ))
        }
        "valgrind" => {
            let valgrind = require_tool("valgrind")?;
            let log_file =
                tempfile::NamedTempFile::new().map_err(|e| format!("failed to create valgrind log file: {e}"))?;
            let log_path = log_file.path().to_path_buf();
            let mut vg_args: Vec<String> = vec![
                "--leak-check=full".into(),
                "--show-leak-kinds=definite,indirect".into(),
                "--track-origins=yes".into(),
                "--error-exitcode=99".into(),
                format!("--log-file={}", log_path.display()),
                "--".into(),
                exe.display().to_string(),
            ];
            vg_args.extend(req.args.iter().cloned());

            let mut cmd = Command::new(&valgrind);
            cmd.args(&vg_args).current_dir(&req.cwd);
            let cap = run_cmd(
                &mut cmd,
                req.timeout,
                &format!("valgrind {label}"),
                req.stdin.as_deref().map(str::as_bytes),
                &req.env,
                ctx,
            )?;
            let stdout = clean_text(&cap.stdout);
            let mut stderr = clean_text(&cap.stderr);
            let raw_log = std::fs::read_to_string(&log_path).unwrap_or_default();
            let vg = parse_valgrind(&raw_log);
            let mut diagnostics = vg.diagnostics;
            absolutize_diagnostics(&mut diagnostics, &[req.cwd.as_path()]);
            let mut warnings = vg.leak_summary;
            if stderr.contains("error while loading shared libraries:") {
                warnings
                    .push("missing shared library detected; inspect with `ldd` or check LD_LIBRARY_PATH/RPATH".into());
            }
            let has_vg_err = vg.error_count > 0 || !diagnostics.is_empty();
            let issue_override = has_vg_err.then(|| {
                format!(
                    "Valgrind: {}",
                    vg.summary.as_deref().unwrap_or("memory error(s) detected")
                )
            });
            if ctx.verbose && !raw_log.trim().is_empty() {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(&clean_text(&raw_log));
            }
            let ok_override =
                Some(cap.success() && !has_vg_err && cap.status.and_then(describe_crash_status).is_none());
            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "valgrind".into(),
                    action: format!("valgrind `{label}`"),
                    command: full_command(&valgrind, &vg_args),
                    cwd: req.cwd.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics,
                    tests: None,
                    strace: None,
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings,
                    keep_program_output: true,
                    ok_override,
                    issue_override,
                    refresh_clangd: false,
                },
            ))
        }
        "strace" => {
            let strace = require_tool("strace")?;
            let trace_file =
                tempfile::NamedTempFile::new().map_err(|e| format!("failed to create strace log file: {e}"))?;
            let trace_path = trace_file.path().to_path_buf();
            let mut st_args: Vec<String> = vec![
                "-f".into(),
                "-s".into(),
                "120".into(),
                "-o".into(),
                trace_path.display().to_string(),
                "--".into(),
                exe.display().to_string(),
            ];
            st_args.extend(req.args.iter().cloned());

            let mut cmd = Command::new(&strace);
            cmd.args(&st_args).current_dir(&req.cwd);
            let cap = run_cmd(
                &mut cmd,
                req.timeout,
                &format!("strace {label}"),
                req.stdin.as_deref().map(str::as_bytes),
                &req.env,
                ctx,
            )?;
            let stdout = clean_text(&cap.stdout);
            let mut stderr = clean_text(&cap.stderr);
            let raw_trace = std::fs::read_to_string(&trace_path).unwrap_or_default();
            let st_report = parse_strace(&raw_trace);
            if ctx.verbose && !raw_trace.trim().is_empty() {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(&clean_text(&raw_trace));
            }
            let mut warnings = Vec::new();
            if stderr.contains("error while loading shared libraries:") {
                warnings
                    .push("missing shared library detected; inspect with `ldd` or check LD_LIBRARY_PATH/RPATH".into());
            }
            Ok(finish_report(
                ctx,
                RunParts {
                    tool: "strace".into(),
                    action: format!("strace `{label}`"),
                    command: full_command(&strace, &st_args),
                    cwd: req.cwd.clone(),
                    cap,
                    stdout,
                    stderr,
                    diagnostics: Vec::new(),
                    tests: None,
                    strace: Some(st_report),
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings,
                    keep_program_output: true,
                    ok_override: None,
                    issue_override: None,
                    refresh_clangd: false,
                },
            ))
        }
        other => Err(format!(
            "unsupported runner `{other}` (use `direct`, `valgrind`, or `strace`)"
        )),
    }
}

// ---------------------------------------------------------------------------
// debug_run (LLDB / rust-lldb batch mode with GDB / rust-gdb fallback)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DebugRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
    pub breakpoints: Vec<String>,
    pub commands: Vec<String>,
    pub debugger: Option<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugReport {
    pub ok: bool,
    pub summary: String,
    pub debugger: String,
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
    #[serde(skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub transcript: String,
    #[serde(skip_serializing_if = "is_false")]
    pub transcript_omitted: bool,
}

fn escape_lldb_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '='))
    {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

fn breakpoint_command(spec: &str) -> String {
    let spec = spec.trim();
    if let Some((file, line)) = spec.rsplit_once(':') {
        if line.chars().all(|c| c.is_ascii_digit()) && !line.is_empty() {
            return format!("breakpoint set --file {} --line {line}", escape_lldb_arg(file));
        }
    }
    format!("breakpoint set --name {}", escape_lldb_arg(spec))
}

fn lldb_args(req: &DebugRequest, program: &Path, stdin_file: Option<&Path>) -> Vec<String> {
    let mut args = vec!["--batch".into(), "--no-lldbinit".into()];
    if let Some(path) = stdin_file {
        args.push("-o".into());
        args.push(format!(
            "settings set target.input-path {}",
            escape_lldb_arg(&path.display().to_string())
        ));
    }
    for (k, v) in &req.env {
        args.push("-o".into());
        args.push(format!(
            "settings set target.env-vars {}",
            escape_lldb_arg(&format!("{k}={v}"))
        ));
    }
    for bp in &req.breakpoints {
        args.push("-o".into());
        args.push(breakpoint_command(bp));
    }
    args.push("-o".into());
    args.push("run".into());
    // In `lldb --batch`, `-k` (`--one-line-on-crash`) ONLY runs on crashes, NOT on
    // breakpoints. When breakpoints are requested, run the inspection commands via `-o`
    // (after `run` stops at the breakpoint) AND also attach `-k` in case the target
    // crashes before hitting the breakpoint.
    if !req.breakpoints.is_empty() {
        args.push("-o".into());
        args.push("thread backtrace".into());
        args.push("-o".into());
        args.push("frame variable".into());
        for extra in &req.commands {
            args.push("-o".into());
            args.push(extra.clone());
        }
        args.push("-o".into());
        args.push("quit".into());
    }
    args.push("-k".into());
    args.push("thread backtrace".into());
    args.push("-k".into());
    args.push("frame variable".into());
    for extra in &req.commands {
        args.push("-k".into());
        args.push(extra.clone());
    }
    args.push("-k".into());
    args.push("quit".into());
    args.push("--".into());
    args.push(program.display().to_string());
    args.extend(req.args.iter().cloned());
    args
}

fn gdb_args(req: &DebugRequest, program: &Path, stdin_file: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "--batch".into(),
        "-nx".into(),
        "-ex".into(),
        "set pagination off".into(),
        "-ex".into(),
        "set confirm off".into(),
    ];
    for (k, v) in &req.env {
        args.push("-ex".into());
        args.push(format!("set environment {k}={v}"));
    }
    for bp in &req.breakpoints {
        args.push("-ex".into());
        args.push(format!("break {}", bp.trim()));
    }
    args.push("-ex".into());
    if let Some(path) = stdin_file {
        let escaped = path.display().to_string().replace('\'', "'\\''");
        args.push(format!("run < '{escaped}'"));
    } else {
        args.push("run".into());
    }
    args.push("-ex".into());
    args.push("bt".into());
    args.push("-ex".into());
    args.push(format!("echo {GDB_VARS_BEGIN}\\n"));
    args.push("-ex".into());
    args.push("info args".into());
    args.push("-ex".into());
    args.push("info locals".into());
    args.push("-ex".into());
    args.push(format!("echo {GDB_VARS_END}\\n"));
    for extra in &req.commands {
        args.push("-ex".into());
        args.push(extra.clone());
    }
    args.push("--args".into());
    args.push(program.display().to_string());
    args.extend(req.args.iter().cloned());
    args
}

fn debug_summary(
    o: &LldbOutcome,
    ok: bool,
    timed_out: bool,
    cancelled: bool,
    timeout: Duration,
    transcript: &str,
) -> String {
    if cancelled {
        return "debug_run cancelled.".into();
    }
    if timed_out {
        return format!("debug_run timed out after {:.0}s.", timeout.as_secs_f64());
    }
    let bp_warn = if o.unresolved_breakpoints.is_empty() {
        String::new()
    } else {
        let joined = o
            .unresolved_breakpoints
            .iter()
            .map(|s| s.trim_end_matches('.'))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" Warning: unresolved breakpoint(s): {joined}.")
    };
    if let Some(reason) = &o.stop_reason {
        let top = o
            .backtrace
            .first()
            .map(|f| {
                let loc = match (&f.file, f.line) {
                    (Some(file), Some(line)) => format!(" at {file}:{line}"),
                    _ => String::new(),
                };
                format!(" in `{}`{loc}", f.function)
            })
            .unwrap_or_default();
        return format!("stopped: {reason}{top}.{bp_warn}");
    }
    if let Some(code) = o.exit_status {
        return format!("program exited with status {code}.{bp_warn}");
    }
    if !ok {
        let detail = first_error_line(&[transcript])
            .map(|l| format!(": {}", clip_line(&l, 160)))
            .unwrap_or_else(|| ": debugger failed to launch target".into());
        return format!("debug_run failed{detail}");
    }
    format!("debug session completed.{bp_warn}")
}

/// Detect whether `exe` is likely a Rust binary so `rust-lldb` / `rust-gdb` pretty-printers are used.
fn is_rust_binary(exe: &Path) -> bool {
    let has_target_comp = exe.components().any(|c| c.as_os_str() == "target");
    if has_target_comp && exe.ancestors().any(|a| a.join("Cargo.toml").is_file()) {
        return true;
    }
    let Ok(mut f) = std::fs::File::open(exe) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    let len = meta.len();
    let tail_size = len.min(512 * 1024) as usize;
    if tail_size == 0 {
        return false;
    }
    if f.seek(SeekFrom::End(-(tail_size as i64))).is_err() {
        return false;
    }
    let mut buf = vec![0u8; tail_size];
    if f.read_exact(&mut buf).is_err() {
        return false;
    }
    buf.windows(b"rust_eh_personality".len())
        .any(|w| w == b"rust_eh_personality")
        || buf.windows(b"rustc/".len()).any(|w| w == b"rustc/")
}

fn resolve_debugger(requested: Option<&str>, exe: &Path) -> Result<(PathBuf, bool), String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some("lldb") => Ok((require_tool("lldb")?, false)),
        Some("rust-lldb") => Ok((require_tool("rust-lldb")?, false)),
        Some("gdb") => Ok((require_tool("gdb")?, true)),
        Some("rust-gdb") => Ok((require_tool("rust-gdb")?, true)),
        Some(other) => Err(format!(
            "unsupported debugger `{other}` (use `lldb`, `gdb`, `rust-lldb`, or `rust-gdb`)"
        )),
        None => {
            if is_rust_binary(exe) {
                if let Some(rlldb) = find_tool("rust-lldb") {
                    return Ok((rlldb, false));
                }
                if let Some(lldb) = find_tool("lldb") {
                    return Ok((lldb, false));
                }
                if let Some(rgdb) = find_tool("rust-gdb") {
                    return Ok((rgdb, true));
                }
                if let Some(gdb) = find_tool("gdb") {
                    return Ok((gdb, true));
                }
            } else {
                if let Some(lldb) = find_tool("lldb") {
                    return Ok((lldb, false));
                }
                if let Some(gdb) = find_tool("gdb") {
                    return Ok((gdb, true));
                }
            }
            Err("neither `lldb` nor `gdb` found on PATH".into())
        }
    }
}

pub fn run_debug(req: &DebugRequest, ctx: &CallContext) -> Result<DebugReport, String> {
    let exe = resolve_program(&req.program, &req.cwd)?;
    let (debugger, is_gdb) = resolve_debugger(req.debugger.as_deref(), &exe)?;
    let stdin_tmp = match &req.stdin {
        Some(text) => {
            let mut f = tempfile::NamedTempFile::new()
                .map_err(|e| format!("failed to create stdin temp file for debugger: {e}"))?;
            f.write_all(text.as_bytes())
                .map_err(|e| format!("failed to write stdin temp file: {e}"))?;
            f.flush().map_err(|e| format!("failed to flush stdin temp file: {e}"))?;
            Some(f)
        }
        None => None,
    };
    let stdin_path = stdin_tmp.as_ref().map(|f| f.path());
    let args = if is_gdb {
        gdb_args(req, &exe, stdin_path)
    } else {
        lldb_args(req, &exe, stdin_path)
    };

    let mut cmd = Command::new(&debugger);
    cmd.args(&args).current_dir(&req.cwd);
    let label = debugger
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(if is_gdb { "gdb" } else { "lldb" });
    let empty_env = BTreeMap::new();
    let cap = run_cmd(&mut cmd, req.timeout, label, None, &empty_env, ctx)?;
    let transcript_full = clean_text(&format!("{}\n{}", cap.stdout, cap.stderr));
    let outcome = if is_gdb {
        parse_gdb(&transcript_full)
    } else {
        parse_lldb(&transcript_full)
    };

    let parsed_useful = outcome.stop_reason.is_some() || !outcome.backtrace.is_empty() || outcome.exit_status.is_some();
    // Both LLDB and GDB exit with status 1 when post-`run` commands (`bt`) run after a clean exit,
    // so check whether the target actually launched/stopped/exited rather than raw debugger rc alone.
    let ok = !cap.timed_out() && !cap.cancelled && (outcome.launched || outcome.exit_status.is_some());
    let keep_transcript = ctx.verbose || !req.commands.is_empty() || !parsed_useful || !ok;
    let (transcript, transcript_omitted) = if keep_transcript {
        let (t, _) = truncate_tail(&transcript_full, MAX_STDOUT_CHARS);
        (t, false)
    } else {
        (String::new(), !transcript_full.trim().is_empty())
    };

    let summary = debug_summary(
        &outcome,
        ok,
        cap.timed_out(),
        cap.cancelled,
        req.timeout,
        &transcript_full,
    );
    Ok(DebugReport {
        ok,
        summary,
        debugger: debugger.display().to_string(),
        stop_reason: outcome.stop_reason,
        exit_status: outcome.exit_status,
        backtrace: outcome.backtrace,
        variables: outcome.variables,
        unresolved_breakpoints: outcome.unresolved_breakpoints,
        timed_out: cap.timed_out(),
        cancelled: cap.cancelled,
        elapsed_ms: cap.elapsed.as_millis() as u64,
        transcript,
        transcript_omitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn resolve_program_prefers_path_over_non_executable_file() {
        let tmp = tempfile::tempdir().unwrap();
        // Create a non-executable regular file named "sh" in cwd.
        let fake = tmp.path().join("sh");
        std::fs::write(&fake, "not executable").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o644)).unwrap();

        // Bare "sh" should resolve to system `/bin/sh` or `/usr/bin/sh`, not the non-executable file.
        let resolved = resolve_program(Path::new("sh"), tmp.path()).unwrap();
        assert_ne!(resolved, fake);
        assert!(is_executable(&resolved));

        // Explicit relative "./sh" must return a clear non-executable error.
        let err = resolve_program(Path::new("./sh"), tmp.path()).unwrap_err();
        assert!(err.contains("not executable"), "{err}");
    }

    #[test]
    fn cc_build_gnu_ld_error_and_compile_only_multi_file() {
        if find_tool("clang").is_none() && find_tool("gcc").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ctx = CallContext::default();

        // 1. GNU ld undefined reference is extracted (not hidden behind generic driver error).
        let link_c = tmp.path().join("link_err.c");
        std::fs::write(
            &link_c,
            "extern void missing_fn(void);\nint main(void) { missing_fn(); return 0; }\n",
        )
        .unwrap();
        let rep = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![link_c],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: None,
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(!rep.ok);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.code.as_deref() == Some("linker") && d.message.contains("missing_fn")),
            "{rep:?}"
        );

        // 2. Compile-only `-c` with 2 source files does not inject `-o` and succeeds.
        let a_c = tmp.path().join("a.c");
        let b_c = tmp.path().join("b.c");
        std::fs::write(&a_c, "int a(void) { return 1; }\n").unwrap();
        std::fs::write(&b_c, "int b(void) { return 2; }\n").unwrap();
        let rep = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![a_c, b_c],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: None,
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: vec!["-c".into()],
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(rep.ok, "{rep:?}");
    }

    #[test]
    fn debug_run_breakpoints_crashes_invalid_target_and_gdb_fallback() {
        if find_tool("clang").is_none() && find_tool("gcc").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ctx = CallContext::default();
        let src = tmp.path().join("dbg.c");
        std::fs::write(
            &src,
            "int helper(int x) { int y = x * 2; return y + 1; }\nint main(void) { return helper(20) - 41; }\n",
        )
        .unwrap();
        let build = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![src],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: None,
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        let bin = build.output.unwrap();

        for dbg_name in ["lldb", "gdb"] {
            if find_tool(dbg_name).is_none() {
                continue;
            }
            let rep = run_debug(
                &DebugRequest {
                    program: bin.clone(),
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: BTreeMap::new(),
                    breakpoints: vec!["helper".into()],
                    commands: vec!["p x".into()],
                    debugger: Some(dbg_name.into()),
                    timeout: Duration::from_secs(20),
                },
                &ctx,
            )
            .unwrap();
            assert!(rep.ok, "{dbg_name}: {rep:?}");
            assert!(rep.backtrace.len() >= 2, "{dbg_name} missing full backtrace: {rep:?}");
            assert!(
                rep.variables.iter().any(|v| v.contains("x = 20")),
                "{dbg_name} missing locals/args: {rep:?}"
            );
            assert!(rep.transcript.contains("20"), "{dbg_name} missing p x output: {rep:?}");

            // Non-ELF executable file must report ok: false.
            let bad = tmp.path().join("bad_exe");
            std::fs::write(&bad, "not an elf binary\n").unwrap();
            std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
            let bad_rep = run_debug(
                &DebugRequest {
                    program: bad,
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: BTreeMap::new(),
                    breakpoints: Vec::new(),
                    commands: Vec::new(),
                    debugger: Some(dbg_name.into()),
                    timeout: Duration::from_secs(20),
                },
                &ctx,
            )
            .unwrap();
            assert!(!bad_rep.ok, "{dbg_name} must fail on non-ELF: {bad_rep:?}");
        }
    }

    #[test]
    fn cmake_reconfigure_keeps_user_compiler_options_and_build_type() {
        let (Some(gcc), Some(_), Some(cmake)) = (find_tool("gcc"), find_tool("clang"), find_tool("cmake")) else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().to_path_buf();
        std::fs::write(
            ws.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.16)\nproject(p C)\noption(FOO \"foo\" OFF)\nadd_executable(p m.c)\n",
        )
        .unwrap();
        std::fs::write(ws.join("m.c"), "int main(void) { return 0; }\n").unwrap();
        let build = ws.join("build");
        let configured = Command::new(cmake)
            .arg("-S")
            .arg(&ws)
            .arg("-B")
            .arg(&build)
            .arg(format!("-DCMAKE_C_COMPILER={}", gcc.display()))
            .args(["-DFOO=ON", "-DCMAKE_BUILD_TYPE=Debug"])
            .output()
            .unwrap();
        assert!(configured.status.success(), "{configured:?}");

        let mut req = CcBuildRequest {
            workspace: ws,
            files: Vec::new(),
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Release".into(),
            target: None,
            compiler: None,
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(120),
        };
        let cached = |name: &str| read_cmake_cache_value(&build, name).unwrap_or_default();

        // Only the build type changes: the gcc tree and FOO=ON stay.
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(rep.ok, "{}", rep.summary);
        assert!(compiler_matches_cache(&cached("CMAKE_C_COMPILER"), "gcc"));
        assert_eq!(
            (cached("FOO").as_str(), cached("CMAKE_BUILD_TYPE").as_str()),
            ("ON", "Release")
        );
        assert_eq!(configured_cmake_build_type(&req).as_deref(), Some("Release"));

        // An explicit compiler switch needs a new cache, but keeps the user's options.
        req.compiler = Some("clang".into());
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(rep.ok, "{}", rep.summary);
        assert!(compiler_matches_cache(&cached("CMAKE_C_COMPILER"), "clang"));
        assert_eq!(
            (cached("FOO").as_str(), cached("CMAKE_BUILD_TYPE").as_str()),
            ("ON", "Release")
        );
    }

    #[test]
    fn has_sanitizer_flag_catches_cmake_wrapped_flags() {
        assert!(has_sanitizer_flag(&["-fsanitize=address".into()]));
        assert!(has_sanitizer_flag(&[
            "-DCMAKE_CXX_FLAGS=-fsanitize=address,undefined".into()
        ]));
        assert!(!has_sanitizer_flag(&["-O2".into()]));
    }

    #[test]
    fn normalize_sanitizers_handles_aliases_and_rejects_conflicts() {
        assert_eq!(
            normalize_sanitizers(&["asan".into(), "ubsan,address".into()]).unwrap(),
            vec!["address".to_string(), "undefined".to_string()]
        );
        assert!(normalize_sanitizers(&["address".into(), "thread".into()]).is_err());
        assert!(normalize_sanitizers(&["bogus".into()]).is_err());

        // Rust binary detection prefers `rust-lldb` when installed.
        let tmp = tempfile::tempdir().unwrap();
        let target_bin = tmp.path().join("target/debug/my_rust_app");
        std::fs::create_dir_all(target_bin.parent().unwrap()).unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::write(&target_bin, b"fake").unwrap();
        assert!(is_rust_binary(&target_bin));
        if find_tool("rust-lldb").is_some() {
            let (dbg, is_gdb) = resolve_debugger(None, &target_bin).unwrap();
            assert!(!is_gdb && dbg.file_name().unwrap() == "rust-lldb", "{dbg:?}");
        }
    }

    #[test]
    fn run_program_env_valgrind_strace_and_debug_stdin_env_unresolved_bp() {
        if find_tool("clang").is_none() && find_tool("gcc").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ctx = CallContext::default();
        let src = tmp.path().join("probe.c");
        std::fs::write(
            &src,
            concat!(
                "#include <stdio.h>\n",
                "#include <stdlib.h>\n",
                "int main(void) {\n",
                "  char buf[64] = {0};\n",
                "  const char *v = getenv(\"ANVIL_ENV_TEST\");\n",
                "  if (fgets(buf, sizeof buf, stdin)) printf(\"IN=%s\", buf);\n",
                "  printf(\"ENV=%s\\n\", v ? v : \"NONE\");\n",
                "  FILE *f = fopen(\"/nonexistent_anvil_strace_probe_xyz\", \"r\");\n",
                "  if (f) fclose(f);\n",
                "  if (getenv(\"ANVIL_DO_LEAK\")) {\n",
                "    int *p = (int *)malloc(16);\n",
                "    p[0] = 7;\n",
                "  }\n",
                "  return 0;\n",
                "}\n",
            ),
        )
        .unwrap();

        let build = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![src],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: None,
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(build.ok, "{build:?}");
        let bin = build.output.unwrap();

        // 1. Direct run with custom env + stdin.
        let mut env = BTreeMap::new();
        env.insert("ANVIL_ENV_TEST".into(), "from_anvil_42".into());
        let direct = run_program(
            &ProgramRequest {
                program: bin.clone(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: Some("stdin_ok\n".into()),
                env: env.clone(),
                runner: "direct".into(),
                timeout: Duration::from_secs(15),
            },
            &ctx,
        )
        .unwrap();
        assert!(direct.ok, "{direct:?}");
        assert!(
            direct.stdout.contains("IN=stdin_ok") && direct.stdout.contains("ENV=from_anvil_42"),
            "{direct:?}"
        );

        // 2. Strace runner extracts failed openat while keeping stdout clean.
        if find_tool("strace").is_some() {
            let st = run_program(
                &ProgramRequest {
                    program: bin.clone(),
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: env.clone(),
                    runner: "strace".into(),
                    timeout: Duration::from_secs(20),
                },
                &ctx,
            )
            .unwrap();
            assert!(st.ok, "{st:?}");
            let srep = st.strace.as_ref().expect("strace report");
            assert!(srep.total_syscalls > 0);
            assert!(
                srep.failed_syscalls
                    .iter()
                    .any(|s| s.contains("/nonexistent_anvil_strace_probe_xyz")),
                "{srep:?}"
            );
        }

        // 3. Valgrind runner reports structured leak diagnostic and marks ok=false.
        if find_tool("valgrind").is_some() {
            let mut leak_env = env.clone();
            leak_env.insert("ANVIL_DO_LEAK".into(), "1".into());
            let vg = run_program(
                &ProgramRequest {
                    program: bin.clone(),
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: leak_env,
                    runner: "valgrind".into(),
                    timeout: Duration::from_secs(30),
                },
                &ctx,
            )
            .unwrap();
            assert!(!vg.ok, "valgrind leak must fail ok: {vg:?}");
            assert!(vg.crash.as_deref().unwrap_or("").starts_with("Valgrind:"), "{vg:?}");
            assert!(
                vg.diagnostics.iter().any(|d| d.code.as_deref() == Some("valgrind")),
                "{vg:?}"
            );
        }

        // 4. debug_run forwards stdin + env and surfaces unresolved_breakpoints.
        for dbg_name in ["lldb", "gdb"] {
            if find_tool(dbg_name).is_none() {
                continue;
            }
            let verbose_ctx = CallContext {
                verbose: true,
                ..CallContext::default()
            };
            let rep = run_debug(
                &DebugRequest {
                    program: bin.clone(),
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: Some("dbg_in\n".into()),
                    env: env.clone(),
                    breakpoints: vec!["nonexistent_anvil_bp_xyz".into()],
                    commands: Vec::new(),
                    debugger: Some(dbg_name.into()),
                    timeout: Duration::from_secs(20),
                },
                &verbose_ctx,
            )
            .unwrap();
            assert!(rep.ok, "{dbg_name}: {rep:?}");
            assert!(
                !rep.unresolved_breakpoints.is_empty(),
                "{dbg_name} missed unresolved bp: {rep:?}"
            );
            assert!(
                rep.summary.contains("unresolved breakpoint"),
                "{dbg_name}: {}",
                rep.summary
            );
            assert!(
                rep.transcript.contains("IN=dbg_in") && rep.transcript.contains("ENV=from_anvil_42"),
                "{dbg_name} did not forward stdin/env: {}",
                rep.transcript
            );
        }
    }

    #[test]
    fn cc_build_supports_sanitizers_nasm_and_makefile_projects() {
        let ctx = CallContext::default();

        // 1. Direct C build with first-class sanitizers catches heap OOB via ASan,
        //    and explicit `compiler: "gcc"` compiles cleanly when gcc is installed.
        if find_tool("clang").is_some() {
            let tmp = tempfile::tempdir().unwrap();
            let oob = tmp.path().join("oob.c");
            std::fs::write(
                &oob,
                "#include <stdlib.h>\nint main(void){ volatile char *p = (volatile char*)malloc(4); p[10] = 1; return 0; }\n",
            )
            .unwrap();
            let b = run_cc_build(
                &CcBuildRequest {
                    workspace: tmp.path().to_path_buf(),
                    files: vec![oob],
                    output: None,
                    build_dir: "build".into(),
                    build_dir_explicit: false,
                    build_type: "Debug".into(),
                    target: None,
                    compiler: Some("clang".into()),
                    sanitizers: vec!["address".into(), "undefined".into()],
                    build_system: None,
                    static_link: Some(true), // must be ignored with warning
                    reconfigure: false,
                    extra_args: Vec::new(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(30),
                },
                &ctx,
            )
            .unwrap();
            assert!(b.ok, "{b:?}");
            assert!(b.warnings.iter().any(|w| w.contains("static_link")), "{b:?}");
            let run = run_program(
                &ProgramRequest {
                    program: b.output.unwrap(),
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: BTreeMap::new(),
                    runner: "direct".into(),
                    timeout: Duration::from_secs(15),
                },
                &ctx,
            )
            .unwrap();
            assert!(
                !run.ok && run.crash.as_deref().unwrap_or("").contains("AddressSanitizer"),
                "{run:?}"
            );
        }
        if find_tool("gcc").is_some() {
            let tmp = tempfile::tempdir().unwrap();
            let ok_c = tmp.path().join("ok.c");
            std::fs::write(&ok_c, "int main(void) { return 0; }\n").unwrap();
            let b = run_cc_build(
                &CcBuildRequest {
                    workspace: tmp.path().to_path_buf(),
                    files: vec![ok_c],
                    output: None,
                    build_dir: "build".into(),
                    build_dir_explicit: false,
                    build_type: "Debug".into(),
                    target: None,
                    compiler: Some("gcc".into()),
                    sanitizers: Vec::new(),
                    build_system: None,
                    static_link: None,
                    reconfigure: false,
                    extra_args: Vec::new(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(30),
                },
                &ctx,
            )
            .unwrap();
            assert!(b.ok && b.tool == "gcc", "{b:?}");
        }

        // 2. Standalone NASM build + execute.
        if std::env::consts::OS == "linux"
            && std::env::consts::ARCH == "x86_64"
            && find_tool("nasm").is_some()
            && (find_tool("ld").is_some() || find_tool("ld.lld").is_some())
        {
            let tmp = tempfile::tempdir().unwrap();
            let asm = tmp.path().join("hello.asm");
            std::fs::write(
                &asm,
                "section .data\nmsg db \"nasm-mcp-ok\", 10\nlen equ $ - msg\nsection .text\nglobal _start\n_start:\n  mov rax, 1\n  mov rdi, 1\n  mov rsi, msg\n  mov rdx, len\n  syscall\n  mov rax, 60\n  xor rdi, rdi\n  syscall\n",
            )
            .unwrap();
            let verbose_ctx = CallContext {
                verbose: true,
                ..CallContext::default()
            };
            let b = run_cc_build(
                &CcBuildRequest {
                    workspace: tmp.path().to_path_buf(),
                    files: vec![asm],
                    output: None,
                    build_dir: "build".into(),
                    build_dir_explicit: false,
                    build_type: "Debug".into(),
                    target: None,
                    compiler: None,
                    sanitizers: Vec::new(),
                    build_system: None,
                    static_link: None,
                    reconfigure: false,
                    extra_args: Vec::new(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(30),
                },
                &verbose_ctx,
            )
            .unwrap();
            assert!(b.ok, "{b:?}");
            assert_eq!(
                b.commands.len(),
                2,
                "verbose NASM build should include assemble + link commands: {b:?}"
            );
            assert!(b.commands[0][0].contains("nasm"), "{b:?}");
            let r = run_program(
                &ProgramRequest {
                    program: b.output.unwrap(),
                    args: Vec::new(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: BTreeMap::new(),
                    runner: "direct".into(),
                    timeout: Duration::from_secs(10),
                },
                &ctx,
            )
            .unwrap();
            assert!(r.ok && r.stdout.trim() == "nasm-mcp-ok", "{r:?}");
        }

        // 3. Auto-detected Makefile project build + cc_test.
        if find_tool("make").is_some() && (find_tool("clang").is_some() || find_tool("gcc").is_some()) {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(
                tmp.path().join("main.c"),
                "#include <stdio.h>\nint main(void){ puts(\"make-ok\"); return 0; }\n",
            )
            .unwrap();
            std::fs::write(
                tmp.path().join("Makefile"),
                "all: app\napp: main.c\n\t$(CC) -g main.c -o app\ntest: app\n\t./app\n",
            )
            .unwrap();
            let mk_req = CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: Vec::new(),
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: Some("clang".into()),
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            };
            let b = run_cc_build(&mk_req, &ctx).unwrap();
            assert!(b.ok && b.tool == "make", "{b:?}");
            let t = run_cc_test(
                &CcTestRequest {
                    build: mk_req,
                    build_first: false,
                    filter: None,
                },
                &ctx,
            )
            .unwrap();
            assert!(t.ok && t.stdout.contains("make-ok"), "{t:?}");
        }

        // 4. CMake with sanitizers auto-routes to `build-san/` and flags `refresh_clangd`.
        if find_tool("cmake").is_some() && (find_tool("clang").is_some() || find_tool("gcc").is_some()) {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(
                tmp.path().join("CMakeLists.txt"),
                "cmake_minimum_required(VERSION 3.16)\nproject(sanapp LANGUAGES C)\nadd_executable(sanapp main.c)\n",
            )
            .unwrap();
            std::fs::write(tmp.path().join("main.c"), "int main(void) { return 0; }\n").unwrap();
            let b = run_cc_build(
                &CcBuildRequest {
                    workspace: tmp.path().to_path_buf(),
                    files: Vec::new(),
                    output: None,
                    build_dir: "build".into(),
                    build_dir_explicit: false,
                    build_type: "Debug".into(),
                    target: None,
                    compiler: None,
                    sanitizers: vec!["address".into()],
                    build_system: None,
                    static_link: None,
                    reconfigure: false,
                    extra_args: Vec::new(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(60),
                },
                &ctx,
            )
            .unwrap();
            assert!(b.ok, "{b:?}");
            assert!(
                b.refresh_clangd,
                "initial CMake configure should trigger clangd refresh"
            );
            assert!(
                b.compile_commands
                    .as_ref()
                    .is_some_and(|p| p.display().to_string().contains("build-san")),
                "{b:?}"
            );
        }

        // 5. Tool commands force C messages locale so linker diagnostics parse even on non-English hosts,
        // and `cc_lint_format` forwards `extra_args`.
        if find_tool("gcc").is_some() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("undef.c");
            std::fs::write(
                &src,
                "extern void missing_sym(void); int main(void) { missing_sym(); return 0; }\n",
            )
            .unwrap();
            let rep = run_cc_build(
                &CcBuildRequest {
                    workspace: tmp.path().to_path_buf(),
                    files: vec![src],
                    output: None,
                    build_dir: "build".into(),
                    build_dir_explicit: false,
                    build_type: "Debug".into(),
                    target: None,
                    compiler: Some("gcc".into()),
                    sanitizers: Vec::new(),
                    build_system: None,
                    static_link: None,
                    reconfigure: false,
                    extra_args: Vec::new(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(30),
                },
                &ctx,
            )
            .unwrap();
            assert!(!rep.ok);
            let link_diag = rep
                .diagnostics
                .iter()
                .find(|d| d.code.as_deref() == Some("linker"))
                .expect("expected structured linker diagnostic");
            assert!(
                link_diag.notes.iter().any(|n| n.contains("in function")),
                "expected English GNU ld context note under LC_MESSAGES=C: {link_diag:?}"
            );
        }

        if find_tool("clang-format").is_some() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("fmt.c");
            std::fs::write(&src, "int main(void) {\n    int x = 1;\n    return x;\n}\n").unwrap();
            let mut verbose_ctx = ctx.clone();
            verbose_ctx.verbose = true;
            let rep = run_cc_lint_format(
                &CcLintFormatRequest {
                    workspace: tmp.path().to_path_buf(),
                    tool: "clang-format".into(),
                    mode: "check".into(),
                    files: vec!["fmt.c".into()],
                    build_dir: None,
                    extra_args: vec!["-style={BasedOnStyle: LLVM, IndentWidth: 4}".into()],
                    timeout: Duration::from_secs(30),
                },
                &verbose_ctx,
            )
            .unwrap();
            assert!(rep.ok, "{rep:?}");
            assert!(rep.command.iter().any(|a| a.contains("IndentWidth: 4")), "{rep:?}");
        }
    }
}
