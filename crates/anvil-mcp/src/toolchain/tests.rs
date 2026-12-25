use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn resolve_program_prefers_path_over_non_executable_file() {
    let tmp = tempfile::tempdir().unwrap();
    // Create a non-executable regular file named "sh" in cwd.
    let fake = tmp.path().join("sh");
    std::fs::write(&fake, "not executable").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Bare "sh" should resolve to system `/bin/sh` or `/usr/bin/sh`, not the non-executable file.
    let resolved = resolve_program(Path::new("sh"), tmp.path()).unwrap();
    assert_ne!(resolved, fake);
    assert!(is_executable(&resolved));

    // Explicit relative "./sh" must return a clear non-executable error.
    let err = resolve_program(Path::new("./sh"), tmp.path()).unwrap_err();
    assert!(err.contains("not executable"), "{err}");
}

#[test]
fn cc_build_gnu_ld_error_and_compile_only_multi_file() {
    if find_tool("clang").is_none() && find_tool("gcc").is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ctx = CallContext::default();

    // 1. GNU ld undefined reference is extracted (not hidden behind generic driver error).
    let link_c = tmp.path().join("link_err.c");
    std::fs::write(
        &link_c,
        "extern void missing_fn(void);\nint main(void) { missing_fn(); return 0; }\n",
    )
    .unwrap();
    let rep = run_cc_build(
        &CcBuildRequest {
            workspace: tmp.path().to_path_buf(),
            files: vec![link_c],
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            compiler: None,
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
        },
        &ctx,
    )
    .unwrap();
    assert!(!rep.ok);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.code.as_deref() == Some("linker") && d.message.contains("missing_fn")),
        "{rep:?}"
    );

    // 2. Compile-only `-c` with 2 source files does not inject `-o` and succeeds.
    let a_c = tmp.path().join("a.c");
    let b_c = tmp.path().join("b.c");
    std::fs::write(&a_c, "int a(void) { return 1; }\n").unwrap();
    std::fs::write(&b_c, "int b(void) { return 2; }\n").unwrap();
    let rep = run_cc_build(
        &CcBuildRequest {
            workspace: tmp.path().to_path_buf(),
            files: vec![a_c, b_c],
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            compiler: None,
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: vec!["-c".into()],
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
        },
        &ctx,
    )
    .unwrap();
    assert!(rep.ok, "{rep:?}");
}

