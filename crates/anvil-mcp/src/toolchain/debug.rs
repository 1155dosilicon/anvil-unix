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
    /// Frames missing from `backtrace` (frame indexes show where).
    #[serde(skip_serializing_if = "is_zero")]
    pub frames_omitted: usize,
    /// The stack is deeper than the debugger was asked to unwind: its total depth is unknown.
    #[serde(skip_serializing_if = "is_false")]
    pub backtrace_truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub variables_omitted: usize,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

const MAX_VARIABLES: usize = 40;
/// Transcript kept when only the end of the program's own output matters.
const SHORT_TRANSCRIPT: usize = 2_000;

fn escape_lldb_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '='))
    {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

/// `prefix` + `value` as one word of `settings set`.
///
/// LLDB evaluates backticks in these commands, even between quotes, trims the value and strips one
/// more pair of quotes from it (or refuses the command when only one side has them).
fn lldb_setting(prefix: &str, value: &str) -> String {
    let word = if value.starts_with(['"', '\''])
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace)
    {
        format!("{prefix}\"{value}\"")
    } else {
        format!("{prefix}{value}")
    };
    escape_lldb_arg(&word).replace('`', "\\`")
}

/// The commands that set the program's arguments and start it.
fn lldb_launch(args: &[String]) -> Result<Vec<String>, String> {
    if args.is_empty() {
        return Ok(vec!["process launch".into()]);
    }
    // LLDB 14 drops empty strings from `target.run-args`. `process launch` keeps them, but whether
    // a backtick must be escaped there depends on the version.
    if args.iter().any(String::is_empty) {
        if args.iter().any(|a| a.contains('`')) {
            return Err(
                "LLDB cannot pass both an empty argument and one with a backtick; use `debugger: \"gdb\"`".into(),
            );
        }
        let words: Vec<String> = args.iter().map(|a| escape_lldb_arg(a)).collect();
        return Ok(vec![format!("process launch -- {}", words.join(" "))]);
    }
    let words: Vec<String> = args.iter().map(|a| lldb_setting("", a)).collect();
    Ok(vec![
        format!("settings set -- target.run-args {}", words.join(" ")),
        "process launch".into(),
    ])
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

/// Does this debugger command let the program run, making the state seen before it stale?
fn resumes(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let first = words.next().unwrap_or("");
    match first {
        "process" | "thread" => words
            .next()
            .is_some_and(|w| w == "continue" || w == "launch" || w == "until" || w.starts_with("step")),
        _ => [
            "c", "cont", "continue", "fg", "n", "next", "s", "step", "ni", "nexti", "si", "stepi", "finish", "fin",
            "until", "u", "advance", "jump", "j", "run", "r", "start", "starti", "signal", "sif",
        ]
        .contains(&first),
    }
}

/// Rust panics unwind and exit instead of stopping the debugger. Note the stack of each one, unless
/// the user handles them.
fn watches_panics(req: &DebugRequest, is_rust: bool) -> bool {
    is_rust && !req.breakpoints.iter().any(|b| b.contains("rust_panic"))
}

const LLDB_VARIABLES: &str = "frame variable";

/// The LLDB commands of a session. They go in a file read with `--stop-on-error false`: given as
/// `-o` options, the first failing one would silently drop the rest.
fn lldb_script(req: &DebugRequest, stdin_file: Option<&Path>, is_rust: bool) -> Result<String, String> {
    // The script has one command per line, and LLDB has no escape for a line break.
    let breaks = |s: &String| s.contains(['\n', '\0']);
    if req.args.iter().any(breaks) || req.env.iter().any(|(k, v)| breaks(k) || breaks(v)) {
        return Err(
            "LLDB cannot pass a line break or NUL in `args` or `env`; for a line break use `debugger: \"gdb\"`".into(),
        );
    }
    if req.breakpoints.iter().any(breaks) {
        return Err("a breakpoint cannot contain a line break or NUL; pass each one as its own item".into());
    }
    let backtrace = format!("thread backtrace -c {BACKTRACE_REQUEST}");
    let mut lines = vec![
        "settings set auto-confirm true".to_string(),
        // Absolute paths, no `[inlined]` / `[opt]` suffixes.
        concat!(
            "settings set frame-format \"frame #${frame.index}: ${frame.pc}{ ${module.file.basename}",
            "{`${function.name-with-args}{${frame.no-debug}${function.pc-offset}}}}",
            "{ at ${line.file.fullpath}:${line.number}{:${line.column}}}\\n\""
        )
        .to_string(),
        // Taken as it is, except for backticks: neither quotes nor backslashes are special.
        format!(
            "settings set target.input-path {}",
            stdin_file
                .unwrap_or(Path::new("/dev/null"))
                .display()
                .to_string()
                .replace('`', "\\`")
        ),
    ];
    if !req.env.is_empty() {
        let vars: Vec<String> = req.env.iter().map(|(k, v)| lldb_setting(&format!("{k}="), v)).collect();
        lines.push(format!("settings set target.env-vars {}", vars.join(" ")));
    }
    lines.extend(req.breakpoints.iter().map(|b| breakpoint_command(b)));
    if watches_panics(req, is_rust) {
        lines.push(format!(
            "breakpoint set --name rust_panic --auto-continue true --command \"{backtrace}\""
        ));
    }
    lines.extend(lldb_launch(&req.args)?);
    lines.push(backtrace.clone());
    lines.push(LLDB_VARIABLES.into());
    lines.extend(req.commands.iter().cloned());
    if req.commands.iter().any(|c| resumes(c)) {
        lines.push(backtrace);
        lines.push(LLDB_VARIABLES.into());
    }
    lines.push(String::new());
    Ok(lines.join("\n"))
}

fn lldb_args(program: &Path, script: &Path) -> Vec<String> {
    // Not `--batch`: it drops the remaining commands when the program crashes.
    let mut args: Vec<String> = vec!["--no-lldbinit".into(), "--no-use-colors".into(), "-o".into()];
    args.push(format!(
        "command source -e false -c false {}",
        escape_lldb_arg(&script.display().to_string())
    ));
    args.extend(["-o".into(), "quit".into(), "--".into(), program.display().to_string()]);
    args
}

/// GDB script that notes the stack of each Rust panic and goes on. `rust_panic` moved to the
/// `__rustc` namespace in recent toolchains; a missing one is skipped.
fn gdb_panic_script() -> String {
    // `commands` without a number, or after a refused `break`, would apply to the user's last
    // breakpoint. `&&` does not short-circuit on a void `$bpnum`, hence the nesting. In Rust mode
    // GDB refuses to compare its own integers.
    let one = |name: &str| {
        [
            "set $anvil_last = 0",
            "if !$_isvoid($bpnum)",
            "set $anvil_last = $bpnum",
            "end",
            &format!("break {name}"),
            "set $anvil_new = 0",
            "if !$_isvoid($bpnum)",
            "if $bpnum != $anvil_last",
            "set $anvil_new = $bpnum",
            "end",
            "end",
            "if $anvil_new",
            "commands $bpnum",
            "silent",
            &gdb_echo(GDB_PANIC_BEGIN),
            &format!("bt {BACKTRACE_REQUEST}"),
            &gdb_echo(GDB_BT_END),
            "continue",
            "end",
            "end\n",
        ]
        .join("\n")
    };
    format!(
        "set language c\n{}{}set language auto\n",
        one("__rustc::rust_panic"),
        one("rust_panic")
    )
}

/// Refuse the variables that no debugger can set as given.
fn check_environment(env: &BTreeMap<String, String>) -> Result<(), String> {
    for (k, v) in env {
        if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
            return Err(format!(
                "cannot set the variable {k:?} in `env`: a name must not be empty or contain `=`, and neither part can contain NUL"
            ));
        }
    }
    Ok(())
}

