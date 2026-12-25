//! `cc_build`: request, build-system detection and direct compiler/NASM builds.

use super::*;

#[derive(Debug, Clone)]
pub struct CcBuildRequest {
    pub workspace: PathBuf,
    pub files: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub build_dir: String,
    pub build_dir_explicit: bool,
    pub build_type: String,
    pub target: Option<String>,
    pub compiler: Option<String>,
    pub sanitizers: Vec<String>,
    pub build_system: Option<String>,
    pub static_link: Option<bool>,
    pub reconfigure: bool,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

pub(super) fn is_cpp_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "ixx" | "cppm")
    )
}

pub(super) fn is_nasm_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("asm" | "nasm")
    )
}

pub(super) fn has_sanitizer_flag(extra_args: &[String]) -> bool {
    extra_args.iter().any(|a| a.contains("-fsanitize"))
}

pub(super) fn normalize_sanitizers(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split(',') {
            let norm = match part.trim().to_ascii_lowercase().as_str() {
                "" => continue,
                "address" | "asan" => "address",
                "undefined" | "ubsan" => "undefined",
                "leak" | "lsan" => "leak",
                "thread" | "tsan" => "thread",
                "memory" | "msan" => "memory",
                other => {
                    return Err(format!(
                        "unsupported sanitizer `{other}` (use address, undefined, leak, thread, or memory)"
                    ))
                }
            };
            let s = norm.to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    let has = |k: &str| out.iter().any(|s| s == k);
    if has("thread") && (has("address") || has("leak") || has("memory")) {
        return Err("`thread` sanitizer cannot be combined with `address`, `leak`, or `memory` on Linux".into());
    }
    if has("address") && has("memory") {
        return Err("`address` and `memory` sanitizers cannot be combined".into());
    }
    Ok(out)
}

pub(super) fn resolve_cc_compiler(requested: Option<&str>, is_cpp: bool) -> Result<(PathBuf, bool), String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some("clang") | Some("clang++") => {
            let name = if is_cpp { "clang++" } else { "clang" };
            Ok((require_tool(name)?, true))
        }
        Some("gcc") | Some("g++") => {
            let name = if is_cpp { "g++" } else { "gcc" };
            Ok((require_tool(name)?, false))
        }
        Some(other) => Err(format!("unsupported compiler `{other}` (use `clang` or `gcc`)")),
        None => {
            if is_cpp {
                if let Some(p) = find_tool("clang++") {
                    Ok((p, true))
                } else if let Some(p) = find_tool("g++") {
                    Ok((p, false))
                } else {
                    Err("neither `clang++` nor `g++` found on PATH".into())
                }
            } else if let Some(p) = find_tool("clang") {
                Ok((p, true))
            } else if let Some(p) = find_tool("gcc") {
                Ok((p, false))
            } else {
                Err("neither `clang` nor `gcc` found on PATH".into())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BuildSystem {
    CMake,
    Meson,
    Make,
}

pub(super) fn detect_build_system(workspace: &Path, requested: Option<&str>) -> Result<BuildSystem, String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("auto") => {
            if workspace.join("CMakeLists.txt").is_file() {
                Ok(BuildSystem::CMake)
            } else if workspace.join("meson.build").is_file() {
                Ok(BuildSystem::Meson)
            } else if has_makefile(workspace) {
                Ok(BuildSystem::Make)
            } else {
                Err(format!(
                    "no CMakeLists.txt, meson.build, or Makefile in {} (pass `files: [...]` to compile source files directly)",
                    workspace.display()
                ))
            }
        }
        Some("cmake") => Ok(BuildSystem::CMake),
        Some("meson") => Ok(BuildSystem::Meson),
        Some("make") => Ok(BuildSystem::Make),
        Some(other) => Err(format!(
            "unsupported build_system `{other}` (use `auto`, `cmake`, `meson`, or `make`)"
        )),
    }
}

pub(super) fn has_makefile(workspace: &Path) -> bool {
    ["GNUmakefile", "Makefile", "makefile"]
        .iter()
        .any(|name| workspace.join(name).is_file())
}

pub(super) fn effective_build_dir(req: &CcBuildRequest, sanitizers: &[String]) -> PathBuf {
    let dir_name = if !req.build_dir_explicit && !sanitizers.is_empty() && req.build_dir == "build" {
        "build-san"
    } else {
        req.build_dir.as_str()
    };
    if Path::new(dir_name).is_absolute() {
        PathBuf::from(dir_name)
    } else {
        req.workspace.join(dir_name)
    }
}

pub(super) fn is_non_linking_mode(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|a| matches!(a.as_str(), "-c" | "-S" | "-E" | "-fsyntax-only" | "-M" | "-MM"))
}

