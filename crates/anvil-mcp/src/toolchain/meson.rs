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

/// Value of an option in an existing build dir; lists are joined with commas.
fn meson_option(build_dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(build_dir.join("meson-info/intro-buildoptions.json")).ok()?;
    let options: Vec<Value> = serde_json::from_str(&text).ok()?;
    let value = &options.iter().find(|o| o["name"] == name)?["value"];
    match value {
        Value::Array(items) => Some(items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")),
        other => other.as_str().map(str::to_string),
    }
}

/// `b_sanitize` as a sorted list (`none` and an empty value mean no sanitizer).
fn sanitizer_set(value: &str) -> Vec<&str> {
    let mut set: Vec<&str> = value.split(',').map(str::trim).collect();
    set.retain(|s| !s.is_empty() && *s != "none");
    set.sort_unstable();
    set
}

/// Whether the build dir was configured with the C/C++ compiler `requested` (`gcc`/`clang`).
/// `None` when Meson does not say.
fn meson_compiler_matches(build_dir: &Path, requested: &str) -> Option<bool> {
    let ids = compiler_ids(build_dir).or_else(|| {
        // Older Meson (0.61, Ubuntu 22.04) has no `intro-compilers.json`.
        let log = std::fs::read(build_dir.join("meson-logs/meson-log.txt")).ok()?;
        Some(compiler_ids_from_log(&String::from_utf8_lossy(&log)))
    })?;
    let family = if requested.starts_with("clang") { "clang" } else { "gcc" };
    (!ids.is_empty()).then(|| ids.iter().all(|id| id == family))
}

fn compiler_ids(build_dir: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(build_dir.join("meson-info/intro-compilers.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let ids = ["c", "cpp"].iter().filter_map(|l| v["host"][l]["id"].as_str());
    Some(ids.map(str::to_string).collect())
}

/// `C compiler for the host machine: cc (gcc 11.4.0 "cc (Ubuntu ...) 11.4.0")` gives `gcc`.
fn compiler_ids_from_log(log: &str) -> Vec<String> {
    log.lines()
        .filter(|l| {
            l.starts_with("C compiler for the host machine:") || l.starts_with("C++ compiler for the host machine:")
        })
        .filter_map(|l| l.split_once(" (")?.1.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// Present when the sanitizers of this build dir came from a `sanitizers` parameter.
fn sanitizer_marker(build_dir: &Path) -> PathBuf {
    build_dir.join("meson-private").join("anvil-sanitizers.txt")
}

fn parse_meson_warnings(stdout: &str) -> Vec<CompilerDiagnostic> {
    let text: String = stdout
        .lines()
        .filter(|l| l.contains(": WARNING: "))
        .map(|l| l.replacen(": WARNING: ", ": warning: ", 1) + "\n")
        .collect();
    parse_clang_diagnostics(&text)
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
    let mut env = req.env.clone();
    let compiler = req.compiler.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let compilers = match compiler {
        None => None,
        Some("clang" | "clang++") => Some(("clang", "clang++")),
        Some("gcc" | "g++") => Some(("gcc", "g++")),
        Some(other) => return Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
    };
    if let Some((cc, cxx)) = compilers {
        env.entry("CC".into()).or_insert_with(|| cc.into());
        env.entry("CXX".into()).or_insert_with(|| cxx.into());
    }

    let mut unused = Vec::new();
    if req.output.is_some() {
        unused.push("output");
    }
    warnings.extend(ignored_params(&unused, "project builds"));
    if req.static_link.is_some() {
        warnings.extend(ignored_params(
            &["static_link"],
            "Meson builds; use extra_args such as `-Dprefer_static=true` or `-Dc_link_args=-static`",
        ));
    }

    // Options that differ from the existing configuration: Meson ignores them unless told
    // to reconfigure.
    let mut options: Vec<String> = Vec::new();
    if !req.build_type.is_empty() {
        let wanted = meson_buildtype(&req.build_type);
        if !already_init || meson_option(&build_path, "buildtype").as_deref() != Some(wanted) {
            options.push(format!("--buildtype={wanted}"));
        }
    }
    let marker = sanitizer_marker(&build_path);
    let current = meson_option(&build_path, "b_sanitize").unwrap_or_default();
    if !sanitizers.is_empty() {
        let wanted = sanitizers.join(",");
        if !already_init || sanitizer_set(&current) != sanitizer_set(&wanted) {
            options.push(format!("-Db_sanitize={wanted}"));
        }
    } else if marker.is_file() && !sanitizer_set(&current).is_empty() {
        options.push("-Db_sanitize=none".into());
        warnings.push("removed the sanitizers an earlier Anvil call enabled in this build dir".into());
    }
    let switch_compiler =
        already_init && compiler.is_some_and(|c| meson_compiler_matches(&build_path, c) == Some(false));
    let needs_setup = !build_path.join("build.ninja").is_file()
        || req.reconfigure
        || !req.extra_args.is_empty()
        || !options.is_empty()
        || switch_compiler;
    if needs_setup {
        did_configure = true;
        if already_init && !options.is_empty() {
            // Up to Meson 1.3 at least, `setup --reconfigure -Db_sanitize=...` reports the new value
            // but generates the old flags. Stored first, it applies. `setup` reports any error.
            let mut store = Command::new(&meson);
            store
                .arg("configure")
                .arg(&build_path)
                .args(&options)
                .current_dir(&req.workspace);
            run_cmd(&mut store, req.timeout, "meson configure", None, &env, ctx)?;
        }
        let mut setup_args = vec!["setup".into(), build_path.display().to_string()];
        if switch_compiler {
            // Meson cannot change the compiler of a build dir; `--wipe` starts it over with
            // the options it was created with.
            setup_args.push("--wipe".into());
            warnings.push(format!(
                "recreated {} for `{}`; its Meson options were carried over",
                build_path.display(),
                compiler.unwrap_or_default()
            ));
        } else if already_init {
            setup_args.push("--reconfigure".into());
        }
        setup_args.extend(options);
        setup_args.extend(req.extra_args.iter().cloned());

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
        if sanitizers.is_empty() {
            let _ = std::fs::remove_file(&marker);
        } else {
            let _ = std::fs::write(&marker, sanitizers.join(","));
        }
        // Meson prints its own warnings (`meson.build:3: WARNING: ...`) on stdout.
        diagnostics.extend(parse_meson_warnings(&out));
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
    }

    let mut compile_args = vec!["compile".into(), "-C".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        compile_args.push(target.clone());
    }
    let mut compile_cmd = Command::new(&meson);
    compile_cmd.args(&compile_args).current_dir(&req.workspace);
    let mut cap = run_cmd(
        &mut compile_cmd,
        req.timeout,
        "meson compile",
        None,
        &project_env(&req.env),
        ctx,
    )?;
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
    let mut executables = Vec::new();
    if cap.success() {
        let (found, warning) = built_executables(&build_path, ctx);
        executables = found;
        warnings.extend(warning);
    }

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

#[cfg(test)]
mod meson_tests {
    use super::*;

    #[test]
    fn reads_the_compiler_from_the_log_of_older_meson() {
        let log = "Project name: m\nC compiler for the host machine: cc (gcc 11.4.0 \"cc (Ubuntu 11.4.0) 11.4.0\")\nC linker for the host machine: cc ld.bfd 2.38\nC++ compiler for the host machine: clang++ (clang 14.0.0 \"Ubuntu clang\")\n";
        assert_eq!(compiler_ids_from_log(log), ["gcc", "clang"]);
    }

    #[test]
    fn existing_build_dirs_follow_the_requested_options() {
        if !have_tools(&["meson", "ninja", "clang", "gcc"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(
            ws.join("meson.build"),
            "project('m', 'c')\nexecutable('app', 'app.c')\n",
        )
        .unwrap();
        std::fs::write(ws.join("app.c"), "int main(void) { return 0; }\n").unwrap();
        let ctx = CallContext::default();
        let mut req = CcBuildRequest::bare(ws);
        for sanitizer in ["address", "undefined"] {
            req.sanitizers = vec![sanitizer.into()];
            let rep = run_cc_build(&req, &ctx).unwrap();
            assert!(rep.ok, "{rep:?}");
            let ninja = std::fs::read_to_string(ws.join("build-san/build.ninja")).unwrap();
            assert!(
                ninja.contains(&format!("-fsanitize={sanitizer}")),
                "{sanitizer} was not applied"
            );
        }

        req = CcBuildRequest::bare(ws);
        req.compiler = Some("gcc".into());
        assert!(run_cc_build(&req, &ctx).unwrap().ok);
        req.compiler = Some("clang".into());
        req.build_type = "Release".into();
        req.static_link = Some(true);
        let rep = run_cc_build(&req, &ctx).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.starts_with("`static_link` had no effect")),
            "{rep:?}"
        );
        let build = ws.join("build");
        assert_eq!(meson_option(&build, "buildtype").as_deref(), Some("release"));
        assert_eq!(meson_compiler_matches(&build, "clang"), Some(true));
        assert!(
            rep.output.is_some_and(|o| o.ends_with("app")),
            "only the program counts"
        );

        // Nothing asked for: the configuration stays.
        let rep = run_cc_build(&CcBuildRequest::bare(ws), &ctx).unwrap();
        assert!(rep.ok && rep.warnings.is_empty() && !rep.refresh_clangd, "{rep:?}");
        assert_eq!(meson_option(&build, "buildtype").as_deref(), Some("release"));
    }
}