/// Whether the shell that starts the program would hand the variable over as it is. Shells drop the
/// names that they could not write themselves (dash), and set or hide those that they use.
fn survives_shell(name: &str) -> bool {
    const OWN: [&str; 32] = [
        "_",
        "COMP_WORDBREAKS",
        "DIRSTACK",
        "EUID",
        "FUNCNAME",
        "GROUPS",
        "HISTCMD",
        "HOSTNAME",
        "HOSTTYPE",
        "IFS",
        "LINENO",
        "MACHTYPE",
        "OLDPWD",
        "OPTARG",
        "OPTERR",
        "OPTIND",
        "OSTYPE",
        "PIPESTATUS",
        "POSIXLY_CORRECT",
        "PPID",
        "PS1",
        "PS2",
        "PS3",
        "PS4",
        "PWD",
        "RANDOM",
        "REPLY",
        "SECONDS",
        "SHELLOPTS",
        "SHLVL",
        "SRANDOM",
        "UID",
    ];
    name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && !["BASH", "EPOCH", "KSH_"].iter().any(|p| name.starts_with(p))
        && !OWN.contains(&name)
}

/// Whether GDB starts `program` by a path with `=`: it resolves the links in the directory.
fn has_equals_sign(program: &Path) -> bool {
    let resolved = program.parent().and_then(|dir| dir.canonicalize().ok());
    let has = |p: &Path| p.as_os_str().as_encoded_bytes().contains(&b'=');
    has(program) || resolved.is_some_and(|dir| has(&dir))
}

