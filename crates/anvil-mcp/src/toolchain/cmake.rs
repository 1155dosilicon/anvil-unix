//! CMake builds.

use super::*;

pub(super) fn read_cmake_cache_value(build_dir: &Path, name: &str) -> Option<String> {
    let content = std::fs::read_to_string(build_dir.join("CMakeCache.txt")).ok()?;
    let prefix = format!("{name}:");
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            if let Some((_, val)) = rest.split_once('=') {
                return Some(val.trim().to_string());
            }
        }
    }
    None
}

/// Build type already configured in the build dir `req` resolves to, so a call without an
/// explicit `build_type` does not silently turn a Release tree into a Debug one.
pub fn configured_cmake_build_type(req: &CcBuildRequest) -> Option<String> {
    let sanitizers = normalize_sanitizers(&req.sanitizers).ok()?;
    read_cmake_cache_value(&effective_build_dir(req, &sanitizers), "CMAKE_BUILD_TYPE").filter(|t| !t.is_empty())
}

/// `-DNAME:TYPE=VALUE` for the options a user set in an existing cache, to carry them over
/// when the cache has to be deleted. Compilers, flags and detected paths are left out: they
/// belong to the old toolchain and CMake finds them again.
pub(super) fn cmake_user_options(build_dir: &Path) -> Vec<String> {
    const KEPT_CMAKE_VARS: [&str; 4] = [
        "CMAKE_INSTALL_PREFIX",
        "CMAKE_PREFIX_PATH",
        "CMAKE_MODULE_PATH",
        "CMAKE_TOOLCHAIN_FILE",
    ];
    let Ok(content) = std::fs::read_to_string(build_dir.join("CMakeCache.txt")) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|l| !l.starts_with(['#', '/']))
        .filter_map(|l| {
            let (key, value) = l.split_once('=')?;
            let (name, kind) = key.rsplit_once(':')?;
            let keep = if name.starts_with("CMAKE_") {
                KEPT_CMAKE_VARS.contains(&name)
            } else {
                matches!(kind, "BOOL" | "STRING" | "UNINITIALIZED")
            };
            (keep && !name.starts_with('"')).then(|| format!("-D{name}:{kind}={value}"))
        })
        .collect()
}

pub(super) fn has_static_flag(flags: &str) -> bool {
    flags.split_whitespace().any(|t| t == "-static")
}

pub(super) fn compiler_matches_cache(cached: &str, requested: &str) -> bool {
    let base = Path::new(cached)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cached)
        .to_ascii_lowercase();
    match requested.trim().to_ascii_lowercase().as_str() {
        "clang" | "clang++" => base.starts_with("clang"),
        "gcc" | "g++" => {
            base.starts_with("gcc") || base.starts_with("g++") || base.ends_with("-gcc") || base.ends_with("-g++")
        }
        _ => true,
    }
}

pub(super) fn can_skip_cmake_configure(build_path: &Path, req: &CcBuildRequest, sanitizers: &[String]) -> bool {
    if req.reconfigure || !req.extra_args.is_empty() {
        return false;
    }
    if !build_path.join("CMakeCache.txt").is_file() {
        return false;
    }
    let generator = read_cmake_cache_value(build_path, "CMAKE_GENERATOR").unwrap_or_default();
    let has_build_file = match generator.as_str() {
        "Ninja" | "Ninja Multi-Config" => build_path.join("build.ninja").is_file(),
        "Unix Makefiles" => build_path.join("Makefile").is_file(),
        _ => build_path.join("build.ninja").is_file() || build_path.join("Makefile").is_file(),
    };
    if !has_build_file {
        return false;
    }
    if let Some(comp) = req.compiler.as_deref() {
        let cached_c = read_cmake_cache_value(build_path, "CMAKE_C_COMPILER").unwrap_or_default();
        let cached_cxx = read_cmake_cache_value(build_path, "CMAKE_CXX_COMPILER").unwrap_or_default();
        if (!cached_c.is_empty() && !compiler_matches_cache(&cached_c, comp))
            || (!cached_cxx.is_empty() && !compiler_matches_cache(&cached_cxx, comp))
        {
            return false;
        }
    }
    let cached_linker_flags = read_cmake_cache_value(build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
    let expected_san = (!sanitizers.is_empty()).then(|| format!("-fsanitize={}", sanitizers.join(",")));
    match &expected_san {
        Some(flag) => {
            if !cached_linker_flags.split_whitespace().any(|t| t == flag) {
                return false;
            }
        }
        None => {
            if cached_linker_flags.contains("-fsanitize=") {
                return false;
            }
        }
    }
    if let Some(want_static) = req.static_link {
        let is_static = has_static_flag(&cached_linker_flags);
        if want_static != is_static {
            return false;
        }
    }
    let cached_type = read_cmake_cache_value(build_path, "CMAKE_BUILD_TYPE").unwrap_or_default();
    cached_type.eq_ignore_ascii_case(&req.build_type)
}

pub(super) fn built_executables(build_dir: &Path) -> Vec<PathBuf> {
    let mut exes = Vec::new();
    let mut stack = vec![build_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if path.is_dir() {
                if name_s == "CMakeFiles" || name_s.starts_with('.') {
                    continue;
                }
                stack.push(path);
            } else if is_executable(&path) {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if matches!(ext, "so" | "a" | "o" | "sh" | "py" | "cmake") || name_s.contains(".so.") {
                    continue;
                }
                exes.push(path);
            }
        }
    }
    exes.sort();
    exes
}

