//! `debug_run`: LLDB with GDB fallback.

use super::*;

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

pub(super) fn escape_lldb_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '='))
    {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

pub(super) fn breakpoint_command(spec: &str) -> String {
    let spec = spec.trim();
    if let Some((file, line)) = spec.rsplit_once(':') {
        if line.chars().all(|c| c.is_ascii_digit()) && !line.is_empty() {
            return format!("breakpoint set --file {} --line {line}", escape_lldb_arg(file));
        }
    }
    format!("breakpoint set --name {}", escape_lldb_arg(spec))
}

pub(super) fn lldb_args(req: &DebugRequest, program: &Path, stdin_file: Option<&Path>) -> Vec<String> {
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

pub(super) fn gdb_args(req: &DebugRequest, program: &Path, stdin_file: Option<&Path>) -> Vec<String> {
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

pub(super) fn debug_summary(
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
pub(super) fn is_rust_binary(exe: &Path) -> bool {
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

pub(super) fn resolve_debugger(requested: Option<&str>, exe: &Path) -> Result<(PathBuf, bool), String> {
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
