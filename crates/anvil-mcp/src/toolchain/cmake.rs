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

/// Build type already configured in the build dir `req` resolves to.
pub fn configured_cmake_build_type(req: &CcBuildRequest) -> Option<String> {
    let sanitizers = normalize_sanitizers(&req.sanitizers).ok()?;
    read_cmake_cache_value(&effective_build_dir(req, &sanitizers), "CMAKE_BUILD_TYPE").filter(|t| !t.is_empty())
}

/// `-DNAME:TYPE=VALUE` for the options a user set in an existing cache, to carry them over
/// when the cache has to be recreated for another compiler. Compilers and detected paths are
/// left out: they belong to the old toolchain and CMake finds them again.
pub(super) fn cmake_user_options(build_dir: &Path) -> Vec<String> {
    const KEPT_CMAKE_VARS: [&str; 10] = [
        "CMAKE_BUILD_TYPE",
        "CMAKE_CONFIGURATION_TYPES",
        "CMAKE_INSTALL_PREFIX",
        "CMAKE_PREFIX_PATH",
        "CMAKE_MODULE_PATH",
        "CMAKE_TOOLCHAIN_FILE",
        "CMAKE_POLICY_VERSION_MINIMUM",
        "CMAKE_EXE_LINKER_FLAGS",
        "CMAKE_SHARED_LINKER_FLAGS",
        "CMAKE_MODULE_LINKER_FLAGS",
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
                    || ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"].iter().any(|p| name.starts_with(p)) && !name.ends_with("_INIT")
                    // Set with `-D` on a command line, e.g. CMAKE_CXX_STANDARD.
                    || kind == "UNINITIALIZED" && !name.ends_with("_COMPILER") && !name.ends_with("_INIT")
            } else {
                matches!(kind, "BOOL" | "STRING" | "UNINITIALIZED")
            };
            (keep && !name.starts_with('"')).then(|| format!("-D{name}:{kind}={value}"))
        })
        .collect()
}

/// Flags Anvil itself added to `CMAKE_<LANG>_FLAGS` of this build dir, so that they (and only
/// they) can be taken out again.
fn flags_marker(build_dir: &Path) -> PathBuf {
    build_dir.join("CMakeFiles").join("anvil-flags.txt")
}

/// Versions up to 0.1.2 put this in every cache.
const LEGACY_FLAGS: &str = "-Wall -Wextra -fdiagnostics-parseable-fixits";

/// `flags` without what Anvil added: `added` (from the marker) or the 0.1.x defaults.
pub(super) fn strip_anvil_flags(flags: &str, added: Option<&str>) -> String {
    let mut out = flags.to_string();
    if let Some(at) = added.filter(|a| !a.is_empty()).and_then(|a| out.rfind(a)) {
        out.replace_range(at..at + added.unwrap_or("").len(), "");
    }
    if let Some(at) = out.find(LEGACY_FLAGS) {
        let mut end = at + LEGACY_FLAGS.len();
        let mut rest = out[end..].split_whitespace();
        if let (Some(san), Some("-fno-omit-frame-pointer")) = (rest.next(), rest.next()) {
            if san.starts_with("-fsanitize=") {
                end += 1 + san.len() + " -fno-omit-frame-pointer".len();
            }
        }
        out.replace_range(at..end.min(out.len()), "");
    }
    out.trim().to_string()
}

fn sanitizer_flags(sanitizers: &[String]) -> Option<String> {
    (!sanitizers.is_empty()).then(|| format!("-fsanitize={} -fno-omit-frame-pointer", sanitizers.join(",")))
}

