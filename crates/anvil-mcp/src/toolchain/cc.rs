//! `cc_build`: request, build-system detection and direct compiler/NASM builds.

use super::*;

#[derive(Debug, Clone)]
pub struct CcBuildRequest {
    pub workspace: PathBuf,
    pub files: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub build_dir: String,
    pub build_dir_explicit: bool,
    /// Empty when the caller did not ask for one: an existing configuration keeps its own.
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
    let extra_out = requested_output(req)?;
    // A `-o` in `extra_args` reaches the linker with the rest of them; `output` has to be added.
    let own_output = extra_args_output(&req.extra_args).is_some();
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
    let mut warnings = ignored_with_files(req);
    let mut unused = Vec::new();
    if cc_files.is_empty() {
        let given = [
            ("sanitizers", !sanitizers.is_empty()),
            ("build_type", !req.build_type.is_empty()),
        ];
        unused.extend(given.iter().filter(|(_, g)| *g).map(|(n, _)| *n));
    }
    warnings.extend(ignored_params(&unused, "NASM builds"));
    if req.static_link == Some(true) {
        warnings.extend(ignored_params(
            &["static_link"],
            "NASM builds; pass `-static` in `extra_args`",
        ));
    }

    for (idx, asm) in nasm_files.iter().enumerate() {
        let obj = if let Some(tmp) = &_obj_tmp {
            let stem = asm.file_stem().and_then(|s| s.to_str()).unwrap_or("asm");
            tmp.path().join(format!("{stem}_{idx}.o"))
        } else if nasm_files.len() == 1 && cc_files.is_empty() {
            extra_out.clone().unwrap_or_else(|| asm.with_extension("o"))
        } else {
            asm.with_extension("o")
        };
        check_output(&obj, &req.files)?;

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
                    warnings,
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
                warnings,
                keep_program_output: false,
                ok_override: None,
                issue_override: None,
                refresh_clangd: false,
            },
        ));
    }

    let out_path = link_output(req)?;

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
        if !own_output {
            args.push("-o".into());
            args.push(out_path.display().to_string());
        }
        let name = ld.file_name().and_then(|s| s.to_str()).unwrap_or("ld").to_string();
        (ld, args, name)
    } else {
        let is_cpp = cc_files.iter().any(|f| is_cpp_source(f));
        let (cc, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;
        let mut args = direct_flags(req, is_clang, sanitizers);
        if !req
            .extra_args
            .iter()
            .any(|a| matches!(a.as_str(), "-pie" | "-no-pie" | "-shared"))
        {
            args.push("-no-pie".into());
        }
        let mut sources: Vec<PathBuf> = cc_files.to_vec();
        if let (true, Some(tmp)) = (mixes_c_and_cpp(cc_files, &req.extra_args), &_obj_tmp) {
            // A C++ driver would compile the C files as C++.
            let built = compile_objects(req, cc_files, sanitizers, tmp.path(), ctx)?;
            all_cmds.extend(built.commands);
            if !built.cap.success() {
                return Ok(finish_report(
                    ctx,
                    direct_parts(req, "cc build", built.command, built.cap, warnings, None),
                ));
            }
            combined_stderr.push_str(&clean_text(&built.cap.stderr));
            diagnostics.extend(parse_clang_diagnostics(&clean_text(&built.cap.stderr)));
            sources = built.objects;
        }
        for f in &sources {
            args.push(f.display().to_string());
        }
        for obj in &obj_paths {
            args.push(obj.display().to_string());
        }
        if mixes_c_and_cpp(cc_files, &req.extra_args) {
            args.extend(args_for_language(&req.extra_args, true));
        } else {
            args.extend(req.extra_args.iter().cloned());
        }
        if !own_output {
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
        if cap.success() {
            warnings.push(format!(
                "the linker reported success but did not write {}",
                out_path.display()
            ));
        }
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
            warnings,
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

/// Where `extra_args`/`output` send the result, made absolute.
fn requested_output(req: &CcBuildRequest) -> Result<Option<PathBuf>, String> {
    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    Ok(req.output.clone().or(extra_out).map(|p| req.workspace.join(p)))
}

/// Path of the linked program, after making sure nothing of the user's is in the way.
fn link_output(req: &CcBuildRequest) -> Result<PathBuf, String> {
    let out = requested_output(req)?.unwrap_or_else(|| {
        let first = &req.files[0];
        let stem = first.file_stem().and_then(|s| s.to_str()).unwrap_or("a.out");
        first.parent().unwrap_or(&req.workspace).join(stem)
    });
    check_output(&out, &req.files)?;
    Ok(out)
}

/// Refuse to replace a file that a compiler did not write (a script next to `run.c`, a source).
fn check_output(path: &Path, inputs: &[PathBuf]) -> Result<(), String> {
    if path.is_dir() {
        return Err(format!(
            "output path {} is a directory: pass a different `output`",
            path.display()
        ));
    }
    if !path.is_file() {
        return Ok(());
    }
    let mut magic = [0u8; 4];
    let read = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut magic))
        .map_err(|e| format!("cannot inspect existing output {}: {e}", path.display()))?;
    // Precompiled headers and modules, and the text outputs of `-S`/`-E`/`-M`.
    let by_name = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("gch" | "pch" | "pcm" | "gcm" | "s" | "ll" | "i" | "ii" | "d")
    );
    // ELF, LLVM bitcode, WebAssembly and PE, for cross builds.
    let compiled = [b"\x7fELF".as_slice(), b"BC\xC0\xDE", b"\0asm", b"MZ"]
        .iter()
        .any(|m| magic.starts_with(m));
    if !inputs.iter().any(|i| i == path) && (read == 0 || compiled || by_name) {
        return Ok(());
    }
    Err(format!(
        "refusing to overwrite {}: it exists and is not a compiled binary (pass a different `output`)",
        path.display()
    ))
}

