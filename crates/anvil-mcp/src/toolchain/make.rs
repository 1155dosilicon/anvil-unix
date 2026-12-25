//! Makefile builds.

use super::*;

/// Warnings for parameters a Makefile gives no standard way to apply.
pub(super) fn unused_make_params(req: &CcBuildRequest) -> Vec<String> {
    let given = [
        ("static_link", req.static_link == Some(true)),
        ("build_type", !req.build_type.is_empty()),
        ("build_dir", req.build_dir_explicit),
        ("reconfigure", req.reconfigure),
        ("output", req.output.is_some()),
    ];
    let names: Vec<&str> = given.iter().filter(|(_, g)| *g).map(|(n, _)| *n).collect();
    ignored_params(
        &names,
        "Makefile builds (pass variables in `extra_args`, e.g. `CFLAGS=-O2`)",
    )
    .into_iter()
    .collect()
}

pub(super) fn build_make_project(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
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

    let mut warnings = unused_make_params(req);
    if !sanitizers.is_empty() {
        warnings.push(format!(
            "`sanitizers` is not injected automatically into Makefile builds (pass CFLAGS/LDFLAGS in `extra_args` or `env` for `-fsanitize={}`)",
            sanitizers.join(",")
        ));
    }

    let mut cmd = Command::new(&make);
    cmd.args(&args).current_dir(&req.workspace);
    let cap = run_cmd(&mut cmd, req.timeout, "make", None, &project_env(&req.env), ctx)?;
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
