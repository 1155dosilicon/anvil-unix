//! `rust_cargo`.

use super::*;

#[derive(Debug, Clone)]
pub struct CargoRequest {
    pub action: String,
    pub workspace: PathBuf,
    pub release: bool,
    pub package: Option<String>,
    pub test_filter: Option<String>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

pub(super) fn cargo_built_executables(stdout: &str) -> Vec<PathBuf> {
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
    let mut cap = run_cmd(&mut cmd, req.timeout, &label, None, &req.env, ctx)?;

    let mut warnings = Vec::new();
    if !cap.success() && !args.iter().any(|a| a == "--offline") && is_network_failure(&cap.stderr) {
        let mut offline_args = args.clone();
        offline_args.insert(0, "--offline".into());
        let mut offline_cmd = Command::new(&cargo);
        offline_cmd.args(&offline_args).current_dir(&req.workspace);
        if let Ok(cap2) = run_cmd(&mut offline_cmd, req.timeout, &label, None, &req.env, ctx) {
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
            strace: None,
            output: None,
            executables,
            compile_commands: None,
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    ))
}

// ---------------------------------------------------------------------------
// cc_build & cc_test
// ---------------------------------------------------------------------------