/// Environment for project builds: GCC adds machine-readable fix-its when asked this way,
/// which leaves the project's flags and cache alone (Clang only takes them as a flag).
pub(super) fn project_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = env.clone();
    env.entry("GCC_EXTRA_DIAGNOSTIC_OUTPUT".into())
        .or_insert_with(|| "fixits-v1".into());
    env
}

/// `warnings` entry for parameters that were given but do nothing in this kind of build.
pub(super) fn ignored_params(names: &[&str], context: &str) -> Option<String> {
    let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    (!names.is_empty()).then(|| format!("{} had no effect: not used by {context}", names.join(", ")))
}

fn ignored_with_files(req: &CcBuildRequest) -> Vec<String> {
    let given = [
        ("target", req.target.is_some()),
        ("build_dir", req.build_dir_explicit),
        ("reconfigure", req.reconfigure),
        (
            "build_system",
            req.build_system.as_deref().is_some_and(|b| !matches!(b, "" | "auto")),
        ),
    ];
    let names: Vec<&str> = given.iter().filter(|(_, g)| *g).map(|(n, _)| *n).collect();
    ignored_params(&names, "direct builds of `files`").into_iter().collect()
}

/// Compiler flags for a `build_type` in a direct build.
fn build_type_flags(build_type: &str) -> Option<&'static [&'static str]> {
    match build_type.trim().to_ascii_lowercase().as_str() {
        "" | "debug" => Some(&[]),
        "release" => Some(&["-O3", "-DNDEBUG"]),
        "relwithdebinfo" => Some(&["-O2", "-DNDEBUG"]),
        "minsizerel" => Some(&["-Os", "-DNDEBUG"]),
        _ => None,
    }
}

/// Flags added to every direct build, before the sources and `extra_args`.
fn direct_flags(req: &CcBuildRequest, is_clang: bool, sanitizers: &[String]) -> Vec<String> {
    let has = |flags: &[&str]| req.extra_args.iter().any(|a| flags.contains(&a.as_str()));
    let mut args: Vec<String> = vec!["-fdiagnostics-parseable-fixits".into()];
    if is_clang {
        args.push("-fno-color-diagnostics".into());
        // The default stops at 19 errors, which would pass for the total.
        if !req.extra_args.iter().any(|a| a.starts_with("-ferror-limit")) {
            args.push("-ferror-limit=1000".into());
        }
    }
    if !has(&["-Wall", "-w"]) {
        args.push("-Wall".into());
    }
    if !has(&["-Wextra", "-w"]) {
        args.push("-Wextra".into());
    }
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !req.extra_args.iter().any(|a| a.starts_with("-O")) {
        let flags = build_type_flags(&req.build_type).unwrap_or(&[]);
        args.extend(flags.iter().map(|f| f.to_string()));
    }
    if !sanitizers.is_empty() {
        if !has_sanitizer_flag(&req.extra_args) {
            args.push(format!("-fsanitize={}", sanitizers.join(",")));
        }
        if !has(&["-fno-omit-frame-pointer"]) {
            args.push("-fno-omit-frame-pointer".into());
        }
    }
    args
}

