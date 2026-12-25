//! Meson builds.

use super::*;

pub(super) fn meson_buildtype(build_type: &str) -> &'static str {
    match build_type.trim().to_ascii_lowercase().as_str() {
        "release" => "release",
        "relwithdebinfo" | "debugoptimized" => "debugoptimized",
        "minsizerel" | "minsize" => "minsize",
        _ => "debug",
    }
}

pub(super) fn build_meson_project(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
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