pub(super) fn build_cmake_project(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !req.workspace.join("CMakeLists.txt").is_file() {
        return Err(format!(
            "no CMakeLists.txt in {} (pass `files: [...]` to compile source files directly)",
            req.workspace.display()
        ));
    }
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let cmake = require_tool("cmake")?;
    let ninja = find_tool("ninja");
    let build_path = effective_build_dir(req, &sanitizers);

    let mut warnings = Vec::new();
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let started = Instant::now();
    let mut did_configure = false;

    if !can_skip_cmake_configure(&build_path, req, &sanitizers) {
        did_configure = true;
        let cached_generator = read_cmake_cache_value(&build_path, "CMAKE_GENERATOR");
        let cached_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
        let desired_generator = if ninja.is_some() {
            Some("Ninja")
        } else {
            warnings.push("ninja not found; using CMake default generator".into());
            None
        };
        // Avoid CMake generator/compiler/sanitizer cache mismatch errors when reconfiguring.
        let cached_compiler = |name: &str| {
            read_cmake_cache_value(&build_path, name)
                .filter(|v| !v.is_empty() && !v.ends_with("-NOTFOUND"))
                .map(PathBuf::from)
        };
        let cached_c = cached_compiler("CMAKE_C_COMPILER");
        let cached_cxx = cached_compiler("CMAKE_CXX_COMPILER");
        let requested_compiler = req.compiler.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let compiler_changed = requested_compiler.is_some_and(|comp| {
            [&cached_c, &cached_cxx]
                .into_iter()
                .flatten()
                .any(|c| !compiler_matches_cache(&c.to_string_lossy(), comp))
        });
        let clearing_sanitizers = sanitizers.is_empty() && cached_linker_flags.contains("-fsanitize=");
        let mut kept_options = Vec::new();
        let mut cache_kept = build_path.join("CMakeCache.txt").is_file();
        if compiler_changed
            || clearing_sanitizers
            || cached_generator
                .as_deref()
                .zip(desired_generator)
                .is_some_and(|(cached, desired)| cached != desired && req.reconfigure)
        {
            kept_options = cmake_user_options(&build_path);
            let _ = std::fs::remove_file(build_path.join("CMakeCache.txt"));
            cache_kept = false;
        }
        let mut cfg_args: Vec<String> = vec![
            "-S".into(),
            req.workspace.display().to_string(),
            "-B".into(),
            build_path.display().to_string(),
            format!("-DCMAKE_BUILD_TYPE={}", req.build_type),
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
        ];
        if let Some(gen) = desired_generator {
            let keep_cached = cached_generator
                .as_deref()
                .is_some_and(|c| c != gen && !req.reconfigure && !compiler_changed);
            if !keep_cached {
                cfg_args.extend(["-G".into(), gen.into()]);
            }
        }
        cfg_args.extend(kept_options);
        // Passing a compiler other than the cached one makes CMake throw the whole cache away
        // (user options and build type included), so an existing choice is left alone.
        let has_cached_compiler = cached_c.is_some() || cached_cxx.is_some();
        let (cc_tool, cxx_tool) = match requested_compiler {
            Some("gcc" | "g++" | "clang" | "clang++") | None if has_cached_compiler && cache_kept => (None, None),
            None if has_cached_compiler => (cached_c, cached_cxx),
            Some("gcc") | Some("g++") => (Some(require_tool("gcc")?), find_tool("g++")),
            Some("clang") | Some("clang++") => (Some(require_tool("clang")?), find_tool("clang++")),
            Some(other) => return Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
            None => (find_tool("clang"), find_tool("clang++")),
        };
        if let Some(cc) = cc_tool {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_COMPILER=")) {
                cfg_args.push(format!("-DCMAKE_C_COMPILER={}", cc.display()));
            }
        }
        if let Some(cxx) = cxx_tool {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_COMPILER=")) {
                cfg_args.push(format!("-DCMAKE_CXX_COMPILER={}", cxx.display()));
            }
        }
        let san_flag = (!sanitizers.is_empty()).then(|| format!("-fsanitize={}", sanitizers.join(",")));
        let base_flags = match &san_flag {
            Some(sf) => format!("-Wall -Wextra -fdiagnostics-parseable-fixits {sf} -fno-omit-frame-pointer"),
            None => "-Wall -Wextra -fdiagnostics-parseable-fixits".into(),
        };
        if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS_INIT=")) {
            cfg_args.push(format!("-DCMAKE_C_FLAGS_INIT={base_flags}"));
        }
        if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS_INIT=")) {
            cfg_args.push(format!("-DCMAKE_CXX_FLAGS_INIT={base_flags}"));
        }
        // When sanitizers are requested on an existing build dir, `*_INIT` is ignored by CMake cache,
        // so also set `CMAKE_C_FLAGS` / `CMAKE_CXX_FLAGS` explicitly unless caller overrode them.
        if let Some(sf) = &san_flag {
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=")) {
                cfg_args.push(format!("-DCMAKE_C_FLAGS={base_flags}"));
            }
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=")) {
                cfg_args.push(format!("-DCMAKE_CXX_FLAGS={base_flags}"));
            }
            if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS")) {
                cfg_args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={sf}"));
            }
            if !req
                .extra_args
                .iter()
                .any(|a| a.starts_with("-DCMAKE_SHARED_LINKER_FLAGS"))
            {
                cfg_args.push(format!("-DCMAKE_SHARED_LINKER_FLAGS={sf}"));
            }
        }
        let has_any_san = san_flag.is_some() || has_sanitizer_flag(&req.extra_args);
        if req.static_link == Some(true) {
            if has_any_san {
                warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
            } else if !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS")) {
                cfg_args.push("-DCMAKE_EXE_LINKER_FLAGS=-static".into());
            }
        } else if req.static_link == Some(false)
            && has_static_flag(&cached_linker_flags)
            && san_flag.is_none()
            && !req.extra_args.iter().any(|a| a.starts_with("-DCMAKE_EXE_LINKER_FLAGS"))
        {
            let cleaned: Vec<&str> = cached_linker_flags
                .split_whitespace()
                .filter(|t| *t != "-static")
                .collect();
            cfg_args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={}", cleaned.join(" ")));
        }
        cfg_args.extend(req.extra_args.iter().cloned());

        let mut cfg_cmd = Command::new(&cmake);
        cfg_cmd.args(&cfg_args).current_dir(&req.workspace);
        let cfg_cap = run_cmd(&mut cfg_cmd, req.timeout, "cmake configure", None, &req.env, ctx)?;
        let out = clean_text(&cfg_cap.stdout);
        let err = clean_text(&cfg_cap.stderr);
        if !cfg_cap.success() {
            diagnostics.extend(parse_clang_diagnostics(&err));
            absolutize_diagnostics(&mut diagnostics, &[build_path.as_path(), req.workspace.as_path()]);
            return Ok(finish_report(
                ctx,
                RunParts {
                    tool: "cmake".into(),
                    action: "cmake configure".into(),
                    command: full_command(&cmake, &cfg_args),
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

    let mut build_args = vec!["--build".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        build_args.push("--target".into());
        build_args.push(target.clone());
    }
    let mut build_cmd = Command::new(&cmake);
    build_cmd.args(&build_args).current_dir(&req.workspace);
    let mut cap = run_cmd(&mut build_cmd, req.timeout, "cmake build", None, &req.env, ctx)?;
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
            tool: "cmake".into(),
            action: "cmake build".into(),
            command: full_command(&cmake, &build_args),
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