fn is_c_source(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "c")
}

/// C and C++ sources in one call need a compiler each (unless the caller sets the language).
pub(super) fn mixes_c_and_cpp(files: &[PathBuf], extra_args: &[String]) -> bool {
    files.iter().any(|f| is_c_source(f))
        && files.iter().any(|f| is_cpp_source(f))
        && !extra_args.iter().any(|a| a.starts_with("-x"))
}

/// `extra_args` that apply to one language: `-std=` of the other one is left out.
pub(super) fn args_for_language(extra_args: &[String], is_cpp: bool) -> Vec<String> {
    extra_args
        .iter()
        .filter(|a| !a.starts_with("-std=") || a.contains("++") == is_cpp)
        .cloned()
        .collect()
}

/// Drop linker inputs and options, which mean nothing when compiling to an object.
fn without_link_args(extra_args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = extra_args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" | "-l" | "-L" | "-Xlinker" | "-T" | "-u" | "-z" => {
                it.next();
            }
            "-I" | "-D" | "-U" | "-include" | "-imacros" | "-isystem" | "-iquote" | "-idirafter" | "-isysroot"
            | "-target" | "-Xclang" | "-Xpreprocessor" | "-mllvm" | "--param" | "-MF" | "-MT" | "-MQ" => {
                out.push(a.clone());
                out.extend(it.next().cloned());
            }
            "-shared" | "-rdynamic" | "-pie" | "-no-pie" | "-s" => {}
            _ if a.starts_with("-l")
                || a.starts_with("-L")
                || a.starts_with("-Wl,")
                || a.starts_with("-o")
                || a.starts_with("-static")
                || a.starts_with("-fuse-ld")
                || !a.starts_with('-') => {}
            _ => out.push(a.clone()),
        }
    }
    out
}

struct Objects {
    objects: Vec<PathBuf>,
    commands: Vec<Vec<String>>,
    /// First command that failed, else the last one.
    command: Vec<String>,
    cap: Captured,
}

/// Compile each file to an object in `dir`, in parallel, C with the C compiler and C++ with
/// the C++ one. Every file is tried, so the errors of all of them are reported.
fn compile_objects(
    req: &CcBuildRequest,
    files: &[PathBuf],
    sanitizers: &[String],
    dir: &Path,
    ctx: &CallContext,
) -> Result<Objects, String> {
    let extra = without_link_args(&req.extra_args);
    let mut jobs = Vec::with_capacity(files.len());
    let mut objects = Vec::with_capacity(files.len());
    for (i, f) in files.iter().enumerate() {
        // Objects and libraries go straight to the linker.
        if !is_c_source(f) && !is_cpp_source(f) {
            objects.push(f.clone());
            continue;
        }
        let is_cpp = is_cpp_source(f);
        let (compiler, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;
        let stem = f.file_stem().and_then(|s| s.to_str()).unwrap_or("obj");
        let obj = dir.join(format!("{stem}_{i}.o"));
        let mut args = direct_flags(req, is_clang, sanitizers);
        args.extend(["-c".into(), f.display().to_string()]);
        args.extend(args_for_language(&extra, is_cpp));
        args.extend(["-o".into(), obj.display().to_string()]);
        objects.push(obj);
        jobs.push((compiler, args));
    }
    let caps = run_parallel(&jobs, req, ctx)?;
    let commands: Vec<Vec<String>> = jobs.iter().map(|(c, a)| full_command(c, a)).collect();
    let shown = caps.iter().position(|c| !c.success()).unwrap_or(jobs.len() - 1);
    Ok(Objects {
        objects,
        command: commands[shown].clone(),
        commands,
        cap: merge_captures(caps),
    })
}

/// Run independent compiler commands at the same time; results keep the order of `jobs`.
fn run_parallel(
    jobs: &[(PathBuf, Vec<String>)],
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<Vec<Captured>, String> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = default_test_threads().min(jobs.len());
    let mut done: Vec<(usize, Result<Captured, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((program, args)) = jobs.get(i) else {
                            return mine;
                        };
                        let mut cmd = Command::new(program);
                        cmd.args(args).current_dir(&req.workspace);
                        mine.push((i, run_cmd(&mut cmd, req.timeout, "compile", None, &req.env, ctx)));
                    }
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, cap)| cap).collect()
}

