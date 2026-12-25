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
    // Like a shell: a bare name is a command on PATH. A repository must not be able to replace
    // `git` or `python3` with a file of its own. `./name` always means the local file.
    let bare = program.to_str().filter(|p| !p.contains('/'));
    if let Some(found) = bare.and_then(find_tool) {
        return Ok(found);
    }
    let joined = cwd.join(program);
    if is_executable(&joined) {
        return Ok(joined);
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

/// Warning when the bare name `program` ran a system command although `cwd` has its own.
pub(super) fn shadowed_program(program: &Path, exe: &Path, cwd: &Path) -> Option<String> {
    let name = program.to_str().filter(|p| !p.contains('/'))?;
    let local = cwd.join(name);
    (local != exe && is_executable(&local)).then(|| {
        format!(
            "ran {}, not the `{name}` in {}; use `./{name}` for that one",
            exe.display(),
            cwd.display()
        )
    })
}

/// The first frame inside the project, else the first that exists outside `/usr`. A finding with
/// neither gets no location: a path nobody can open only misleads.
fn project_frame(frames: &[(String, u32)], cwd: &Path) -> Option<(String, u32)> {
    let root = cwd.ancestors().find(|a| a.join(".git").exists()).unwrap_or(cwd);
    let existing: Vec<(PathBuf, u32)> = frames
        .iter()
        .map(|(f, l)| (cwd.join(f), *l))
        .filter(|(f, _)| f.is_file())
        .collect();
    existing
        .iter()
        .find(|(f, _)| f.starts_with(root))
        .or_else(|| existing.iter().find(|(f, _)| !f.starts_with("/usr")))
        .map(|(f, l)| (f.display().to_string(), *l))
}

/// `by 0x40: main (/long/path/a.c:5)`: relative to `cwd`, or only the name for code elsewhere.
fn shorten_frame(note: &str, cwd: &Path) -> String {
    let Some(open) = note.rfind("(/") else {
        return note.to_string();
    };
    let path = &note[open + 1..];
    let short = match Path::new(path).strip_prefix(cwd) {
        Ok(rel) => rel.to_str().unwrap_or(path),
        Err(_) => path.rsplit('/').next().unwrap_or(path),
    };
    format!("{}{short}", &note[..=open])
}

pub fn run_program(req: &ProgramRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    let exe = resolve_program(&req.program, &req.cwd)?;
    let _active = active_call();
    let shadowed = shadowed_program(&req.program, &exe, &req.cwd);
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
                RunKind::Program,
                ctx,
            )?;
            let stdout = clean_text(&cap.stdout);
            let stderr = clean_text(&cap.stderr);
            let mut warnings: Vec<String> = shadowed.into_iter().collect();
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
            // One log per process: a forked child writes its own report. The directory also
            // collects anything else Valgrind names after the log.
            let log_dir = tempfile::tempdir().map_err(|e| format!("failed to create valgrind log directory: {e}"))?;
            let mut vg_args: Vec<String> = vec![
                "--leak-check=full".into(),
                "--show-leak-kinds=definite,indirect".into(),
                "--track-origins=yes".into(),
                "--fullpath-after=".into(),
                format!("--log-file={}/%p", log_dir.path().display()),
                "--".into(),
                exe.display().to_string(),
            ];
            vg_args.extend(req.args.iter().cloned());

            let mut cmd = Command::new(&valgrind);
            cmd.args(&vg_args).current_dir(&req.cwd);
            // Valgrind writes its own core, as large as the program, next to the log.
            disable_core_dumps(&mut cmd);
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
            let mut logs: Vec<PathBuf> = std::fs::read_dir(log_dir.path())
                .map(|d| d.filter_map(|e| Some(e.ok()?.path())).collect())
                .unwrap_or_default();
            logs.sort_by_key(|p| p.file_name().and_then(|n| n.to_str()?.parse::<u32>().ok()));
            let raw_logs: Vec<String> = logs
                .iter()
                .map(|p| String::from_utf8_lossy(&std::fs::read(p).unwrap_or_default()).into_owned())
                .collect();
            let raw_log = raw_logs.concat();
            let locate = |frames: &[(String, u32)]| project_frame(frames, &req.cwd);
            let vg = merge_valgrind(raw_logs.iter().map(|l| parse_valgrind(l, &locate)).collect());
            let mut diagnostics = vg.diagnostics;
            for note in diagnostics.iter_mut().flat_map(|d| &mut d.notes) {
                *note = shorten_frame(note, &req.cwd);
            }
            let mut warnings: Vec<String> = shadowed.into_iter().collect();
            if vg.summary.is_none() && cap.success() {
                warnings.push(
                    "Valgrind wrote no error summary (the program probably replaced itself with exec), \
                     so memory errors were not checked"
                        .into(),
                );
            }
            warnings.extend(vg.leak_summary);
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
            let mut warnings: Vec<String> = shadowed.into_iter().collect();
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

#[cfg(test)]
mod unit {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn run(cwd: &Path, program: &str, args: &[&str], runner: &str) -> ToolchainRunReport {
        run_program(
            &ProgramRequest {
                program: program.into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                cwd: cwd.to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                runner: runner.into(),
                timeout: Duration::from_secs(60),
            },
            &CallContext::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_project_file_does_not_replace_a_system_command() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["ls", "only_here"] {
            let path = tmp.path().join(name);
            std::fs::write(&path, "#!/bin/sh\necho LOCAL\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let rep = run(tmp.path(), "ls", &[], "direct");
        assert!(rep.stdout.contains("only_here"), "{rep:?}");
        assert!(rep.warnings[0].contains("use `./ls`"), "{rep:?}");
        for local in ["./ls", "only_here"] {
            let rep = run(tmp.path(), local, &[], "direct");
            assert_eq!((rep.stdout.as_str(), rep.warnings.len()), ("LOCAL\n", 0), "{rep:?}");
        }
    }

    #[test]
    fn program_output_is_not_mistaken_for_a_sanitizer_report() {
        let tmp = tempfile::tempdir().unwrap();
        let rep = run(
            tmp.path(),
            "echo",
            &["a.c:1:2: runtime error: x\nSUMMARY: AddressSanitizer: y"],
            "direct",
        );
        assert!(rep.ok && rep.crash.is_none(), "{rep:?}");
    }

    #[test]
    fn background_processes_and_binary_output_are_mentioned() {
        let tmp = tempfile::tempdir().unwrap();
        let rep = run(tmp.path(), "sh", &["-c", "sleep 3005.5 & echo ok"], "direct");
        assert!(rep.ok && rep.stdout == "ok\n", "{rep:?}");
        assert!(rep.warnings[0].contains("sleep (pid "), "{rep:?}");
        let rep = run(tmp.path(), "head", &["-c", "20000", "/dev/zero"], "direct");
        assert!(rep.truncated && rep.stdout.len() < 300, "{rep:?}");
        assert!(rep.stdout.contains("20000 bytes"), "{rep:?}");
    }

    #[test]
    fn valgrind_points_at_the_project_and_keeps_the_exit_code() {
        let Some(cc) = find_tool("clang").or_else(|| find_tool("gcc")) else {
            eprintln!("skipping: no C compiler");
            return;
        };
        if find_tool("valgrind").is_none() {
            eprintln!("skipping: valgrind not installed");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("vg.c");
        std::fs::write(
            &src,
            concat!(
                "#include <stdio.h>\n#include <stdlib.h>\n#include <sys/wait.h>\n#include <unistd.h>\n",
                "int main(int c, char **v) {\n",
                "  if (v[1][0] == 'f') { if (!fork()) { int *p = malloc(8); p[2] = 1; _exit(0); } wait(0); return 0; }\n",
                "  char *s = malloc(3); s[0] = s[1] = s[2] = 'a';\n",
                "  printf(\"%s\\n\", s);\n",
                "  if (v[1][0] == 's') *(volatile int *)0 = 1;\n",
                "  free(s); return 3; }\n",
            ),
        )
        .unwrap();
        let out = Command::new(cc)
            .args(["-g", "-w", "-o", "vg", "vg.c"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        assert!(out.success());

        let rep = run(tmp.path(), "./vg", &["print"], "valgrind");
        assert!(!rep.ok);
        assert_eq!(rep.exit_code, Some(3), "{rep:?}");
        let d = &rep.diagnostics[0];
        assert_eq!((d.file.as_deref(), d.line), (src.to_str(), Some(8)), "{rep:?}");
        assert!(d.notes.iter().any(|n| n.contains("main (vg.c:8)")), "{rep:?}");

        let rep = run(tmp.path(), "./vg", &["fork"], "valgrind");
        assert!(!rep.ok && rep.summary.contains(" 1 errors from 1 contexts"), "{rep:?}");

        // The core Valgrind writes goes next to the log or into the working directory.
        let rep = run(tmp.path(), "./vg", &["segv"], "valgrind");
        assert_eq!(rep.signal, Some(11), "{rep:?}");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2, "no core left behind");
    }

    #[test]
    fn a_location_is_the_project_frame_or_none() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.c"), "").unwrap();
        let own = tmp.path().join("a.c").display().to_string();
        let frames = |names: &[&str]| -> Vec<(String, u32)> { names.iter().map(|n| (n.to_string(), 7)).collect() };
        assert_eq!(
            project_frame(&frames(&["vfprintf.c", "/bin/sh", &own]), tmp.path()),
            Some((own.clone(), 7))
        );
        assert_eq!(
            project_frame(&frames(&["vfprintf.c", "/usr/bin/env"]), tmp.path()),
            None
        );
        assert_eq!(
            shorten_frame(&format!("by 0x1: main ({own}:5)"), tmp.path()),
            "by 0x1: main (a.c:5)"
        );
        assert_eq!(
            shorten_frame("at 0x1: puts (/usr/src/libc/puts.c:5)", tmp.path()),
            "at 0x1: puts (puts.c:5)"
        );
    }
}
