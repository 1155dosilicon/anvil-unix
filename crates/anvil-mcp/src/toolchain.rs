//! Toolchain execution for `anvil-unix` MCP tools (`rust_cargo`, `cc_build`,
//! `cc_test`, `cc_lint_format`, `run_program`, `debug_run`) over host Unix tools.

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
    absolutize_diagnostics, first_error_line, parse_cargo_json_diagnostics, parse_clang_diagnostics, parse_ctest,
    parse_gdb, parse_libtest, parse_lldb, parse_rustfmt_check, sanitizer_summary, strip_ansi, CompilerDiagnostic,
    Frame, LldbOutcome, TestSummary, GDB_VARS_BEGIN, GDB_VARS_END,
};

const MAX_STDOUT_CHARS: usize = 16_000;
const MAX_STDERR_CHARS: usize = 16_000;
const MAX_DIAGNOSTICS: usize = 200;
const COMPACT_DIAG_WARNINGS: usize = 10;
const COMPACT_PROGRAM_OUTPUT: usize = 8_000;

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

fn run_cmd(cmd: &mut Command, timeout: Duration, label: &str, stdin: Option<&[u8]>, ctx: &CallContext) -> Result<Captured, String> {
    for (k, v) in tool_env_vars() {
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
    output: Option<PathBuf>,
    executables: Vec<PathBuf>,
    compile_commands: Option<PathBuf>,
    warnings: Vec<String>,
    keep_program_output: bool,
    ok_override: Option<bool>,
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
    let san = sanitizer_summary(&p.stderr).or_else(|| sanitizer_summary(&p.stdout));

    let ok = p.ok_override.unwrap_or_else(|| {
        p.cap.success() && crash.is_none() && san.is_none()
    });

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

    let (stdout, stderr, truncated, output_omitted) = if ctx.verbose {
        let (so, t1) = truncate_tail(&p.stdout, MAX_STDOUT_CHARS);
        let (se, t2) = truncate_tail(&p.stderr, MAX_STDERR_CHARS);
        (so, se, t1 || t2, false)
    } else if p.keep_program_output {
        let (so, t1) = truncate_tail(&p.stdout, COMPACT_PROGRAM_OUTPUT);
        let (se, t2) = truncate_tail(&p.stderr, COMPACT_PROGRAM_OUTPUT);
        (so, se, t1 || t2, false)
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
            (so, se, t1 || t2, false)
        }
    };

    ToolchainRunReport {
        ok,
        summary,
        tool: p.tool,
        command: if ctx.verbose { p.command } else { Vec::new() },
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
        stdout,
        stderr,
        truncated,
        output_omitted,
        warnings: p.warnings,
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
        return format!("{} reported sanitizer issue: {s}.", p.action);
    }
    if let Some(t) = &p.tests {
        if ok {
            return format!(
                "{} passed ({} passed, {} ignored).",
                p.action, t.passed, t.ignored
            );
        }
        if t.failed > 0 {
            let first = t
                .failures
                .first()
                .map(|f| format!(" First failure: {}", f.name))
                .unwrap_or_default();
            return format!(
                "{} failed ({} failed, {} passed).{first}",
                p.action, t.failed, t.passed
            );
        }
        // Test runner exited non-zero without recording a failed test (e.g. SIGABRT/SIGSEGV crash).
        let detail = first_error_line(&[&p.stderr, &p.stdout])
            .map(|l| format!(": {}", clip_line(&l, 160)))
            .unwrap_or_default();
        let code = p
            .cap
            .code()
            .map(|c| format!("; exit {c}"))
            .unwrap_or_default();
        return format!(
            "{} failed abnormally ({} passed before failure{code}){detail}",
            p.action, t.passed
        );
    }
    if ok {
        let mut msg = format!("{} succeeded", p.action);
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
    let code = p
        .cap
        .code()
        .map(|c| format!(" (exit {c})"))
        .unwrap_or_default();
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
    let mut cap = run_cmd(&mut cmd, req.timeout, &label, None, ctx)?;

    let mut warnings = Vec::new();
    if !cap.success() && !args.iter().any(|a| a == "--offline") && is_network_failure(&cap.stderr) {
        let mut offline_args = args.clone();
        offline_args.insert(0, "--offline".into());
        let mut offline_cmd = Command::new(&cargo);
        offline_cmd.args(&offline_args).current_dir(&req.workspace);
        if let Ok(cap2) = run_cmd(&mut offline_cmd, req.timeout, &label, None, ctx) {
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
            output: None,
            executables,
            compile_commands: None,
            warnings,
            keep_program_output: false,
            ok_override: None,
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
    pub build_type: String,
    pub target: Option<String>,
    pub static_link: Option<bool>,
    pub reconfigure: bool,
    pub extra_args: Vec<String>,
    pub timeout: Duration,
}

fn is_cpp_source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "ixx" | "cppm")
    )
}