/// One result out of several commands: it failed if any did, and holds the output of all.
pub(super) fn merge_captures(caps: Vec<Captured>) -> Captured {
    let mut it = caps.into_iter();
    let mut all = it.next().expect("at least one command");
    for cap in it {
        for (to, from) in [(&mut all.stdout, &cap.stdout), (&mut all.stderr, &cap.stderr)] {
            if !to.is_empty() && !to.ends_with('\n') {
                to.push('\n');
            }
            to.push_str(from);
        }
        all.elapsed = all.elapsed.max(cap.elapsed);
        all.cancelled |= cap.cancelled;
        all.interrupted |= cap.interrupted;
        all.binary |= cap.binary;
        all.stdout_omitted += cap.stdout_omitted;
        all.stderr_omitted += cap.stderr_omitted;
        all.survivors += cap.survivors;
        all.leftover.extend(cap.leftover);
        if all.success() {
            all.status = cap.status;
        }
    }
    all
}

/// Report of a direct compiler run.
fn direct_parts(
    req: &CcBuildRequest,
    action: &str,
    command: Vec<String>,
    cap: Captured,
    warnings: Vec<String>,
    output: Option<PathBuf>,
) -> RunParts {
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut diagnostics = parse_clang_diagnostics(&stderr);
    absolutize_diagnostics(&mut diagnostics, &[req.workspace.as_path()]);
    RunParts {
        tool: action.trim_end_matches(" build").to_string(),
        action: action.to_string(),
        command,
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
    }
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

    let mut warnings = ignored_with_files(req);
    if build_type_flags(&req.build_type).is_none() {
        warnings.push(format!(
            "unknown `build_type` `{}` had no effect (use Debug, Release, RelWithDebInfo or MinSizeRel)",
            req.build_type
        ));
    }
    let non_linking = is_non_linking_mode(&req.extra_args);
    let extra_out = extra_args_output(&req.extra_args);
    let out_path = if non_linking {
        // Without `output`, respect the compiler defaults for `-c`, `-S`, `-E`, `-fsyntax-only`
        // (avoids `cannot specify -o when generating multiple output files`).
        let out = requested_output(req)?;
        if let Some(p) = &out {
            check_output(p, &req.files)?;
        }
        out
    } else {
        Some(link_output(req)?)
    };
    let mut link_args: Vec<String> = Vec::new();
    if req.static_link == Some(true) {
        if !sanitizers.is_empty() || has_sanitizer_flag(&req.extra_args) {
            warnings.push("ignored `static_link: true` because sanitizers require dynamic linking on Linux".into());
        } else if !req.extra_args.iter().any(|a| a == "-static") {
            link_args.push("-static".into());
        }
    }
    if extra_out.is_none() {
        if let Some(p) = &out_path {
            link_args.extend(["-o".into(), p.display().to_string()]);
        }
    }

    let is_cpp = req.files.iter().any(|f| is_cpp_source(f));
    let (compiler, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), is_cpp)?;
    let tool_name = compiler
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cc")
        .to_string();
    let action = format!("{tool_name} build");
    let mut args = direct_flags(req, is_clang, &sanitizers);

    if mixes_c_and_cpp(&req.files, &req.extra_args) {
        if non_linking {
            if out_path.is_some() {
                return Err("one `output` cannot hold several files compiled without linking: omit it".into());
            }
            let mut jobs = Vec::new();
            for cpp in [false, true] {
                let (compiler, is_clang) = resolve_cc_compiler(req.compiler.as_deref(), cpp)?;
                let mut args = direct_flags(req, is_clang, &sanitizers);
                let own = req.files.iter().filter(|f| is_c_source(f) != cpp);
                args.extend(own.map(|f| f.display().to_string()));
                args.extend(args_for_language(&req.extra_args, cpp));
                jobs.push((compiler, args));
            }
            let caps = run_parallel(&jobs, req, ctx)?;
            let shown = caps.iter().position(|c| !c.success()).unwrap_or(1);
            let command = full_command(&jobs[shown].0, &jobs[shown].1);
            return Ok(finish_report(
                ctx,
                direct_parts(req, &action, command, merge_captures(caps), warnings, None),
            ));
        }
        let tmp = tempfile::tempdir().map_err(|e| format!("failed to create temp dir for objects: {e}"))?;
        let started = Instant::now();
        let mut built = compile_objects(req, &req.files, &sanitizers, tmp.path(), ctx)?;
        if !built.cap.success() {
            return Ok(finish_report(
                ctx,
                direct_parts(req, &action, built.command, built.cap, warnings, None),
            ));
        }
        args.extend(built.objects.iter().map(|o| o.display().to_string()));
        args.extend(args_for_language(&req.extra_args, true));
        args.extend(link_args);
        let command = full_command(&compiler, &args);
        let mut cmd = Command::new(&compiler);
        cmd.args(&args).current_dir(&req.workspace);
        let link = run_cmd(&mut cmd, req.timeout, &tool_name, None, &req.env, ctx)?;
        let mut cap = merge_captures(vec![built.cap, link]);
        cap.elapsed = started.elapsed();
        let output = out_path.filter(|p| cap.success() && p.is_file());
        let mut report = finish_report(ctx, direct_parts(req, &action, command.clone(), cap, warnings, output));
        if ctx.verbose {
            built.commands.push(command);
            report.commands = built.commands;
        }
        return Ok(report);
    }

    args.extend(req.files.iter().map(|f| f.display().to_string()));
    args.extend(req.extra_args.iter().cloned());
    args.extend(link_args);
    let mut cmd = Command::new(&compiler);
    cmd.args(&args).current_dir(&req.workspace);
    let cap = run_cmd(&mut cmd, req.timeout, &tool_name, None, &req.env, ctx)?;
    let output = out_path.filter(|p| cap.success() && p.is_file());
    let command = full_command(&compiler, &args);
    Ok(finish_report(
        ctx,
        direct_parts(req, &action, command, cap, warnings, output),
    ))
}

