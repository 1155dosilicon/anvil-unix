//! `cc_lint_format`.

use super::*;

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

pub(super) fn has_clang_tidy_config(files: &[PathBuf], workspace: &Path) -> bool {
    let start = files.first().and_then(|f| f.parent()).unwrap_or(workspace);
    start
        .ancestors()
        .any(|d| d.join(".clang-tidy").is_file() || d.join("_clang-tidy").is_file())
}

pub(super) fn find_compile_db_dir(workspace: &Path, explicit: Option<&str>) -> Option<PathBuf> {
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
            let mut diagnostics = fold_clang_format(parse_clang_diagnostics(&stderr));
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
            let (tidy_extra, compiler_extra): (&[String], &[String]) =
                match req.extra_args.iter().position(|a| a == "--") {
                    Some(idx) => (&req.extra_args[..idx], &req.extra_args[idx + 1..]),
                    None => (req.extra_args.as_slice(), &[]),
                };
            let user_set_checks = tidy_extra
                .iter()
                .any(|a| a == "-checks" || a == "--checks" || a.starts_with("-checks=") || a.starts_with("--checks="));
            let db_dir = find_compile_db_dir(&req.workspace, req.build_dir.as_deref());
            let mut base: Vec<String> = Vec::new();
            if let Some(db) = &db_dir {
                base.push("-p".into());
                base.push(db.display().to_string());
            }
            if !user_set_checks && !has_clang_tidy_config(&resolved_files, &req.workspace) {
                base.push("-checks=clang-analyzer-*,bugprone-*,performance-*,portability-*".into());
            }
            if fix {
                base.push("--fix".into());
                base.push("--fix-errors".into());
            }
            base.extend(tidy_extra.iter().cloned());
            // Flags after `--` apply to every file of a run, so C and C++ need one run each.
            // With compile_commands.json each file has its own.
            let explicit_flags = db_dir.is_none() || !compiler_extra.is_empty();
            let cpp_file = |f: &&PathBuf| is_cpp_source(f);
            let groups: Vec<(bool, Vec<&PathBuf>)> =
                if explicit_flags && mixes_c_and_cpp(&resolved_files, compiler_extra) {
                    // Headers named `.h` go with the C++ files, which can include both kinds.
                    let is_c = |f: &&PathBuf| f.extension().is_some_and(|e| e == "c");
                    vec![
                        (false, resolved_files.iter().filter(is_c).collect()),
                        (true, resolved_files.iter().filter(|f| !is_c(f)).collect()),
                    ]
                } else {
                    let cpp = resolved_files.iter().any(|f| cpp_file(&f));
                    vec![(cpp, resolved_files.iter().collect())]
                };
            let mixed = groups.len() > 1;
            let runs: Vec<Vec<String>> = groups
                .iter()
                .map(|(cpp, files)| {
                    let mut args = base.clone();
                    args.extend(files.iter().map(|f| f.display().to_string()));
                    if explicit_flags {
                        args.push("--".into());
                        if db_dir.is_none() && !compiler_extra.iter().any(|a| a.starts_with("-std=")) {
                            args.push(if *cpp { "-std=c++20" } else { "-std=c17" }.into());
                        }
                        if mixed {
                            args.extend(args_for_language(compiler_extra, *cpp));
                        } else {
                            args.extend(compiler_extra.iter().cloned());
                        }
                    }
                    args
                })
                .collect();
            let empty_env = BTreeMap::new();
            let run = |args: &Vec<String>| {
                let mut cmd = Command::new(&bin);
                cmd.args(args).current_dir(&req.workspace);
                run_cmd(&mut cmd, req.timeout, "clang-tidy", None, &empty_env, ctx)
            };
            let caps: Vec<Captured> = if fix {
                // Both runs may edit the same header.
                runs.iter().map(run).collect::<Result<_, _>>()?
            } else {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = runs.iter().map(|args| scope.spawn(|| run(args))).collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| Err("clang-tidy runner panicked".into())))
                        .collect::<Result<_, _>>()
                })?
            };
            let args = runs[caps.iter().position(|c| !c.success()).unwrap_or(0)].clone();
            let cap = merge_captures(caps);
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

#[cfg(test)]
mod lint_tests {
    use super::*;

    fn request(ws: &Path, tool: &str, files: &[&str]) -> CcLintFormatRequest {
        CcLintFormatRequest {
            workspace: ws.to_path_buf(),
            tool: tool.into(),
            mode: "check".into(),
            files: files.iter().map(|f| f.to_string()).collect(),
            build_dir: None,
            extra_args: Vec::new(),
            timeout: Duration::from_secs(60),
        }
    }

    #[test]
    fn clang_tidy_checks_c_as_c_in_mixed_lists() {
        if !have_tools(&["clang-tidy"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.cpp"), "int main() { return 0; }\n").unwrap();
        std::fs::write(
            tmp.path().join("b.c"),
            "#include <stdlib.h>\nint *make(void) {\n  int *p = malloc(sizeof *p);\n  return p;\n}\n",
        )
        .unwrap();
        let req = request(tmp.path(), "clang-tidy", &["a.cpp", "b.c"]);
        let rep = run_cc_lint_format(&req, &CallContext::default()).unwrap();
        assert!(rep.ok, "{rep:?}");
    }

    #[test]
    fn clang_format_reports_each_file_once() {
        if !have_tools(&["clang-format"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ugly: String = (0..200)
            .map(|i| format!("int   f{i}( void ){{return {i};}}\n"))
            .collect();
        for name in ["a.c", "b.c"] {
            std::fs::write(tmp.path().join(name), &ugly).unwrap();
        }
        let req = request(tmp.path(), "clang-format", &["a.c", "b.c"]);
        let rep = run_cc_lint_format(&req, &CallContext::default()).unwrap();
        assert!(
            !rep.ok && rep.summary.contains("2 file(s) need formatting"),
            "{}",
            rep.summary
        );
        assert_eq!(rep.diagnostics.len(), 2, "{rep:?}");
        assert!(rep.diagnostics[0].message.ends_with("(+192 more)"), "{rep:?}");
    }
}