/// The GDB commands that set the variables of `program`.
fn gdb_environment(env: &BTreeMap<String, String>, program: &Path) -> Result<Vec<String>, String> {
    let mut commands = Vec::new();
    // `set environment` trims the value, and the variable then goes through a shell.
    let is_plain = |k: &str, v: &str| v.trim() == v && survives_shell(k);
    let (plain, special): (Vec<_>, Vec<_>) = env.iter().partition(|(k, v)| is_plain(k, v));
    commands.extend(plain.iter().map(|(k, v)| format!("set environment {k}={v}")));
    if special.is_empty() {
        return Ok(commands);
    }
    // The wrapper goes in the command line of the shell that starts the program, before its path.
    // GDB expects it to call `exec` exactly once.
    if has_equals_sign(program) {
        // `env` would take that path for one more variable and, left without a command, print the
        // whole environment of this server.
        let mut script = String::new();
        for (k, v) in special {
            if !survives_shell(k) {
                return Err(format!(
                    "GDB cannot set the variable {k:?} for a program with `=` in its path; use `debugger: \"lldb\"` or move the program"
                ));
            }
            script.push_str(&format!("export {k}={}; ", sh_quote(v)));
        }
        script.push_str("exec \"$@\"");
        commands.push(format!("set exec-wrapper /bin/sh -c {} sh", sh_quote(&script)));
    } else {
        let wrapped: String = special
            .iter()
            .map(|(k, v)| format!(" {}", sh_quote(&format!("{k}={v}"))))
            .collect();
        let tool = find_tool("env").ok_or_else(|| {
            let names: Vec<_> = special.iter().map(|(k, _)| format!("`{k}`")).collect();
            format!(
                "GDB cannot set {} without the `env` tool, which was not found on PATH",
                names.join(", ")
            )
        })?;
        commands.push(format!(
            "set exec-wrapper {} --{wrapped}",
            sh_quote(&tool.display().to_string())
        ));
    }
    Ok(commands)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn gdb_args(
    req: &DebugRequest,
    program: &Path,
    stdin_file: Option<&Path>,
    panic_script: Option<&Path>,
) -> Result<Vec<String>, String> {
    let mut commands: Vec<String> = vec![
        "set pagination off".into(),
        "set confirm off".into(),
        "set width 0".into(),
        "set filename-display absolute".into(),
    ];
    // GDB starts the program through `$SHELL`, which `run_debug` points at a POSIX shell so that the
    // quoting below holds. The program itself still sees the user's.
    commands.push(match std::env::var("SHELL") {
        Ok(shell) => format!("set environment SHELL={shell}"),
        Err(_) => "unset environment SHELL".into(),
    });
    commands.extend(gdb_environment(&req.env, program)?);
    // GDB words the reasons for a refused breakpoint in many ways; what matters is which one.
    for bp in &req.breakpoints {
        commands.push(gdb_echo(&format!("{GDB_BREAK}{}", bp.trim())));
        commands.push(format!("break {}", bp.trim()));
    }
    if !req.breakpoints.is_empty() {
        commands.push(gdb_echo(GDB_BREAK));
    }
    if let Some(script) = panic_script {
        commands.push(format!("source {}", script.display()));
    }
    // Anything after `run`, a redirection included, replaces the arguments given with `--args`.
    let mut run = String::from("run");
    for arg in &req.args {
        run.push(' ');
        run.push_str(&sh_quote(arg));
    }
    if let Some(path) = stdin_file {
        run.push_str(" < ");
        run.push_str(&sh_quote(&path.display().to_string()));
    }
    commands.push(run);
    let inspect = [
        gdb_echo(GDB_BT_BEGIN),
        format!("bt {BACKTRACE_REQUEST}"),
        gdb_echo(GDB_BT_END),
        gdb_echo(GDB_VARS_BEGIN),
        "info args".into(),
        "info locals".into(),
        gdb_echo(GDB_VARS_END),
    ];
    commands.extend(inspect.iter().cloned());
    for extra in &req.commands {
        commands.push(gdb_echo(&format!("(gdb) {extra}")));
        commands.push(extra.clone());
    }
    if req.commands.iter().any(|c| resumes(c)) {
        commands.extend(inspect);
    }
    let mut args: Vec<String> = vec!["--batch".into(), "-nx".into()];
    for c in commands {
        args.push("-ex".into());
        args.push(c);
    }
    args.push("--args".into());
    args.push(program.display().to_string());
    Ok(args)
}

fn gdb_echo(text: &str) -> String {
    format!("echo {}\\n", text.replace('\\', r"\\"))
}

/// The transcript without what `debug_run` itself did: setup, and inspections already reported
/// as `backtrace` and `variables`.
fn compact_transcript(text: &str, is_gdb: bool) -> String {
    const NOISE: [&str; 11] = [
        "[Thread debugging using ",
        "Using host libthread_db ",
        "warning: this version of LLDB has no plugin for the language \"rust\"",
        // Our own inspection after the program ended.
        "error: Command requires a process which is currently stopped.",
        "No stack.",
        "warning: Missing auto-load script at offset 0 in section .debug_gdb_scripts",
        "of file ",
        "Use `info auto-load python-scripts",
        "No frame selected.",
        "Function \"__rustc::rust_panic\" not defined.",
        "Function \"rust_panic\" not defined.",
    ];
    let mut out = String::with_capacity(text.len());
    let mut skipping = false;
    for line in text.lines() {
        let t = line.trim();
        if is_gdb {
            if t.starts_with("---ANVIL-") {
                skipping = matches!(t, GDB_BT_BEGIN | GDB_PANIC_BEGIN | GDB_VARS_BEGIN);
                continue;
            }
        } else if let Some(cmd) = t.strip_prefix("(lldb) ").map(str::trim) {
            skipping = cmd == LLDB_VARIABLES
                || cmd.starts_with("thread backtrace -c ")
                || cmd == "quit"
                || [
                    "settings set ",
                    "command source ",
                    "command script import ",
                    "target create ",
                    "breakpoint set --name rust_panic --auto",
                ]
                .iter()
                .any(|p| cmd.starts_with(p));
        } else if t.starts_with("Process ") {
            skipping = false;
        }
        if NOISE.iter().any(|n| t.starts_with(n)) {
            continue;
        }
        // Our own breakpoint, set for GDB.
        if is_gdb && t.starts_with("Breakpoint ") && t.contains("/std/src/panicking.rs, line ") {
            continue;
        }
        if !skipping && !(out.is_empty() && t.is_empty()) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// ` in \`f\` at file:line`, plus the innermost frame with source at hand when `f` has none.
fn describe_place(frames: &[Frame]) -> String {
    let place = |f: &Frame| match (&f.file, f.line) {
        (Some(file), Some(line)) => format!("`{}` at {file}:{line}", clip_line(&f.function, 100)),
        _ => format!("`{}`", clip_line(&f.function, 100)),
    };
    let Some(top) = frames.first() else {
        return String::new();
    };
    let own = |f: &&Frame| {
        f.file
            .as_deref()
            .is_some_and(|p| !p.starts_with("/usr/") && Path::new(p).is_file())
    };
    match frames.iter().find(own) {
        Some(user) if !own(&top) => format!(" in `{}`, from {}", clip_line(&top.function, 100), place(user)),
        _ => format!(" in {}", place(top)),
    }
}

fn debug_summary(o: &LldbOutcome, ok: bool, cap: &Captured, timeout: Duration, transcript: &str) -> String {
    if cap.cancelled {
        return "debug_run cancelled.".into();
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
    let place = describe_place(&o.backtrace);
    if cap.timed_out() {
        let limit = timeout.as_secs_f64();
        return if o.stop_reason.is_some() && cap.interrupted {
            format!(
                "debug_run timed out after {limit:.0}s; the program was still running, interrupted{place}.{bp_warn}"
            )
        } else {
            format!("debug_run timed out after {limit:.0}s.{bp_warn}")
        };
    }
    let panic = o
        .panic
        .as_deref()
        .map(|p| format!("; panicked at {p}"))
        .unwrap_or_default();
    if let Some(reason) = &o.stop_reason {
        let panic = if reason.starts_with("signal SIGABRT") {
            panic
        } else {
            String::new()
        };
        return format!("stopped: {reason}{place}{panic}.{bp_warn}");
    }
    if let Some(code) = o.exit_status {
        let panic = if code == RUST_PANIC_STATUS {
            panic
        } else {
            String::new()
        };
        return format!("program exited with status {code}{panic}.{bp_warn}");
    }
    if !ok {
        let detail = first_error_line(&[transcript])
            .map(|l| format!(": {}", clip_line(&l, 160)))
            .unwrap_or_else(|| ": debugger failed to launch target".into());
        return format!("debug_run failed{detail}");
    }
    format!("debug session completed.{bp_warn}")
}

const RUST_PANIC_STATUS: i32 = 101;

/// Was `exe` built by `rustc`, so that `rust-lldb` / `rust-gdb` pretty-printers help? Goes by the
/// contents: the Rust printers fill the output with errors when used on C++.
pub(super) fn is_rust_binary(exe: &Path) -> bool {
    const MARKS: [&[u8]; 3] = [b"rustc version ", b"rust_eh_personality", b"/rustc/"];
    const OVERLAP: usize = 32;
    let Ok(mut f) = std::fs::File::open(exe) else {
        return false;
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut kept = 0;
    // `.comment` and the symbol names are near the end, but may be megabytes away from it.
    loop {
        let n = match f.read(&mut buf[kept..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => kept + n,
        };
        let found = MARKS.iter().any(|m| {
            let mut rest = &buf[..n];
            while let Some(at) = rest.iter().position(|&b| b == m[0]) {
                if rest[at..].starts_with(m) {
                    return true;
                }
                rest = &rest[at + 1..];
            }
            false
        });
        if found {
            return true;
        }
        kept = n.min(OVERLAP);
        buf.copy_within(n - kept..n, 0);
    }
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
    check_environment(&req.env)?;
    let _active = active_call();
    let (debugger, is_gdb) = resolve_debugger(req.debugger.as_deref(), &exe)?;
    // One directory for the program's stdin and the debugger's script, removed on return.
    let tmp = tempfile::tempdir().map_err(|e| format!("failed to create a directory for the debugger: {e}"))?;
    let write = |name: &str, text: &str| -> Result<PathBuf, String> {
        let path = tmp.path().join(name);
        std::fs::write(&path, text).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        Ok(path)
    };
    let stdin_path = req.stdin.as_deref().map(|text| write("stdin", text)).transpose()?;
    let is_rust = is_rust_binary(&exe);
    let args = if is_gdb {
        let panics = watches_panics(req, is_rust)
            .then(|| write("panics.gdb", &gdb_panic_script()))
            .transpose()?;
        gdb_args(req, &exe, stdin_path.as_deref(), panics.as_deref())?
    } else {
        let script = write("script.lldb", &lldb_script(req, stdin_path.as_deref(), is_rust)?)?;
        lldb_args(&exe, &script)
    };

    let mut cmd = Command::new(&debugger);
    // Without this, both debuggers may download symbols, and GDB asks a question about it.
    cmd.args(&args).current_dir(&req.cwd).env_remove("DEBUGINFOD_URLS");
    if is_gdb {
        cmd.env("SHELL", "/bin/sh");
    }
    let label = debugger
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(if is_gdb { "gdb" } else { "lldb" });
    let cap = run_cmd_inner(
        &mut cmd,
        req.timeout,
        label,
        None,
        &BTreeMap::new(),
        RunKind::Debugger,
        ctx,
    )?;
    let transcript_full = clean_text(&format!("{}\n{}", cap.stdout, cap.stderr));
    let mut outcome = if is_gdb {
        parse_gdb(&transcript_full)
    } else {
        parse_lldb(&transcript_full)
    };
    // The breakpoint on Rust panics is ours; not finding one is normal.
    outcome
        .unresolved_breakpoints
        .retain(|b| !b.starts_with("rust_panic --auto-continue") && !b.ends_with("rust_panic\" not defined."));
    if cap.interrupted
        && outcome
            .stop_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("signal SIGSTOP"))
    {
        outcome.stop_reason = Some("interrupted by the time limit".into());
    }
    let mut frames_cut = 0;
    if outcome.exit_status == Some(RUST_PANIC_STATUS) && outcome.backtrace.is_empty() {
        outcome.backtrace = std::mem::take(&mut outcome.panic_backtrace);
        frames_cut = outcome.panic_frames_cut;
    }
    for f in &mut outcome.backtrace {
        let local = f.file.as_ref().map(|p| req.cwd.join(p)).filter(|p| p.is_file());
        if let Some(p) = local {
            f.file = Some(p.display().to_string());
        }
    }

    let parsed_useful = outcome.stop_reason.is_some() || !outcome.backtrace.is_empty() || outcome.exit_status.is_some();
    // Both LLDB and GDB may fail because of a command that ran after a clean exit, so check
    // whether the target actually launched/stopped/exited rather than raw debugger rc alone.
    let ok = !cap.timed_out() && !cap.cancelled && (outcome.launched || outcome.exit_status.is_some());
    let summary = debug_summary(&outcome, ok, &cap, req.timeout, &transcript_full);

    let budget = if ctx.verbose {
        MAX_STDOUT_BYTES
    } else if !req.commands.is_empty() || !parsed_useful {
        COMPACT_PROGRAM_OUTPUT
    } else if !ok || outcome.exit_status.is_some_and(|c| c != 0) {
        // The program's own last words usually say why it failed.
        SHORT_TRANSCRIPT
    } else {
        0
    };
    let (transcript, transcript_omitted) = if budget > 0 {
        let text = if ctx.verbose {
            transcript_full
        } else {
            compact_transcript(&transcript_full, is_gdb)
        };
        (clip_middle(&text, budget, cap.stdout_omitted).0, false)
    } else {
        (String::new(), !transcript_full.trim().is_empty())
    };

    let mut warnings: Vec<String> = shadowed_program(&req.program, &exe, &req.cwd).into_iter().collect();
    if !req.commands.is_empty() && outcome.exit_status.is_some() && !outcome.ever_stopped {
        warnings.push("the program ended without stopping, so `commands` ran without a process to inspect".into());
    }
    if !cap.leftover.is_empty() {
        warnings.push(format!(
            "killed background process(es) still running when the command ended: {}",
            cap.leftover.join(", ")
        ));
    }
    let (mut frames_omitted, mut backtrace_truncated, mut variables_omitted) = (0, false, 0);
    if !ctx.verbose {
        (frames_omitted, backtrace_truncated) = limit_backtrace(&mut outcome.backtrace);
        variables_omitted = outcome.variables.len().saturating_sub(MAX_VARIABLES);
        outcome.variables.truncate(MAX_VARIABLES);
    } else if outcome.backtrace.len() >= BACKTRACE_REQUEST {
        backtrace_truncated = true;
    }
    Ok(DebugReport {
        ok,
        summary,
        debugger: debugger.display().to_string(),
        stop_reason: outcome.stop_reason,
        exit_status: outcome.exit_status,
        backtrace: outcome.backtrace,
        frames_omitted: frames_omitted + frames_cut,
        backtrace_truncated,
        variables: outcome.variables,
        variables_omitted,
        unresolved_breakpoints: outcome.unresolved_breakpoints,
        timed_out: cap.timed_out(),
        cancelled: cap.cancelled,
        elapsed_ms: cap.elapsed.as_millis() as u64,
        transcript,
        transcript_omitted,
        warnings,
    })
}

#[cfg(test)]
mod unit {
    use super::*;

    fn compile(dir: &Path, name: &str, source: &str) -> Option<PathBuf> {
        let rust = name.ends_with(".rs");
        let compiler = if rust {
            find_tool("rustc")
        } else {
            find_tool("clang").or_else(|| find_tool("gcc"))
        };
        let Some(compiler) = compiler else {
            eprintln!("skipping: no compiler for {name}");
            return None;
        };
        std::fs::write(dir.join(name), source).unwrap();
        let out = dir.join(name.replace('.', "_"));
        let mut cmd = Command::new(compiler);
        cmd.args(["-g", "-o"]).arg(&out).arg(name).current_dir(dir);
        assert!(cmd.status().unwrap().success());
        Some(out)
    }

    fn debuggers() -> Vec<&'static str> {
        let found: Vec<_> = ["lldb", "gdb"].into_iter().filter(|d| find_tool(d).is_some()).collect();
        if found.is_empty() {
            eprintln!("skipping: no debugger installed");
        }
        found
    }

    fn debug(program: &Path, debugger: &str, breakpoints: &[&str], commands: &[&str], timeout: u64) -> DebugReport {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        run_debug(
            &DebugRequest {
                program: program.to_path_buf(),
                args: vec!["3006.5".into()],
                cwd: program.parent().unwrap().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                breakpoints: list(breakpoints),
                commands: list(commands),
                debugger: Some(debugger.into()),
                timeout: Duration::from_secs(timeout),
            },
            &CallContext::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_breakpoint_cannot_smuggle_an_lldb_command() {
        let req = DebugRequest {
            program: "/w/a".into(),
            args: Vec::new(),
            cwd: "/w".into(),
            stdin: None,
            env: BTreeMap::new(),
            breakpoints: vec!["main\nshell true".into()],
            commands: Vec::new(),
            debugger: None,
            timeout: Duration::from_secs(1),
        };
        assert!(lldb_script(&req, None, false).unwrap_err().contains("breakpoint"));
    }

    /// Every argument, some variables and the input must reach the program unchanged.
    #[test]
    fn arguments_environment_and_stdin_arrive_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let src = r#"#include <stdio.h>
#include <stdlib.h>
static void hex(FILE *f, const char *s) { for (; *s; s++) fprintf(f, "%02x", (unsigned char)*s); fputc('\n', f); }
int main(int argc, char **argv) {
  FILE *f = fopen("seen", "w");
  for (int i = 1; i < argc; i++) hex(f, argv[i]);
  for (const char *k = "ABCDEFG"; *k; k++) { char n[2] = {*k, 0}; const char *v = getenv(n); hex(f, v ? v : "unset"); }
  const char *shell = getenv("SHELL"); hex(f, shell ? shell : "unset");
  fclose(f);
  int lines = 0, c;
  while ((c = getchar()) != EOF) lines += c == '\n';
  return lines;
}
"#;
        let Some(exe) = compile(tmp.path(), "seen.c", src) else {
            return;
        };
        let plain = [
            "in",
            "a b",
            "  pad ",
            ", ",
            "tab\t",
            "\"q\"",
            "\"open",
            "it's",
            "'z'",
            "$HOME",
            "$$",
            "*",
            "~",
            "#c",
            "&",
            "a;b|c",
            "!x",
            "<f",
            "a\\b",
            "\\",
            "\\$x",
            "--",
            "-o",
            "%s",
            "tab\there",
            "ação",
        ];
        let ticks = ["`1+1`", "`x`", "x`5*3`y", "\"`1+1`\"", "\\`x", "é`"];
        let with_ticks: Vec<&str> = plain.iter().chain(&ticks).copied().collect();
        let with_empty: Vec<&str> = [""].iter().chain(&plain).chain(&["", "end", ""]).copied().collect();
        let env = [
            ("A", "`1+1` \\ $x"),
            ("B", "\"open"),
            ("C", "'z'"),
            ("D", "  it's pad "),
            ("E", "tab\t"),
            ("F", " "),
            ("G", "\t$HOME `x`"),
        ];
        let run = |d: &str, args: &[&str], stdin: Option<&str>| {
            let _ = std::fs::remove_file(tmp.path().join("seen"));
            run_debug(
                &DebugRequest {
                    program: exe.clone(),
                    args: args.iter().map(|s| s.to_string()).collect(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: stdin.map(str::to_string),
                    env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                    breakpoints: vec![],
                    commands: vec![],
                    debugger: Some(d.into()),
                    timeout: Duration::from_secs(60),
                },
                &CallContext::default(),
            )
        };
        let shell = std::env::var("SHELL").unwrap_or("unset".into());
        let check = |d: &str, args: &[&str], stdin: Option<&str>| {
            let rep = run(d, args, stdin).unwrap();
            let lines = stdin.map_or(0, |s| s.lines().count() as i32);
            assert_eq!(rep.exit_status, Some(lines), "{d}: {rep:?}");
            let seen = std::fs::read_to_string(tmp.path().join("seen")).unwrap();
            let expected = args
                .iter()
                .copied()
                .chain(env.iter().map(|e| e.1))
                .chain([shell.as_str()]);
            let expected: Vec<String> = expected
                .map(|s| s.bytes().map(|b| format!("{b:02x}")).collect())
                .collect();
            assert_eq!(seen.lines().collect::<Vec<_>>(), expected, "{d} {args:?}");
        };
        for d in debuggers() {
            for stdin in [None, Some("a\nb\nc\n")] {
                check(d, &[], stdin);
                check(d, &with_ticks, stdin);
                check(d, &with_empty, stdin);
            }
            // What LLDB cannot do is refused, never run with other arguments.
            for args in [["", "`x`"], ["a\nb", ""]] {
                if d == "gdb" {
                    check(d, &args, Some("a\n"));
                } else {
                    let e = run(d, &args, None).unwrap_err();
                    assert!(e.contains("LLDB cannot pass") && e.contains("gdb"), "{e}");
                    assert!(!tmp.path().join("seen").exists());
                }
            }
        }
    }

    #[test]
    fn gdb_sets_any_variable_or_refuses_it() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "#include <stdlib.h>\n#include <string.h>\nint main(void) {\n  const char *a = getenv(\"A\"), *b = getenv(\"B C\");\n  return a && b && !strcmp(a, \"\\nx\\n\") && !strcmp(b, \"y\") ? 7 : 1;\n}\n";
        if !debuggers().contains(&"gdb") {
            return;
        }
        let Some(exe) = compile(tmp.path(), "env.c", src) else {
            return;
        };
        let run = |env: &[(&str, &str)]| {
            run_debug(
                &DebugRequest {
                    program: exe.clone(),
                    args: vec![],
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                    breakpoints: vec!["main".into()],
                    commands: vec!["continue".into()],
                    debugger: Some("gdb".into()),
                    timeout: Duration::from_secs(60),
                },
                &CallContext::default(),
            )
        };
        let rep = run(&[("A", "\nx\n"), ("B C", "y")]).unwrap();
        assert_eq!(rep.exit_status, Some(7), "{rep:?}");
        for bad in [("", "v"), ("A=B", "v"), ("A", "x\0y")] {
            assert!(run(&[bad]).unwrap_err().contains("cannot set the variable"), "{bad:?}");
        }
    }

    /// The shell that starts the program drops some names (dash) and has its own values for others.
    #[test]
    fn gdb_hands_over_the_variables_that_a_shell_would_change() {
        if !debuggers().contains(&"gdb") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        // Counts the arguments that are not in its environment.
        let src = "#include <string.h>\nextern char **environ;\nint main(int argc, char **argv) {\n  int missing = 0;\n  for (int i = 1; i < argc; i++) {\n    char **e = environ;\n    while (*e && strcmp(*e, argv[i])) e++;\n    missing += !*e;\n  }\n  return missing;\n}\n";
        let Some(built) = compile(tmp.path(), "vars.c", src) else {
            return;
        };
        let dir = tmp.path().join("a=b");
        std::fs::create_dir(&dir).unwrap();
        std::fs::copy(&built, dir.join("vars")).unwrap();
        // GDB starts the program by its real path.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let run = |program: PathBuf, env: &[(&str, &str)]| {
            run_debug(
                &DebugRequest {
                    program,
                    args: env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
                    cwd: tmp.path().to_path_buf(),
                    stdin: None,
                    env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                    breakpoints: vec![],
                    commands: vec![],
                    debugger: Some("gdb".into()),
                    timeout: Duration::from_secs(60),
                },
                &CallContext::default(),
            )
        };
        let changed = [
            ("a.b", "1"),
            ("1x", "2"),
            ("é-%", "it's $HOME"),
            ("UID", " 5 "),
            ("PWD", "/nowhere"),
            ("OLDPWD", "x"),
            ("IFS", ":"),
            ("PS1", "$ "),
            ("PPID", "1"),
            ("SHLVL", "x"),
            ("OPTIND", "7"),
            ("LINENO", "9"),
            ("RANDOM", "4"),
            ("SHELLOPTS", "xtrace"),
            ("BASH_VERSION", "3"),
            ("POSIXLY_CORRECT", "0"),
            ("_", "u"),
        ];
        let plain = [
            ("EMPTY", ""),
            ("PADDED", " v\t"),
            ("LINES2", "a\nb"),
            ("SHELL", "/bin/x"),
        ];
        let all: Vec<_> = changed.iter().chain(&plain).copied().collect();
        let rep = run(built, &all).unwrap();
        assert_eq!(rep.exit_status, Some(0), "{rep:?}");
        for program in [dir.join("vars"), link.join("vars")] {
            let rep = run(program.clone(), &plain).unwrap();
            assert_eq!(rep.exit_status, Some(0), "{rep:?}");
            // Refused by name, not run without them.
            for var in changed {
                let e = run(program.clone(), &[plain[0], var]).unwrap_err();
                assert!(e.contains(&format!("{:?}", var.0)) && e.contains("in its path"), "{e}");
            }
        }
    }

    /// `env` takes a path with `=` for a variable, and then prints the environment of the server.
    #[test]
    fn a_program_path_with_an_equals_sign_never_prints_the_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "#include <stdlib.h>\n#include <string.h>\nint main(int argc, char **argv) {\n  const char *a = getenv(\"A\"), *b = getenv(\"B\");\n  return argc == 2 && !strcmp(argv[1], \" x=y \") && a && b && !strcmp(a, \" it's $HOME \\n\") && !strcmp(b, \"c\") ? 7 : 1;\n}\n";
        let Some(built) = compile(tmp.path(), "eq.c", src) else {
            return;
        };
        let dir = tmp.path().join("a=b dir");
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("p=q");
        std::fs::copy(&built, &exe).unwrap();
        for d in debuggers() {
            let run = |env: &[(&str, &str)]| {
                run_debug(
                    &DebugRequest {
                        program: exe.clone(),
                        args: vec![" x=y ".into()],
                        cwd: tmp.path().to_path_buf(),
                        stdin: None,
                        env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                        breakpoints: vec!["main".into()],
                        commands: vec!["continue".into()],
                        debugger: Some(d.into()),
                        timeout: Duration::from_secs(60),
                    },
                    &CallContext::default(),
                )
            };
            let shown = |r: &Result<DebugReport, String>| match r {
                Ok(rep) => serde_json::to_string(rep).unwrap(),
                Err(e) => e.clone(),
            };
            // Cargo sets this one for every test.
            let leaks = |r: &Result<DebugReport, String>| shown(r).contains("CARGO_MANIFEST_DIR=");
            if d == "gdb" {
                let rep = run(&[("A", " it's $HOME \n"), ("B", "c")]);
                assert!(!leaks(&rep), "{d} printed the environment");
                let rep = rep.unwrap();
                assert_eq!(rep.exit_status, Some(7), "{rep:?}");
                assert!(rep.stop_reason.is_none(), "{rep:?}");
                let odd = run(&[("A.B", " x ")]);
                assert!(!leaks(&odd), "{d} printed the environment");
                assert!(odd.unwrap_err().contains("`=` in its path"));
            } else {
                let rep = run(&[("A", " pad ")]);
                assert!(!leaks(&rep), "{d} printed the environment");
                assert_eq!(rep.unwrap().exit_status, Some(1));
            }
            for bad in [("", "v"), ("A=B", "v")] {
                assert!(
                    run(&[bad]).unwrap_err().contains("cannot set the variable"),
                    "{d} {bad:?}"
                );
            }
        }
    }

    /// The input file is in the temporary directory, whose name is the user's choice.
    #[test]
    fn lldb_reads_stdin_from_any_path() {
        if !debuggers().contains(&"lldb") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = "#include <stdio.h>\nint main(void) { int n = 0; while (getchar() != EOF) n++; return n; }\n";
        let Some(exe) = compile(tmp.path(), "count.c", src) else {
            return;
        };
        for name in ["t\"q", "\"a b\"", "it's", "b\\s\\", "`1+1`", "$x;#é"] {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let stdin = dir.join("stdin");
            std::fs::write(&stdin, "12345").unwrap();
            let req = DebugRequest {
                program: exe.clone(),
                args: vec![],
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                breakpoints: vec![],
                commands: vec![],
                debugger: None,
                timeout: Duration::from_secs(60),
            };
            // Elsewhere: LLDB 14 evaluates `1+1` in the path of a script, whatever its quotes.
            let script = tmp.path().join("script.lldb");
            std::fs::write(&script, lldb_script(&req, Some(&stdin), false).unwrap()).unwrap();
            let mut cmd = Command::new(find_tool("lldb").unwrap());
            cmd.args(lldb_args(&exe, &script)).current_dir(tmp.path());
            let ctx = CallContext::default();
            let cap = run_cmd_inner(&mut cmd, req.timeout, "lldb", None, &req.env, RunKind::Debugger, &ctx).unwrap();
            assert!(cap.stdout.contains("exited with status = 5"), "{name}: {cap:?}");
        }
    }

    #[test]
    fn a_hang_is_interrupted_located_and_killed() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "int spin(void) { volatile int i = 0; for (;;) i++; }\nint main(void) { return spin(); }\n";
        let Some(exe) = compile(tmp.path(), "hang.c", src) else {
            return;
        };
        for d in debuggers() {
            let rep = debug(&exe, d, &[], &[], 3);
            assert!(!rep.ok && rep.timed_out, "{d}: {rep:?}");
            assert!(rep.backtrace[0].function.starts_with("spin"), "{d}: {rep:?}");
            assert_eq!(
                rep.backtrace[0].file.as_deref(),
                tmp.path().join("hang.c").to_str(),
                "{d}"
            );
            assert!(
                rep.summary.contains("still running, interrupted in `spin"),
                "{d}: {}",
                rep.summary
            );
            let left = std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(|e| std::fs::read_link(e.ok()?.path().join("exe")).ok())
                .filter(|p| p.starts_with(&exe))
                .count();
            assert_eq!(left, 0, "{d} left the program running");
        }
    }

    #[test]
    fn runaway_recursion_gives_a_short_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "int f(int n) { volatile char b[64]; b[0] = n; return f(n + 1) + b[0]; }\nint main(void) { return f(0); }\n";
        let Some(exe) = compile(tmp.path(), "rec.c", src) else {
            return;
        };
        for d in debuggers() {
            let rep = debug(&exe, d, &[], &[], 60);
            assert!(rep.stop_reason.as_deref().unwrap().contains("SIGSEGV"), "{d}: {rep:?}");
            assert!(rep.backtrace_truncated && rep.frames_omitted > 0, "{d}: {rep:?}");
            let size = serde_json::to_string(&rep).unwrap().len();
            assert!(size < 8_000, "{d}: {size} bytes");
        }
    }

    #[test]
    fn a_rust_panic_shows_its_message_and_stack() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "fn load(v: &[i32], n: usize) -> i32 { v[n] }\nfn main() {\n  let _ = std::panic::catch_unwind(|| panic!(\"handled\"));\n  println!(\"{}\", load(&[1, 2], std::env::args().count() + 5));\n}\n";
        let Some(exe) = compile(tmp.path(), "boom.rs", src) else {
            return;
        };
        for d in debuggers() {
            let rep = debug(&exe, d, &[], &[], 60);
            assert_eq!(rep.exit_status, Some(101), "{d}: {rep:?}");
            assert!(
                rep.summary.contains("panicked at boom.rs:1:39: index out of bounds"),
                "{d}: {}",
                rep.summary
            );
            assert!(rep.backtrace[0].function.contains("load"), "{d}: {rep:?}");
            assert!(rep.backtrace.len() <= 3 && rep.frames_omitted > 0, "{d}: {rep:?}");
            assert!(rep.unresolved_breakpoints.is_empty(), "{d}: {rep:?}");
        }
    }

    #[test]
    fn commands_run_after_errors_and_the_summary_is_current() {
        let tmp = tempfile::tempdir().unwrap();
        let src = "int f(int n) {\n  int r = n <= 1 ? 1 : n * f(n - 1);\n  return r;\n}\nint main(void) { return f(4) - 17; }\n";
        let Some(exe) = compile(tmp.path(), "fact.c", src) else {
            return;
        };
        for d in debuggers() {
            let rep = debug(&exe, d, &["f"], &["p no_such_name", "p n * 100", "continue"], 60);
            assert!(rep.transcript.contains("400"), "{d} dropped a command: {rep:?}");
            assert!(
                rep.stop_reason.as_deref().unwrap().starts_with("breakpoint 1"),
                "{d}: {rep:?}"
            );
            assert!(rep.backtrace[0].function.contains("n=3"), "{d}: {rep:?}");
            assert!(rep.variables.iter().any(|v| v.ends_with("n = 3")), "{d}: {rep:?}");

            let delete = if d == "gdb" { "delete" } else { "breakpoint delete -f" };
            let rep = debug(&exe, d, &["f"], &[delete, "continue"], 60);
            assert_eq!((&rep.stop_reason, rep.exit_status), (&None, Some(7)), "{d}: {rep:?}");
            assert!(
                rep.summary.starts_with("program exited with status 7"),
                "{d}: {}",
                rep.summary
            );

            let rep = debug(&exe, d, &["fact.c:900"], &["p 1"], 60);
            assert_eq!(rep.unresolved_breakpoints, ["fact.c:900"], "{d}");
            assert!(rep.warnings[0].contains("without a process"), "{d}: {rep:?}");
        }
    }
}
