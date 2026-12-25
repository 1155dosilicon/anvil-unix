//! `cc_test`.

use super::*;

#[derive(Debug, Clone)]
pub struct CcTestRequest {
    pub build: CcBuildRequest,
    pub build_first: bool,
    pub filter: Option<String>,
}

pub(super) fn makefile_test_target(workspace: &Path) -> &'static str {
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