#[test]
fn debug_run_breakpoints_crashes_invalid_target_and_gdb_fallback() {
    if find_tool("clang").is_none() && find_tool("gcc").is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ctx = CallContext::default();
    let src = tmp.path().join("dbg.c");
    std::fs::write(
        &src,
        "int helper(int x) { int y = x * 2; return y + 1; }\nint main(void) { return helper(20) - 41; }\n",
    )
    .unwrap();
    let build = run_cc_build(
        &CcBuildRequest {
            workspace: tmp.path().to_path_buf(),
            files: vec![src],
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            compiler: None,
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
        },
        &ctx,
    )
    .unwrap();
    let bin = build.output.unwrap();

    for dbg_name in ["lldb", "gdb"] {
        if find_tool(dbg_name).is_none() {
            continue;
        }
        let rep = run_debug(
            &DebugRequest {
                program: bin.clone(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                breakpoints: vec!["helper".into()],
                commands: vec!["p x".into()],
                debugger: Some(dbg_name.into()),
                timeout: Duration::from_secs(20),
            },
            &ctx,
        )
        .unwrap();
        assert!(rep.ok, "{dbg_name}: {rep:?}");
        assert!(rep.backtrace.len() >= 2, "{dbg_name} missing full backtrace: {rep:?}");
        assert!(
            rep.variables.iter().any(|v| v.contains("x = 20")),
            "{dbg_name} missing locals/args: {rep:?}"
        );
        assert!(rep.transcript.contains("20"), "{dbg_name} missing p x output: {rep:?}");

        // Non-ELF executable file must report ok: false.
        let bad = tmp.path().join("bad_exe");
        std::fs::write(&bad, "not an elf binary\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bad_rep = run_debug(
            &DebugRequest {
                program: bad,
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                breakpoints: Vec::new(),
                commands: Vec::new(),
                debugger: Some(dbg_name.into()),
                timeout: Duration::from_secs(20),
            },
            &ctx,
        )
        .unwrap();
        assert!(!bad_rep.ok, "{dbg_name} must fail on non-ELF: {bad_rep:?}");
    }
}

#[test]
fn cmake_reconfigure_keeps_user_compiler_options_and_build_type() {
    let (Some(gcc), Some(_), Some(cmake)) = (find_tool("gcc"), find_tool("clang"), find_tool("cmake")) else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    std::fs::write(
        ws.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.16)\nproject(p C)\noption(FOO \"foo\" OFF)\nadd_executable(p m.c)\n",
    )
    .unwrap();
    std::fs::write(ws.join("m.c"), "int main(void) { return 0; }\n").unwrap();
    let build = ws.join("build");
    let configured = Command::new(cmake)
        .arg("-S")
        .arg(&ws)
        .arg("-B")
        .arg(&build)
        .arg(format!("-DCMAKE_C_COMPILER={}", gcc.display()))
        .args(["-DFOO=ON", "-DCMAKE_BUILD_TYPE=Debug"])
        .output()
        .unwrap();
    assert!(configured.status.success(), "{configured:?}");

    let mut req = CcBuildRequest {
        workspace: ws,
        files: Vec::new(),
        output: None,
        build_dir: "build".into(),
        build_dir_explicit: false,
        build_type: "Release".into(),
        target: None,
        compiler: None,
        sanitizers: Vec::new(),
        build_system: None,
        static_link: None,
        reconfigure: false,
        extra_args: Vec::new(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(120),
    };
    let cached = |name: &str| read_cmake_cache_value(&build, name).unwrap_or_default();

    // Only the build type changes: the gcc tree and FOO=ON stay.
    let rep = run_cc_build(&req, &CallContext::default()).unwrap();
    assert!(rep.ok, "{}", rep.summary);
    assert!(compiler_matches_cache(&cached("CMAKE_C_COMPILER"), "gcc"));
    assert_eq!(
        (cached("FOO").as_str(), cached("CMAKE_BUILD_TYPE").as_str()),
        ("ON", "Release")
    );
    assert_eq!(configured_cmake_build_type(&req).as_deref(), Some("Release"));

    // An explicit compiler switch needs a new cache, but keeps the user's options.
    req.compiler = Some("clang".into());
    let rep = run_cc_build(&req, &CallContext::default()).unwrap();
    assert!(rep.ok, "{}", rep.summary);
    assert!(compiler_matches_cache(&cached("CMAKE_C_COMPILER"), "clang"));
    assert_eq!(
        (cached("FOO").as_str(), cached("CMAKE_BUILD_TYPE").as_str()),
        ("ON", "Release")
    );
}

#[test]
fn has_sanitizer_flag_catches_cmake_wrapped_flags() {
    assert!(has_sanitizer_flag(&["-fsanitize=address".into()]));
    assert!(has_sanitizer_flag(&[
        "-DCMAKE_CXX_FLAGS=-fsanitize=address,undefined".into()
    ]));
    assert!(!has_sanitizer_flag(&["-O2".into()]));
}

#[test]
fn normalize_sanitizers_handles_aliases_and_rejects_conflicts() {
    assert_eq!(
        normalize_sanitizers(&["asan".into(), "ubsan,address".into()]).unwrap(),
        vec!["address".to_string(), "undefined".to_string()]
    );
    assert!(normalize_sanitizers(&["address".into(), "thread".into()]).is_err());
    assert!(normalize_sanitizers(&["bogus".into()]).is_err());

    // Rust binary detection prefers `rust-lldb` when installed.
    let tmp = tempfile::tempdir().unwrap();
    let target_bin = tmp.path().join("target/debug/my_rust_app");
    std::fs::create_dir_all(target_bin.parent().unwrap()).unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    std::fs::write(&target_bin, b"fake").unwrap();
    assert!(!is_rust_binary(&target_bin), "the path alone says nothing");
    std::fs::write(&target_bin, b"\0GCC: (GNU) 16\0rustc version 1.90.0\0").unwrap();
    assert!(is_rust_binary(&target_bin));
    if find_tool("rust-lldb").is_some() {
        let (dbg, is_gdb) = resolve_debugger(None, &target_bin).unwrap();
        assert!(!is_gdb && dbg.file_name().unwrap() == "rust-lldb", "{dbg:?}");
    }
}

#[test]
fn run_program_env_valgrind_strace_and_debug_stdin_env_unresolved_bp() {
    if find_tool("clang").is_none() && find_tool("gcc").is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ctx = CallContext::default();
    let src = tmp.path().join("probe.c");
    std::fs::write(
        &src,
        concat!(
            "#include <stdio.h>\n",
            "#include <stdlib.h>\n",
            "int main(void) {\n",
            "  char buf[64] = {0};\n",
            "  const char *v = getenv(\"ANVIL_ENV_TEST\");\n",
            "  if (fgets(buf, sizeof buf, stdin)) printf(\"IN=%s\", buf);\n",
            "  printf(\"ENV=%s\\n\", v ? v : \"NONE\");\n",
            "  FILE *f = fopen(\"/nonexistent_anvil_strace_probe_xyz\", \"r\");\n",
            "  if (f) fclose(f);\n",
            "  if (getenv(\"ANVIL_DO_LEAK\")) {\n",
            "    int *p = (int *)malloc(16);\n",
            "    p[0] = 7;\n",
            "  }\n",
            "  return 0;\n",
            "}\n",
        ),
    )
    .unwrap();

    let build = run_cc_build(
        &CcBuildRequest {
            workspace: tmp.path().to_path_buf(),
            files: vec![src],
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            compiler: None,
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
        },
        &ctx,
    )
    .unwrap();
    assert!(build.ok, "{build:?}");
    let bin = build.output.unwrap();

    // 1. Direct run with custom env + stdin.
    let mut env = BTreeMap::new();
    env.insert("ANVIL_ENV_TEST".into(), "from_anvil_42".into());
    let direct = run_program(
        &ProgramRequest {
            program: bin.clone(),
            args: Vec::new(),
            cwd: tmp.path().to_path_buf(),
            stdin: Some("stdin_ok\n".into()),
            env: env.clone(),
            runner: "direct".into(),
            timeout: Duration::from_secs(15),
        },
        &ctx,
    )
    .unwrap();
    assert!(direct.ok, "{direct:?}");
    assert!(
        direct.stdout.contains("IN=stdin_ok") && direct.stdout.contains("ENV=from_anvil_42"),
        "{direct:?}"
    );

    // 2. Strace runner extracts failed openat while keeping stdout clean.
    if find_tool("strace").is_some() {
        let st = run_program(
            &ProgramRequest {
                program: bin.clone(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: env.clone(),
                runner: "strace".into(),
                timeout: Duration::from_secs(20),
            },
            &ctx,
        )
        .unwrap();
        assert!(st.ok, "{st:?}");
        let srep = st.strace.as_ref().expect("strace report");
        assert!(srep.total_syscalls > 0);
        assert!(
            srep.failed_syscalls
                .iter()
                .any(|s| s.contains("/nonexistent_anvil_strace_probe_xyz")),
            "{srep:?}"
        );
    }

    // 3. Valgrind runner reports structured leak diagnostic and marks ok=false.
    if find_tool("valgrind").is_some() {
        let mut leak_env = env.clone();
        leak_env.insert("ANVIL_DO_LEAK".into(), "1".into());
        let vg = run_program(
            &ProgramRequest {
                program: bin.clone(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: leak_env,
                runner: "valgrind".into(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(!vg.ok, "valgrind leak must fail ok: {vg:?}");
        assert!(vg.crash.as_deref().unwrap_or("").starts_with("Valgrind:"), "{vg:?}");
        assert!(
            vg.diagnostics.iter().any(|d| d.code.as_deref() == Some("valgrind")),
            "{vg:?}"
        );
    }

    // 4. debug_run forwards stdin + env and surfaces unresolved_breakpoints.
    for dbg_name in ["lldb", "gdb"] {
        if find_tool(dbg_name).is_none() {
            continue;
        }
        let verbose_ctx = CallContext {
            verbose: true,
            ..CallContext::default()
        };
        let rep = run_debug(
            &DebugRequest {
                program: bin.clone(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: Some("dbg_in\n".into()),
                env: env.clone(),
                breakpoints: vec!["nonexistent_anvil_bp_xyz".into()],
                commands: Vec::new(),
                debugger: Some(dbg_name.into()),
                timeout: Duration::from_secs(20),
            },
            &verbose_ctx,
        )
        .unwrap();
        assert!(rep.ok, "{dbg_name}: {rep:?}");
        assert!(
            !rep.unresolved_breakpoints.is_empty(),
            "{dbg_name} missed unresolved bp: {rep:?}"
        );
        assert!(
            rep.summary.contains("unresolved breakpoint"),
            "{dbg_name}: {}",
            rep.summary
        );
        assert!(
            rep.transcript.contains("IN=dbg_in") && rep.transcript.contains("ENV=from_anvil_42"),
            "{dbg_name} did not forward stdin/env: {}",
            rep.transcript
        );
    }
}

#[test]
fn cc_build_supports_sanitizers_nasm_and_makefile_projects() {
    let ctx = CallContext::default();

    // 1. Direct C build with first-class sanitizers catches heap OOB via ASan,
    //    and explicit `compiler: "gcc"` compiles cleanly when gcc is installed.
    if find_tool("clang").is_some() {
        let tmp = tempfile::tempdir().unwrap();
        let oob = tmp.path().join("oob.c");
        std::fs::write(
            &oob,
            "#include <stdlib.h>\nint main(void){ volatile char *p = (volatile char*)malloc(4); p[10] = 1; return 0; }\n",
        )
        .unwrap();
        let b = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![oob],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: Some("clang".into()),
                sanitizers: vec!["address".into(), "undefined".into()],
                build_system: None,
                static_link: Some(true), // must be ignored with warning
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(b.ok, "{b:?}");
        assert!(b.warnings.iter().any(|w| w.contains("static_link")), "{b:?}");
        let run = run_program(
            &ProgramRequest {
                program: b.output.unwrap(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                runner: "direct".into(),
                timeout: Duration::from_secs(15),
            },
            &ctx,
        )
        .unwrap();
        assert!(
            !run.ok && run.crash.as_deref().unwrap_or("").contains("AddressSanitizer"),
            "{run:?}"
        );
    }
    if find_tool("gcc").is_some() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_c = tmp.path().join("ok.c");
        std::fs::write(&ok_c, "int main(void) { return 0; }\n").unwrap();
        let b = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![ok_c],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: Some("gcc".into()),
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(b.ok && b.tool == "gcc", "{b:?}");
    }

    // 2. Standalone NASM build + execute.
    if std::env::consts::OS == "linux"
        && std::env::consts::ARCH == "x86_64"
        && find_tool("nasm").is_some()
        && (find_tool("ld").is_some() || find_tool("ld.lld").is_some())
    {
        let tmp = tempfile::tempdir().unwrap();
        let asm = tmp.path().join("hello.asm");
        std::fs::write(
            &asm,
            "section .data\nmsg db \"nasm-mcp-ok\", 10\nlen equ $ - msg\nsection .text\nglobal _start\n_start:\n  mov rax, 1\n  mov rdi, 1\n  mov rsi, msg\n  mov rdx, len\n  syscall\n  mov rax, 60\n  xor rdi, rdi\n  syscall\n",
        )
        .unwrap();
        let verbose_ctx = CallContext {
            verbose: true,
            ..CallContext::default()
        };
        let b = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![asm],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: None,
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &verbose_ctx,
        )
        .unwrap();
        assert!(b.ok, "{b:?}");
        assert_eq!(
            b.commands.len(),
            2,
            "verbose NASM build should include assemble + link commands: {b:?}"
        );
        assert!(b.commands[0][0].contains("nasm"), "{b:?}");
        let r = run_program(
            &ProgramRequest {
                program: b.output.unwrap(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
                runner: "direct".into(),
                timeout: Duration::from_secs(10),
            },
            &ctx,
        )
        .unwrap();
        assert!(r.ok && r.stdout.trim() == "nasm-mcp-ok", "{r:?}");
    }

    // 3. Auto-detected Makefile project build + cc_test.
    if find_tool("make").is_some() && (find_tool("clang").is_some() || find_tool("gcc").is_some()) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("main.c"),
            "#include <stdio.h>\nint main(void){ puts(\"make-ok\"); return 0; }\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("Makefile"),
            "all: app\napp: main.c\n\t$(CC) -g main.c -o app\ntest: app\n\t./app\n",
        )
        .unwrap();
        let mk_req = CcBuildRequest {
            workspace: tmp.path().to_path_buf(),
            files: Vec::new(),
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            compiler: Some("clang".into()),
            sanitizers: Vec::new(),
            build_system: None,
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
        };
        let b = run_cc_build(&mk_req, &ctx).unwrap();
        assert!(b.ok && b.tool == "make", "{b:?}");
        let t = run_cc_test(
            &CcTestRequest {
                build: mk_req,
                build_first: false,
                filter: None,
            },
            &ctx,
        )
        .unwrap();
        assert!(t.ok && t.stdout.contains("make-ok"), "{t:?}");
    }

    // 4. CMake with sanitizers auto-routes to `build-san/` and flags `refresh_clangd`.
    if find_tool("cmake").is_some() && (find_tool("clang").is_some() || find_tool("gcc").is_some()) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.16)\nproject(sanapp LANGUAGES C)\nadd_executable(sanapp main.c)\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("main.c"), "int main(void) { return 0; }\n").unwrap();
        let b = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: Vec::new(),
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: None,
                sanitizers: vec!["address".into()],
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(60),
            },
            &ctx,
        )
        .unwrap();
        assert!(b.ok, "{b:?}");
        assert!(
            b.refresh_clangd,
            "initial CMake configure should trigger clangd refresh"
        );
        assert!(
            b.compile_commands
                .as_ref()
                .is_some_and(|p| p.display().to_string().contains("build-san")),
            "{b:?}"
        );
    }

    // 5. Tool commands force C messages locale so linker diagnostics parse even on non-English hosts,
    // and `cc_lint_format` forwards `extra_args`.
    if find_tool("gcc").is_some() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("undef.c");
        std::fs::write(
            &src,
            "extern void missing_sym(void); int main(void) { missing_sym(); return 0; }\n",
        )
        .unwrap();
        let rep = run_cc_build(
            &CcBuildRequest {
                workspace: tmp.path().to_path_buf(),
                files: vec![src],
                output: None,
                build_dir: "build".into(),
                build_dir_explicit: false,
                build_type: "Debug".into(),
                target: None,
                compiler: Some("gcc".into()),
                sanitizers: Vec::new(),
                build_system: None,
                static_link: None,
                reconfigure: false,
                extra_args: Vec::new(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(30),
            },
            &ctx,
        )
        .unwrap();
        assert!(!rep.ok);
        let link_diag = rep
            .diagnostics
            .iter()
            .find(|d| d.code.as_deref() == Some("linker"))
            .expect("expected structured linker diagnostic");
        assert!(
            link_diag.notes.iter().any(|n| n.contains("in function")),
            "expected English GNU ld context note under LC_MESSAGES=C: {link_diag:?}"
        );
    }

    if find_tool("clang-format").is_some() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("fmt.c");
        std::fs::write(&src, "int main(void) {\n    int x = 1;\n    return x;\n}\n").unwrap();
        let mut verbose_ctx = ctx.clone();
        verbose_ctx.verbose = true;
        let rep = run_cc_lint_format(
            &CcLintFormatRequest {
                workspace: tmp.path().to_path_buf(),
                tool: "clang-format".into(),
                mode: "check".into(),
                files: vec!["fmt.c".into()],
                build_dir: None,
                extra_args: vec!["-style={BasedOnStyle: LLVM, IndentWidth: 4}".into()],
                timeout: Duration::from_secs(30),
            },
            &verbose_ctx,
        )
        .unwrap();
        assert!(rep.ok, "{rep:?}");
        assert!(rep.command.iter().any(|a| a.contains("IndentWidth: 4")), "{rep:?}");
    }
}