#[cfg(test)]
impl CcBuildRequest {
    /// Request with every parameter left out.
    pub(super) fn bare(workspace: &Path) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            files: Vec::new(),
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: String::new(),
            target: None,
            compiler: None,
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(120),
        }
    }
}

/// Whether the tools a test needs are installed; says so when it has to be skipped.
#[cfg(test)]
pub(super) fn have_tools(names: &[&str]) -> bool {
    match names.iter().find(|n| find_tool(n).is_none()) {
        Some(missing) => {
            eprintln!("skipped: `{missing}` is not installed");
            false
        }
        None => true,
    }
}

#[cfg(test)]
mod direct_build_tests {
    use super::*;

    fn build(ws: &Path, files: &[&str]) -> CcBuildRequest {
        CcBuildRequest {
            files: files.iter().map(|f| ws.join(f)).collect(),
            ..CcBuildRequest::bare(ws)
        }
    }

    #[test]
    fn never_overwrites_files_that_are_not_binaries() {
        if !have_tools(&["clang"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let source = "int main(void) { return 0; }\n";
        std::fs::write(ws.join("deploy.c"), source).unwrap();
        std::fs::write(ws.join("deploy"), "#!/bin/sh\necho script\n").unwrap();
        let ctx = CallContext::default();

        let mut req = build(ws, &["deploy.c"]);
        let err = run_cc_build(&req, &ctx).unwrap_err();
        assert!(
            err.contains("refusing to overwrite") && err.contains("`output`"),
            "{err}"
        );
        assert!(std::fs::read_to_string(ws.join("deploy"))
            .unwrap()
            .contains("echo script"));

        // Neither through `output` nor `-o`, and never the source itself.
        req.output = Some("deploy.c".into());
        assert!(run_cc_build(&req, &ctx).is_err());
        req.output = None;
        req.extra_args = vec!["-o".into(), "deploy".into()];
        assert!(run_cc_build(&req, &ctx).is_err());
        assert_eq!(std::fs::read_to_string(ws.join("deploy.c")).unwrap(), source);

        // A previous build is replaced as usual.
        req.extra_args.clear();
        req.output = Some("ok".into());
        assert!(run_cc_build(&req, &ctx).unwrap().ok);
        assert!(run_cc_build(&req, &ctx).unwrap().ok);
    }

    #[test]
    fn compiles_c_and_cpp_sources_with_their_own_compiler() {
        if !have_tools(&["clang", "clang++"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(
            ws.join("util.c"),
            "#include <stdlib.h>\nint soma(int a, int b) { int *p = malloc(4); *p = a + b; int r = *p; free(p); return r; }\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("main.cpp"),
            "extern \"C\" int soma(int, int);\nint main() { auto f = [](auto x) { return x; }; return f(soma(1, 2)) - 3; }\n",
        )
        .unwrap();
        let mut req = build(ws, &["main.cpp", "util.c"]);
        req.extra_args = vec!["-std=c++20".into(), "-lm".into()];
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert!(rep.diagnostics.is_empty(), "{rep:?}");
        assert!(Command::new(rep.output.unwrap()).status().unwrap().success());

        // Errors of both languages show up in one call.
        std::fs::write(ws.join("util.c"), "int soma(int a, int b) { return a + c; }\n").unwrap();
        std::fs::write(ws.join("main.cpp"), "int main() { return zzz; }\n").unwrap();
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(!rep.ok && rep.summary.contains("2 error(s)"), "{rep:?}");
    }

    #[test]
    fn applies_build_type_and_warns_about_unused_parameters() {
        if !have_tools(&["clang"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(
            ws.join("a.c"),
            "#ifndef __OPTIMIZE__\n#error not optimized\n#endif\nint main(void) { return 0; }\n",
        )
        .unwrap();
        let mut req = build(ws, &["a.c"]);
        req.build_type = "Release".into();
        req.target = Some("nothing".into());
        let rep = run_cc_build(&req, &CallContext::default()).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert!(
            rep.warnings.iter().any(|w| w.starts_with("`target` had no effect")),
            "{rep:?}"
        );
    }

    #[test]
    fn counts_every_error_and_lists_a_few() {
        if !have_tools(&["clang", "gcc"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let body: String = (0..150).map(|i| format!("  x{i} = 1;\n")).collect();
        std::fs::write(ws.join("many.c"), format!("int main(void) {{\n{body}  return 0;\n}}\n")).unwrap();
        for compiler in ["clang", "gcc"] {
            let mut req = build(ws, &["many.c"]);
            req.compiler = Some(compiler.into());
            let rep = run_cc_build(&req, &CallContext::default()).unwrap();
            assert!(rep.summary.contains("failed with 150 error(s)"), "{}", rep.summary);
            assert_eq!(
                (rep.diagnostics.len(), rep.errors_omitted),
                (COMPACT_DIAG_ERRORS, 150 - COMPACT_DIAG_ERRORS)
            );
            // An error limit of the caller's makes the number a lower bound.
            req.extra_args = vec![if compiler == "clang" {
                "-ferror-limit=5"
            } else {
                "-fmax-errors=5"
            }
            .into()];
            let rep = run_cc_build(&req, &CallContext::default()).unwrap();
            assert!(rep.summary.contains("failed with at least "), "{}", rep.summary);
        }
    }

    #[test]
    fn nasm_builds_write_the_requested_output_and_nothing_else() {
        if !have_tools(&["nasm", "clang", "clang++", "ld"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        for (name, text) in [
            ("start.asm", "global _start\nsection .text\n_start:\n  mov rax, 60\n  xor rdi, rdi\n  syscall\n"),
            (
                "five.asm",
                "global five\nsection .text\nfive:\n  mov eax, 5\n  ret\nsection .note.GNU-stack noalloc noexec nowrite progbits\n",
            ),
            ("main.c", "int five(void);\nint main(void) { return five() - 5; }\n"),
            ("same.c", "int same(int x) { return x; }\n"),
            (
                "main.cpp",
                "extern \"C\" int five(void);\nextern \"C\" int same(int);\nint main() { return same(five()) - 5; }\n",
            ),
            ("a.out", "notes of the user\n"),
        ] {
            std::fs::write(ws.join(name), text).unwrap();
        }
        let ctx = CallContext::default();
        let cases: [&[&str]; 3] = [
            &["start.asm"],
            &["main.c", "five.asm"],
            &["main.cpp", "same.c", "five.asm"],
        ];
        for (i, files) in cases.iter().enumerate() {
            for in_extra_args in [false, true] {
                let mut req = build(ws, files);
                let name = format!("prog{i}{in_extra_args}");
                if in_extra_args {
                    req.extra_args = vec!["-o".into(), name.clone()];
                } else {
                    req.output = Some(name.clone().into());
                }
                let rep = run_cc_build(&req, &ctx).unwrap();
                assert!(rep.ok, "{rep:?}");
                assert_eq!(rep.output, Some(ws.join(&name)), "{rep:?}");
                assert!(Command::new(ws.join(&name)).status().unwrap().success());
            }
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.out")).unwrap(),
            "notes of the user\n"
        );

        // A rebuild replaces the program instead of reporting the old one.
        std::fs::write(
            ws.join("main.c"),
            "int five(void);\nint main(void) { return five() + 2; }\n",
        )
        .unwrap();
        let mut req = build(ws, cases[1]);
        req.output = Some("prog1false".into());
        assert!(run_cc_build(&req, &ctx).unwrap().ok);
        assert_eq!(Command::new(ws.join("prog1false")).status().unwrap().code(), Some(7));
    }
}