/// `(variable, current value, wanted value)` of the cached flags that this call changes:
/// the sanitizers it asks for, minus those an earlier call added. Flags that Anvil did not
/// put there are never touched.
fn cached_flag_changes(build_dir: &Path, sanitizers: &[String]) -> Vec<(&'static str, String, String)> {
    let added = std::fs::read_to_string(flags_marker(build_dir)).ok();
    let mut out = Vec::new();
    let mut legacy_sanitizer = false;
    for name in ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
        let Some(current) = read_cmake_cache_value(build_dir, name) else {
            continue;
        };
        let mut wanted = strip_anvil_flags(&current, added.as_deref());
        legacy_sanitizer |= current.contains(LEGACY_FLAGS) && wanted != current && current.contains("-fsanitize=");
        if let Some(flags) = sanitizer_flags(sanitizers) {
            if !wanted.contains(&flags) {
                wanted = format!("{wanted} {flags}").trim().to_string();
            }
        }
        if wanted != current {
            out.push((name, current, wanted));
        }
    }
    if legacy_sanitizer {
        for name in ["CMAKE_EXE_LINKER_FLAGS", "CMAKE_SHARED_LINKER_FLAGS"] {
            let current = read_cmake_cache_value(build_dir, name).unwrap_or_default();
            if current.starts_with("-fsanitize=") && !current.contains(' ') {
                out.push((name, current, String::new()));
            }
        }
    }
    out
}

/// Names of the visible configure presets of a project.
fn configure_presets(workspace: &Path) -> Vec<String> {
    ["CMakePresets.json", "CMakeUserPresets.json"]
        .iter()
        .filter_map(|f| std::fs::read_to_string(workspace.join(f)).ok())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .flat_map(|v| v["configurePresets"].as_array().cloned().unwrap_or_default())
        .filter(|p| p["hidden"].as_bool() != Some(true))
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect()
}

pub(super) fn is_multi_config(build_dir: &Path) -> bool {
    read_cmake_cache_value(build_dir, "CMAKE_GENERATOR").is_some_and(|g| g == "Ninja Multi-Config")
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
    if !cached_flag_changes(build_path, sanitizers).is_empty() {
        return false;
    }
    if let Some(want_static) = req.static_link {
        let linker_flags = read_cmake_cache_value(build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
        if want_static != has_static_flag(&linker_flags) {
            return false;
        }
    }
    let cached_type = read_cmake_cache_value(build_path, "CMAKE_BUILD_TYPE").unwrap_or_default();
    req.build_type.is_empty() || is_multi_config(build_path) || cached_type.eq_ignore_ascii_case(&req.build_type)
}

const MAX_EXECUTABLES: usize = 30;

/// Programs built in `build_dir`, plus a warning when the list is not complete. Symbolic
/// links are not followed: they can form cycles or leave the build dir.
pub(super) fn built_executables(build_dir: &Path, ctx: &CallContext) -> (Vec<PathBuf>, Option<String>) {
    const MAX_DIRS: usize = 20_000;
    let mut exes = Vec::new();
    let mut stack = vec![build_dir.to_path_buf()];
    let mut dirs = 0usize;
    let mut partial = false;
    while let Some(dir) = stack.pop() {
        dirs += 1;
        if dirs > MAX_DIRS || ctx.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            partial = true;
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if kind.is_dir() {
                if !matches!(&*name_s, "CMakeFiles" | "meson-private" | "meson-info" | "meson-logs")
                    && !name_s.starts_with('.')
                {
                    stack.push(path);
                }
            } else if kind.is_file() && is_executable(&path) {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if matches!(ext, "so" | "a" | "o" | "sh" | "py" | "cmake") || name_s.contains(".so.") {
                    continue;
                }
                exes.push(path);
            }
        }
    }
    exes.sort();
    let found = exes.len();
    exes.truncate(MAX_EXECUTABLES);
    let warning = if partial {
        Some(format!(
            "`executables` is incomplete: stopped looking after {MAX_DIRS} directories"
        ))
    } else if found > MAX_EXECUTABLES {
        Some(format!(
            "`executables` lists {MAX_EXECUTABLES} of {found} programs in {}",
            build_dir.display()
        ))
    } else {
        None
    };
    (exes, warning)
}