fn has_sanitizer_flag(extra_args: &[String]) -> bool {
    extra_args.iter().any(|a| a.contains("-fsanitize"))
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
    build_cmake_project(req, ctx)
}

fn compile_cc_files(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    for f in &req.files {
        if !f.is_file() {
            return Err(format!("source file does not exist: {}", f.display()));
        }
    }
    let is_cpp = req.files.iter().any(|f| is_cpp_source(f));
    let (compiler, is_clang) = if is_cpp {
        if let Some(p) = find_tool("clang++") {
            (p, true)
        } else if let Some(p) = find_tool("g++") {
            (p, false)
        } else {
            return Err("neither `clang++` nor `g++` found on PATH".into());
        }
    } else if let Some(p) = find_tool("clang") {
        (p, true)
    } else if let Some(p) = find_tool("gcc") {
        (p, false)
    } else {
        return Err("neither `clang` nor `gcc` found on PATH".into());
    };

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

    let mut warnings = Vec::new();
    if req.static_link == Some(true) {
        if has_sanitizer_flag(&req.extra_args) {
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
    let cap = run_cmd(&mut cmd, req.timeout, &tool_name, None, ctx)?;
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
            output,
            executables: Vec::new(),
            compile_commands: None,
            warnings,
            keep_program_output: false,
            ok_override: None,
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

fn has_static_flag(flags: &str) -> bool {
    flags.split_whitespace().any(|t| t == "-static")
}

fn can_skip_cmake_configure(build_path: &Path, req: &CcBuildRequest) -> bool {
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
    if let Some(want_static) = req.static_link {
        let cached_flags = read_cmake_cache_value(build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
        let is_static = has_static_flag(&cached_flags);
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
    let cmake = require_tool("cmake")?;
    let ninja = find_tool("ninja");
    let build_path = if Path::new(&req.build_dir).is_absolute() {
        PathBuf::from(&req.build_dir)
    } else {
        req.workspace.join(&req.build_dir)
    };

    let mut warnings = Vec::new();
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let started = Instant::now();

    if !can_skip_cmake_configure(&build_path, req) {
        let cached_generator = read_cmake_cache_value(&build_path, "CMAKE_GENERATOR");
        let cached_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
        let desired_generator = if ninja.is_some() {
            Some("Ninja")
        } else {
            warnings.push("ninja not found; using CMake default generator".into());
            None
        };
        // Avoid CMake's generator-mismatch error when reconfiguring an existing build dir.
        if let (Some(cached), Some(desired)) = (cached_generator.as_deref(), desired_generator) {
            if cached != desired && req.reconfigure {
                let _ = std::fs::remove_file(build_path.join("CMakeCache.txt"));
            }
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
            let keep_cached = cached_generator.as_deref().is_some_and(|c| c != gen && !req.reconfigure);
            if !keep_cached {
                cfg_args.extend(["-G".into(), gen.into()]);
            }
        }
        if let Some(cc) = find_tool("clang") {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_COMPILER=")) {
                cfg_args.push(format!("-DCMAKE_C_COMPILER={}", cc.display()));
            }
        }
        if let Some(cxx) = find_tool("clang++") {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_COMPILER=")) {
                cfg_args.push(format!("-DCMAKE_CXX_COMPILER={}", cxx.display()));
            }
        }
        if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS_INIT=")) {
            cfg_args.push("-DCMAKE_C_FLAGS_INIT=-Wall -Wextra -fdiagnostics-parseable-fixits".into());
        }
        if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS_INIT=")) {
            cfg_args.push("-DCMAKE_CXX_FLAGS_INIT=-Wall -Wextra -fdiagnostics-parseable-fixits".into());
        }
        if req.static_link == Some(true) {
            if has_sanitizer_flag(&req.extra_args) {
                warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
            } else if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS")) {
                cfg_args.push("-DCMAKE_EXE_LINKER_FLAGS=-static".into());
            }
        } else if req.static_link == Some(false)
            && has_static_flag(&cached_linker_flags)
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
        let cfg_cap = run_cmd(&mut cfg_cmd, req.timeout, "cmake configure", None, ctx)?;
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
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings,
                    keep_program_output: false,
                    ok_override: None,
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
    let mut cap = run_cmd(&mut build_cmd, req.timeout, "cmake build", None, ctx)?;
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
            output: None,
            executables,
            compile_commands,
            warnings,
            keep_program_output: false,
            ok_override: None,
        },
    ))
}

