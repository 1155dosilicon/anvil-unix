//! `run_program`.

use super::*;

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