/// Warnings CMake prints when it configures. Those about variables this tool passed are not
/// the project's problem.
fn configure_diagnostics(stderr: &str, user_args: &[String]) -> Vec<CompilerDiagnostic> {
    let mut diags = parse_clang_diagnostics(stderr);
    diags.retain_mut(|d| {
        let Some((_, vars)) = d
            .message
            .split_once("Manually-specified variables were not used by the project:")
        else {
            return true;
        };
        let ours = |v: &str| {
            !user_args.iter().any(|a| {
                let name = a.strip_prefix("-D").unwrap_or(a);
                name.strip_prefix(v).is_some_and(|rest| rest.starts_with(['=', ':']))
            })
        };
        let theirs: Vec<String> = vars
            .split_whitespace()
            .filter(|v| !ours(v))
            .map(str::to_string)
            .collect();
        d.message = format!("variables not used by the project: {}", theirs.join(", "));
        !theirs.is_empty()
    });
    diags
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

    if req.output.is_some() {
        warnings.extend(ignored_params(&["output"], "project builds"));
    }

    if !can_skip_cmake_configure(&build_path, req, &sanitizers) {
        did_configure = true;
        let cache_file = build_path.join("CMakeCache.txt");
        let cache_backup = build_path.join("CMakeCache.txt.anvil-old");
        let requested_compiler = req.compiler.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(other) = requested_compiler.filter(|c| !matches!(*c, "gcc" | "g++" | "clang" | "clang++")) {
            return Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)"));
        }
        let extra_has = |prefix: &str| req.extra_args.iter().any(|a| a.starts_with(prefix));
        let uses_preset = extra_has("--preset");
        let had_cache = cache_file.is_file();
        let cached_compilers: Vec<String> = ["CMAKE_C_COMPILER", "CMAKE_CXX_COMPILER"]
            .iter()
            .filter_map(|name| read_cmake_cache_value(&build_path, name))
            .filter(|v| !v.is_empty() && !v.ends_with("-NOTFOUND"))
            .collect();
        let compiler_changed =
            requested_compiler.is_some_and(|comp| cached_compilers.iter().any(|c| !compiler_matches_cache(c, comp)));

        let mut cfg_args: Vec<String> = vec![
            "-S".into(),
            req.workspace.display().to_string(),
            "-B".into(),
            build_path.display().to_string(),
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
        ];
        // An existing tree keeps its generator: a different one is an error in CMake.
        let generator_chosen = uses_preset || extra_has("-G") || std::env::var_os("CMAKE_GENERATOR").is_some();
        if !had_cache && !generator_chosen {
            if ninja.is_some() {
                cfg_args.extend(["-G".into(), "Ninja".into()]);
            } else {
                warnings.push("ninja not found; using CMake default generator".into());
            }
        }
        if compiler_changed {
            // Passing another compiler makes CMake drop the whole cache, user options
            // included, so it is recreated here with them.
            if let Some(gen) = read_cmake_cache_value(&build_path, "CMAKE_GENERATOR").filter(|_| !generator_chosen) {
                cfg_args.extend(["-G".into(), gen]);
            }
            cfg_args.extend(cmake_user_options(&build_path));
            warnings.push(format!(
                "recreated the CMake cache of {} for `{}`; options and flags set there were carried over",
                build_path.display(),
                requested_compiler.unwrap_or_default()
            ));
        }
        if !req.build_type.is_empty() {
            cfg_args.push(format!("-DCMAKE_BUILD_TYPE={}", req.build_type));
        } else if !had_cache && !uses_preset {
            cfg_args.push("-DCMAKE_BUILD_TYPE=Debug".into());
        }

        // Without a request, only a new tree gets a default compiler, and only when nothing
        // else chooses one.
        let env_has = |name: &str| req.env.contains_key(name) || std::env::var_os(name).is_some();
        let compiler_chosen = uses_preset
            || extra_has("--toolchain")
            || extra_has("-DCMAKE_TOOLCHAIN_FILE")
            || env_has("CC")
            || env_has("CXX")
            || env_has("CMAKE_TOOLCHAIN_FILE");
        let (cc_tool, cxx_tool) = match requested_compiler {
            Some(_) if had_cache && !compiler_changed && !cached_compilers.is_empty() => (None, None),
            Some("gcc" | "g++") => (Some(require_tool("gcc")?), find_tool("g++")),
            Some(_) => (Some(require_tool("clang")?), find_tool("clang++")),
            None if had_cache || compiler_chosen => (None, None),
            None => (find_tool("clang"), find_tool("clang++")),
        };
        for (name, tool) in [("CMAKE_C_COMPILER", cc_tool), ("CMAKE_CXX_COMPILER", cxx_tool)] {
            if let Some(tool) = tool.filter(|_| !extra_has(&format!("-D{name}="))) {
                cfg_args.push(format!("-D{name}={}", tool.display()));
            }
        }

        let sanitize = sanitizer_flags(&sanitizers);
        let marker = flags_marker(&build_path);
        if had_cache {
            for (name, current, wanted) in cached_flag_changes(&build_path, &sanitizers) {
                if sanitize.is_none() && current.contains("-fsanitize=") && !wanted.contains("-fsanitize=") {
                    let note = "removed the sanitizer flags an earlier Anvil call added to this build dir";
                    if !warnings.iter().any(|w| w == note) {
                        warnings.push(note.into());
                    }
                }
                cfg_args.push(format!("-D{name}={wanted}"));
            }
        } else if let Some(flags) = &sanitize {
            // `_INIT` leaves CFLAGS and the project's own defaults in place.
            for name in ["CMAKE_C_FLAGS_INIT", "CMAKE_CXX_FLAGS_INIT"] {
                cfg_args.push(format!("-D{name}={flags}"));
            }
        }
        if let Some(flags) = &sanitize {
            // Written first: a configure step that fails may still save the flags.
            let _ = std::fs::create_dir_all(build_path.join("CMakeFiles"));
            let _ = std::fs::write(&marker, flags);
        }

        let linker_flags = read_cmake_cache_value(&build_path, "CMAKE_EXE_LINKER_FLAGS").unwrap_or_default();
        if req.static_link == Some(true) && (sanitize.is_some() || has_sanitizer_flag(&req.extra_args)) {
            warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
        } else if req.static_link == Some(true) && !extra_has("-DCMAKE_EXE_LINKER_FLAGS") {
            if !had_cache {
                cfg_args.push("-DCMAKE_EXE_LINKER_FLAGS_INIT=-static".into());
            } else if !has_static_flag(&linker_flags) {
                let flags = format!("{linker_flags} -static");
                cfg_args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={}", flags.trim()));
            }
        } else if req.static_link == Some(false)
            && has_static_flag(&linker_flags)
            && !extra_has("-DCMAKE_EXE_LINKER_FLAGS")
        {
            let cleaned: Vec<&str> = linker_flags.split_whitespace().filter(|t| *t != "-static").collect();
            cfg_args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={}", cleaned.join(" ")));
        }
        cfg_args.extend(req.extra_args.iter().cloned());

        if !uses_preset {
            let presets = configure_presets(&req.workspace);
            if let Some(first) = presets.first() {
                warnings.push(format!(
                    "this build does not use the project's CMake presets ({}): select one with extra_args [\"--preset={first}\"] and its own build_dir",
                    presets.join(", ")
                ));
            }
        }
        if compiler_changed {
            let _ = std::fs::rename(&cache_file, &cache_backup);
        }

        let mut cfg_cmd = Command::new(&cmake);
        cfg_cmd.args(&cfg_args).current_dir(&req.workspace);
        let cfg_cap = run_cmd(&mut cfg_cmd, req.timeout, "cmake configure", None, &req.env, ctx)?;
        let out = clean_text(&cfg_cap.stdout);
        let err = clean_text(&cfg_cap.stderr);
        diagnostics.extend(configure_diagnostics(&err, &req.extra_args));
        if !cfg_cap.success() {
            if compiler_changed && std::fs::rename(&cache_backup, &cache_file).is_ok() {
                warnings.retain(|w| !w.starts_with("recreated the CMake cache"));
            }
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
        let _ = std::fs::remove_file(&cache_backup);
        match &sanitize {
            None => {
                let _ = std::fs::remove_file(&marker);
            }
            Some(flags) => {
                let applied = flags.split(' ').next().unwrap_or(flags);
                let db = std::fs::read_to_string(build_path.join("compile_commands.json")).unwrap_or_default();
                if !db.is_empty() && !db.contains(applied) {
                    warnings.push(format!(
                        "`sanitizers` had no effect: the project overwrites CMAKE_C_FLAGS/CMAKE_CXX_FLAGS and {applied} did not reach the compiler"
                    ));
                }
            }
        }
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
    }

    let mut build_args = vec!["--build".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        build_args.push("--target".into());
        build_args.push(target.clone());
    }
    if is_multi_config(&build_path) && !req.build_type.is_empty() {
        build_args.extend(["--config".into(), req.build_type.clone()]);
    }
    if read_cmake_cache_value(&build_path, "CMAKE_GENERATOR").as_deref() == Some("Unix Makefiles") {
        build_args.push(format!("-j{}", default_test_threads()));
    }
    let mut build_cmd = Command::new(&cmake);
    build_cmd.args(&build_args).current_dir(&req.workspace);
    let mut cap = run_cmd(
        &mut build_cmd,
        req.timeout,
        "cmake build",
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

#[cfg(test)]
mod cmake_tests {
    use super::*;

    fn project(ws: &Path, cmakelists: &str, source: &str) {
        std::fs::write(ws.join("CMakeLists.txt"), cmakelists).unwrap();
        std::fs::write(ws.join("m.c"), source).unwrap();
    }

    const PLAIN: &str = "cmake_minimum_required(VERSION 3.16)\nproject(p C)\nadd_executable(p m.c)\n";

    #[test]
    fn keeps_flags_the_user_configured() {
        if !have_tools(&["cmake", "gcc", "clang"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        project(ws, PLAIN, "int main(void) { return MEU - 1; }\n");
        let build = ws.join("build");
        let flags = "-fsanitize=address -DMEU=1";
        let configured = Command::new(find_tool("cmake").unwrap())
            .args(["-S", ws.to_str().unwrap(), "-B", build.to_str().unwrap()])
            .args(["-DCMAKE_C_COMPILER=gcc", "-DCMAKE_EXE_LINKER_FLAGS=-fsanitize=address"])
            .arg(format!("-DCMAKE_C_FLAGS={flags}"))
            .output()
            .unwrap();
        assert!(configured.status.success(), "{configured:?}");
        let cached = |name: &str| read_cmake_cache_value(&build, name).unwrap_or_default();

        let mut req = CcBuildRequest::bare(ws);
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(rep.ok && rep.warnings.is_empty(), "{rep:?}");
        assert_eq!(cached("CMAKE_C_FLAGS"), flags);
        // No build type was set, and none is invented.
        assert_eq!(cached("CMAKE_BUILD_TYPE"), "");

        // Another compiler needs a new cache: the flags survive and the caller is told.
        req.compiler = Some("clang".into());
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert!(compiler_matches_cache(&cached("CMAKE_C_COMPILER"), "clang"));
        assert_eq!(cached("CMAKE_C_FLAGS"), flags);
        assert_eq!(cached("CMAKE_EXE_LINKER_FLAGS"), "-fsanitize=address");
        assert!(
            rep.warnings.iter().any(|w| w.starts_with("recreated the CMake cache")),
            "{rep:?}"
        );
    }

    #[test]
    fn removes_only_the_sanitizers_it_added() {
        if !have_tools(&["cmake", "clang"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        project(ws, PLAIN, "int main(void) { return MEU - 1; }\n");
        let mut req = CcBuildRequest::bare(ws);
        req.build_dir = "out".into();
        req.build_dir_explicit = true;
        req.extra_args = vec!["-DCMAKE_C_FLAGS=-DMEU=1".into()];
        let ctx = CallContext::default();
        let flags = || read_cmake_cache_value(&ws.join("out"), "CMAKE_C_FLAGS").unwrap_or_default();
        assert!(run_cc_build(&req, &ctx).unwrap().ok);
        req.extra_args.clear();

        for sanitizer in ["address", "undefined"] {
            req.sanitizers = vec![sanitizer.into()];
            let rep = run_cc_build(&req, &ctx).unwrap();
            assert!(rep.ok && rep.warnings.is_empty(), "{rep:?}");
            assert_eq!(
                flags(),
                format!("-DMEU=1 -fsanitize={sanitizer} -fno-omit-frame-pointer")
            );
        }
        req.sanitizers.clear();
        let rep = run_cc_build(&req, &ctx).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert_eq!(flags(), "-DMEU=1");
        assert!(
            rep.warnings.iter().any(|w| w.contains("removed the sanitizer flags")),
            "{rep:?}"
        );
    }

    #[test]
    fn strips_what_older_versions_left_in_the_cache() {
        assert_eq!(strip_anvil_flags(LEGACY_FLAGS, None), "");
        assert_eq!(
            strip_anvil_flags(
                &format!("-DA=1 {LEGACY_FLAGS} -fsanitize=address -fno-omit-frame-pointer"),
                None
            ),
            "-DA=1"
        );
        assert_eq!(strip_anvil_flags("-Wall -Wextra -DA=1", None), "-Wall -Wextra -DA=1");
        assert_eq!(
            strip_anvil_flags(
                "-fsanitize=address -DMEU=1",
                Some("-fsanitize=thread -fno-omit-frame-pointer")
            ),
            "-fsanitize=address -DMEU=1"
        );
    }

    #[test]
    fn builds_projects_as_cmake_itself_would() {
        if !have_tools(&["cmake", "clang"]) {
            return;
        }
        // -Werror plus a warning the project never enabled.
        let tmp = tempfile::tempdir().unwrap();
        project(
            tmp.path(),
            &PLAIN.replace(
                "add_executable",
                "add_compile_options(-Werror)\nmessage(WARNING \"legacy mode\")\nadd_executable",
            ),
            "int main(void) { int unused = 1; return 0; }\n",
        );
        std::fs::write(
            tmp.path().join("CMakePresets.json"),
            r#"{"version": 3, "configurePresets": [{"name": "base", "hidden": true}, {"name": "dev"}]}"#,
        )
        .unwrap();
        let rep = run_cc_build(&CcBuildRequest::bare(tmp.path()), &CallContext::default()).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert!(rep.diagnostics.iter().any(|d| d.message == "legacy mode"), "{rep:?}");
        assert!(rep.warnings.iter().any(|w| w.contains("presets (dev)")), "{rep:?}");
        let cache = std::fs::read_to_string(tmp.path().join("build/CMakeCache.txt")).unwrap();
        assert!(
            !cache.contains("-Wextra") && !cache.contains("CMAKE_POLICY_VERSION_MINIMUM"),
            "{cache}"
        );
    }

    #[test]
    fn executable_search_survives_symlink_cycles() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["bin", "bin/sub"] {
            std::fs::create_dir(tmp.path().join(dir)).unwrap();
        }
        for i in 0..40 {
            let exe = tmp.path().join(format!("bin/sub/app{i:02}"));
            std::fs::write(&exe, "").unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for link in ["l1", "l2", "bin/l3"] {
            std::os::unix::fs::symlink(tmp.path(), tmp.path().join(link)).unwrap();
        }
        let (found, warning) = built_executables(tmp.path(), &CallContext::default());
        assert_eq!(found.len(), MAX_EXECUTABLES);
        assert!(warning.unwrap().contains("30 of 40"));
    }
}