#[derive(Debug, Clone)]
pub struct CcTestRequest {
    pub build: CcBuildRequest,
    pub build_first: bool,
    pub filter: Option<String>,
}

pub fn run_cc_test(req: &CcTestRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if req.build_first {
        let build_report = build_cmake_project(&req.build, ctx)?;
        if !build_report.ok {
            return Ok(build_report);
        }
    }
    let ctest = require_tool("ctest")?;
    let build_path = if Path::new(&req.build.build_dir).is_absolute() {
        PathBuf::from(&req.build.build_dir)
    } else {
        req.build.workspace.join(&req.build.build_dir)
    };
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
    let cap = run_cmd(&mut cmd, req.build.timeout, "ctest", None, ctx)?;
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
            output: None,
            executables: Vec::new(),
            compile_commands: None,
            warnings: Vec::new(),
            keep_program_output: false,
            ok_override: None,
        },
    ))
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
    for rel in ["", "build", "out/build"] {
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
            args.extend(resolved_files.iter().map(|f| f.display().to_string()));
            let mut cmd = Command::new(&bin);
            cmd.args(&args).current_dir(&req.workspace);
            let cap = run_cmd(&mut cmd, req.timeout, "clang-format", None, ctx)?;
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
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                },
            ))
        }
        "clang-tidy" => {
            let bin = require_tool("clang-tidy")?;
            let mut args: Vec<String> = Vec::new();
            let db_dir = find_compile_db_dir(&req.workspace, req.build_dir.as_deref());
            if let Some(db) = &db_dir {
                args.push("-p".into());
                args.push(db.display().to_string());
            }
            if !has_clang_tidy_config(&resolved_files, &req.workspace) {
                args.push("-checks=clang-analyzer-*,bugprone-*,performance-*,portability-*".into());
            }
            if fix {
                args.push("--fix".into());
                args.push("--fix-errors".into());
            }
            args.extend(resolved_files.iter().map(|f| f.display().to_string()));
            if db_dir.is_none() {
                args.push("--".into());
                if resolved_files.iter().any(|f| is_cpp_source(f)) {
                    args.push("-std=c++20".into());
                } else {
                    args.push("-std=c17".into());
                }
            }
            let mut cmd = Command::new(&bin);
            cmd.args(&args).current_dir(&req.workspace);
            let cap = run_cmd(&mut cmd, req.timeout, "clang-tidy", None, ctx)?;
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
                    output: None,
                    executables: Vec::new(),
                    compile_commands: None,
                    warnings: Vec::new(),
                    keep_program_output: false,
                    ok_override: None,
                },
            ))
        }
        other => Err(format!("unsupported tool `{other}` (use `clang-format` or `clang-tidy`)")),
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
    Err(format!("program not found: {} (checked {})", program.display(), joined.display()))
}