pub(super) fn wants_default_debug_info(extra_args: &[String]) -> bool {
    !extra_args.iter().any(|a| a == "-g0" || a.starts_with("-g"))
}

pub(super) fn extra_args_output(extra_args: &[String]) -> Option<PathBuf> {
    let mut it = extra_args.iter();
    while let Some(arg) = it.next() {
        if arg == "-o" {
            return it.next().map(PathBuf::from);
        }
        if let Some(rest) = arg.strip_prefix("-o") {
            if !rest.is_empty() {
                return Some(PathBuf::from(rest));
            }
        }
    }
    None
}

pub fn run_cc_build(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    if !req.files.is_empty() {
        return compile_cc_files(req, ctx);
    }
    match detect_build_system(&req.workspace, req.build_system.as_deref())? {
        BuildSystem::CMake => build_cmake_project(req, ctx),
        BuildSystem::Meson => build_meson_project(req, ctx),
        BuildSystem::Make => build_make_project(req, ctx),
    }
}

pub(super) fn nasm_defines_entry(path: &Path, symbol: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let label = format!("{symbol}:");
    text.lines().any(|l| {
        let code = l.split(';').next().unwrap_or("").trim();
        code == label
            || code.starts_with(&format!("{label} "))
            || code.starts_with(&format!("{label}\t"))
            || (code.starts_with("global ") && code.split_whitespace().any(|w| w == symbol))
    })
}

