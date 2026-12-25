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