pub fn run_program(req: &ProgramRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    let exe = resolve_program(&req.program, &req.cwd)?;
    let mut cmd = Command::new(&exe);
    cmd.args(&req.args).current_dir(&req.cwd);
    let label = exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("program")
        .to_string();
    let cap = run_cmd(&mut cmd, req.timeout, &label, req.stdin.as_deref().map(str::as_bytes), ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut warnings = Vec::new();
    if stderr.contains("error while loading shared libraries:") {
        warnings.push("missing shared library detected; inspect with `ldd` or check LD_LIBRARY_PATH/RPATH".into());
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
            output: None,
            executables: Vec::new(),
            compile_commands: None,
            warnings,
            keep_program_output: true,
            ok_override: None,
        },
    ))
}

// ---------------------------------------------------------------------------
// debug_run (LLDB batch mode with GDB fallback)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DebugRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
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
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '=')) {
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

fn lldb_args(req: &DebugRequest, program: &Path) -> Vec<String> {
    let mut args = vec!["--batch".into(), "--no-lldbinit".into()];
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

fn gdb_args(req: &DebugRequest, program: &Path) -> Vec<String> {
    let mut args = vec![
        "--batch".into(),
        "-nx".into(),
        "-ex".into(),
        "set pagination off".into(),
        "-ex".into(),
        "set confirm off".into(),
    ];
    for bp in &req.breakpoints {
        args.push("-ex".into());
        args.push(format!("break {}", bp.trim()));
    }
    args.push("-ex".into());
    args.push("run".into());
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
        return format!("stopped: {reason}{top}.");
    }
    if let Some(code) = o.exit_status {
        return format!("program exited with status {code}.");
    }
    if !ok {
        let detail = first_error_line(&[transcript])
            .map(|l| format!(": {}", clip_line(&l, 160)))
            .unwrap_or_else(|| ": debugger failed to launch target".into());
        return format!("debug_run failed{detail}");
    }
    "debug session completed.".into()
}

fn resolve_debugger(requested: Option<&str>) -> Result<(PathBuf, bool), String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some("lldb") => Ok((require_tool("lldb")?, false)),
        Some("gdb") => Ok((require_tool("gdb")?, true)),
        Some(other) => Err(format!("unsupported debugger `{other}` (use `lldb` or `gdb`)")),
        None => {
            if let Some(lldb) = find_tool("lldb") {
                Ok((lldb, false))
            } else if let Some(gdb) = find_tool("gdb") {
                Ok((gdb, true))
            } else {
                Err("neither `lldb` nor `gdb` found on PATH".into())
            }
        }
    }
}

pub fn run_debug(req: &DebugRequest, ctx: &CallContext) -> Result<DebugReport, String> {
    let exe = resolve_program(&req.program, &req.cwd)?;
    let (debugger, is_gdb) = resolve_debugger(req.debugger.as_deref())?;
    let args = if is_gdb {
        gdb_args(req, &exe)
    } else {
        lldb_args(req, &exe)
    };

    let mut cmd = Command::new(&debugger);
    cmd.args(&args).current_dir(&req.cwd);
    let label = if is_gdb { "gdb" } else { "lldb" };
    let cap = run_cmd(&mut cmd, req.timeout, label, None, ctx)?;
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

    let summary = debug_summary(&outcome, ok, cap.timed_out(), cap.cancelled, req.timeout, &transcript_full);
    Ok(DebugReport {
        ok,
        summary,
        debugger: debugger.display().to_string(),
        stop_reason: outcome.stop_reason,
        exit_status: outcome.exit_status,
        backtrace: outcome.backtrace,
        variables: outcome.variables,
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
                build_type: "Debug".into(),
                target: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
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
                build_type: "Debug".into(),
                target: None,
                static_link: None,
                reconfigure: false,
                extra_args: vec!["-c".into()],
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
                build_type: "Debug".into(),
                target: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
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
    fn has_sanitizer_flag_catches_cmake_wrapped_flags() {
        assert!(has_sanitizer_flag(&["-fsanitize=address".into()]));
        assert!(has_sanitizer_flag(&["-DCMAKE_CXX_FLAGS=-fsanitize=address,undefined".into()]));
        assert!(!has_sanitizer_flag(&["-O2".into()]));
    }
}