pub(super) fn compile_nasm_files(
    req: &CcBuildRequest,
    nasm_files: &[PathBuf],
    cc_files: &[PathBuf],
    sanitizers: &[String],
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let nasm = require_tool("nasm")?;
    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let compile_only = is_non_linking_mode(&req.extra_args);
    let _obj_tmp = if compile_only {
        None
    } else {
        Some(tempfile::tempdir().map_err(|e| format!("failed to create temp dir for objects: {e}"))?)
    };

    let started = Instant::now();
    let mut obj_paths = Vec::with_capacity(nasm_files.len());
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let mut last_cmd = Vec::new();
    let mut all_cmds: Vec<Vec<String>> = Vec::with_capacity(nasm_files.len() + 1);

    for (idx, asm) in nasm_files.iter().enumerate() {
        let obj = if let Some(tmp) = &_obj_tmp {
            let stem = asm.file_stem().and_then(|s| s.to_str()).unwrap_or("asm");
            tmp.path().join(format!("{stem}_{idx}.o"))
        } else if nasm_files.len() == 1 && cc_files.is_empty() {
            if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
                if p.is_absolute() {
                    p
                } else {
                    req.workspace.join(p)
                }
            } else {
                asm.with_extension("o")
            }
        } else {
            asm.with_extension("o")
        };

        let mut nasm_args = vec!["-f".into(), "elf64".into(), "-g".into(), "-F".into(), "dwarf".into()];
        // Forward preprocessor/include flags (`-I`, `-D`) to NASM so `%include` and macros work.
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                nasm_args.push(arg.clone());
                if let Some(val) = extra_it.next() {
                    nasm_args.push(val.clone());
                }
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                nasm_args.push(arg.clone());
            }
        }
        nasm_args.extend([asm.display().to_string(), "-o".into(), obj.display().to_string()]);
        last_cmd = full_command(&nasm, &nasm_args);
        all_cmds.push(last_cmd.clone());
        let mut cmd = Command::new(&nasm);
        cmd.args(&nasm_args).current_dir(&req.workspace);
        let cap = run_cmd(&mut cmd, req.timeout, "nasm", None, &req.env, ctx)?;
        let out = clean_text(&cap.stdout);
        let err = clean_text(&cap.stderr);
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
        diagnostics.extend(parse_clang_diagnostics(&err));
        if !cap.success() {
            absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
            return Ok(finish_report(
                ctx,
                RunParts {
                    tool: "nasm".into(),
                    action: "nasm assemble".into(),
                    command: last_cmd,
                    cwd: req.workspace.clone(),
                    cap,
                    stdout: combined_stdout,
                    stderr: combined_stderr,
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
            ));
        }
        obj_paths.push(obj);
    }

    if compile_only && cc_files.is_empty() {
        let mut fake_cmd = Command::new("true");
        let mut cap = run_cmd(
            &mut fake_cmd,
            Duration::from_secs(5),
            "nasm",
            None,
            &BTreeMap::new(),
            ctx,
        )?;
        cap.elapsed = started.elapsed();
        absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
        let output = (obj_paths.len() == 1).then(|| obj_paths[0].clone());
        return Ok(finish_report(
            ctx,
            RunParts {
                tool: "nasm".into(),
                action: "nasm assemble".into(),
                command: last_cmd,
                cwd: req.workspace.clone(),
                cap,
                stdout: combined_stdout,
                stderr: combined_stderr,
                diagnostics,
                tests: None,
                strace: None,
                output,
                executables: if obj_paths.len() > 1 { obj_paths } else { Vec::new() },
                compile_commands: None,
                warnings: Vec::new(),
                keep_program_output: false,
                ok_override: None,
                issue_override: None,
                refresh_clangd: false,
            },
        ));
    }

    let first = &req.files[0];
    let stem = first.file_stem().and_then(|s| s.to_str()).unwrap_or("a.out");
    let out_path = if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
        if p.is_absolute() {
            p
        } else {
            req.workspace.join(p)
        }
    } else {
        first.parent().unwrap_or(&req.workspace).join(stem)
    };

    let standalone_start = cc_files.is_empty()
        && nasm_files.iter().any(|f| nasm_defines_entry(f, "_start"))
        && !nasm_files.iter().any(|f| nasm_defines_entry(f, "main"));

    let (linker, mut link_args, tool_name) = if standalone_start {
        let ld = find_tool("ld")
            .or_else(|| find_tool("ld.lld"))
            .ok_or_else(|| "neither `ld` nor `ld.lld` found on PATH for standalone NASM link".to_string())?;
        let mut args: Vec<String> = obj_paths.iter().map(|p| p.display().to_string()).collect();
        // Do not forward NASM preprocessor flags (`-I`, `-D`) to `ld` (`-I` means dynamic-linker in ld).
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                let _ = extra_it.next();
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                continue;
            } else {
                args.push(arg.clone());
            }
        }
        if extra_out.is_none() {
            args.push("-o".into());
            args.push(out_path.display().to_string());
        }
        let name = ld.file_name().and_then(|s| s.to_str()).unwrap_or("ld").to_string();
        (ld, args, name)
    } else {
        let is_cpp = cc_files.iter().any(|f| is_cpp_source(f));
        let (cc, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;
        let mut args: Vec<String> = Vec::new();
        if is_clang {
            args.push("-fdiagnostics-parseable-fixits".into());
            args.push("-fno-color-diagnostics".into());
        }
        if wants_default_debug_info(&req.extra_args) {
            args.push("-g".into());
        }
        if !sanitizers.is_empty() {
            args.push(format!("-fsanitize={}", sanitizers.join(",")));
            args.push("-fno-omit-frame-pointer".into());
        }
        if !req
            .extra_args
            .iter()
            .any(|a| matches!(a.as_str(), "-pie" | "-no-pie" | "-shared"))
        {
            args.push("-no-pie".into());
        }
        for f in cc_files {
            args.push(f.display().to_string());
        }
        for obj in &obj_paths {
            args.push(obj.display().to_string());
        }
        args.extend(req.extra_args.iter().cloned());
        if extra_out.is_none() {
            args.push("-o".into());
            args.push(out_path.display().to_string());
        }
        let name = cc.file_name().and_then(|s| s.to_str()).unwrap_or("cc").to_string();
        (cc, args, name)
    };

    let mut link_cmd = Command::new(&linker);
    link_cmd.args(&link_args).current_dir(&req.workspace);
    let mut cap = run_cmd(
        &mut link_cmd,
        req.timeout,
        &format!("nasm+{tool_name}"),
        None,
        &req.env,
        ctx,
    )?;
    cap.elapsed = started.elapsed();
    let out = clean_text(&cap.stdout);
    let err = clean_text(&cap.stderr);
    combined_stdout.push_str(&out);
    combined_stderr.push_str(&err);
    diagnostics.extend(parse_clang_diagnostics(&err));
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
    let output = if cap.success() && out_path.is_file() {
        Some(out_path)
    } else {
        None
    };

    link_args.insert(0, linker.display().to_string());
    all_cmds.push(link_args.clone());
    let mut report = finish_report(
        ctx,
        RunParts {
            tool: format!("nasm+{tool_name}"),
            action: "nasm build".into(),
            command: link_args,
            cwd: req.workspace.clone(),
            cap,
            stdout: combined_stdout,
            stderr: combined_stderr,
            diagnostics,
            tests: None,
            strace: None,
            output,
            executables: Vec::new(),
            compile_commands: None,
            warnings: Vec::new(),
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    );
    if ctx.verbose && all_cmds.len() > 1 {
        report.commands = all_cmds;
    }
    Ok(report)
}

pub(super) fn compile_cc_files(req: &CcBuildRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    for f in &req.files {
        if !f.is_file() {
            return Err(format!("source file does not exist: {}", f.display()));
        }
    }
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let (nasm_files, cc_files): (Vec<PathBuf>, Vec<PathBuf>) =
        req.files.iter().cloned().partition(|f| is_nasm_source(f));
    if !nasm_files.is_empty() {
        return compile_nasm_files(req, &nasm_files, &cc_files, &sanitizers, ctx);
    }

    let is_cpp = req.files.iter().any(|f| is_cpp_source(f));
    let (compiler, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;

    let mut args: Vec<String> = Vec::new();
    if is_clang {
        args.push("-fdiagnostics-parseable-fixits".into());
        args.push("-fno-color-diagnostics".into());
    }
    if !req.extra_args.iter().any(|a| a == "-Wall" || a == "-w") {
        args.push("-Wall".into());
    }
    if !req.extra_args.iter().any(|a| a == "-Wextra" || a == "-w") {
        args.push("-Wextra".into());
    }
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !sanitizers.is_empty() {
        if !has_sanitizer_flag(&req.extra_args) {
            args.push(format!("-fsanitize={}", sanitizers.join(",")));
        }
        if !req.extra_args.iter().any(|a| a == "-fno-omit-frame-pointer") {
            args.push("-fno-omit-frame-pointer".into());
        }
    }

    let has_any_san = !sanitizers.is_empty() || has_sanitizer_flag(&req.extra_args);
    let mut warnings = Vec::new();
    if req.static_link == Some(true) {
        if has_any_san {
            warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
        } else if !req.extra_args.iter().any(|a| a == "-static") {
            args.push("-static".into());
        }
    }

    for f in &req.files {
        args.push(f.display().to_string());
    }
    args.extend(req.extra_args.iter().cloned());

    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let non_linking = is_non_linking_mode(&req.extra_args);
    let out_path = if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
        Some(if p.is_absolute() { p } else { req.workspace.join(p) })
    } else if non_linking {
        // Respect compiler default output(s) for `-c`, `-S`, `-E`, `-fsyntax-only`
        // (avoids `cannot specify -o when generating multiple output files`).
        None
    } else {
        let first = &req.files[0];
        let stem = first.file_stem().and_then(|s| s.to_str()).unwrap_or("a.out");
        Some(first.parent().unwrap_or(&req.workspace).join(stem))
    };
    if extra_out.is_none() {
        if let Some(p) = &out_path {
            args.push("-o".into());
            args.push(p.display().to_string());
        }
    }

    let mut cmd = Command::new(&compiler);
    cmd.args(&args).current_dir(&req.workspace);
    let tool_name = compiler
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cc")
        .to_string();
    let cap = run_cmd(&mut cmd, req.timeout, &tool_name, None, &req.env, ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut diagnostics = parse_clang_diagnostics(&stderr);
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);

    let output = if cap.success() {
        out_path.filter(|p| p.is_file())
    } else {
        None
    };

    Ok(finish_report(
        ctx,
        RunParts {
            tool: tool_name.clone(),
            action: format!("{tool_name} build"),
            command: full_command(&compiler, &args),
            cwd: req.workspace.clone(),
            cap,
            stdout,
            stderr,
            diagnostics,
            tests: None,
            strace: None,
            output,
            executables: Vec::new(),
            compile_commands: None,
            warnings,
            keep_program_output: false,
            ok_override: None,
            issue_override: None,
            refresh_clangd: false,
        },
    ))
}
