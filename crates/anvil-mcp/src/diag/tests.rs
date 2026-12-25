use super::*;

#[test]
fn parses_cargo_compiler_messages_with_label_help_and_fix() {
    let msg = serde_json::json!({
        "reason": "compiler-message",
        "message": {
            "level": "error", "code": {"code": "E0308"}, "message": "mismatched types",
            "spans": [
                {"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 21,
                 "column_end": 22, "is_primary": true, "label": "expected `String`, found `i32`"},
                {"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 12,
                 "column_end": 18, "is_primary": false, "label": "expected due to this"}
            ],
            "children": [{
                "level": "help", "message": "try using a conversion method",
                "spans": [{"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 22,
                           "column_end": 22, "is_primary": true, "suggested_replacement": ".to_string()",
                           "suggestion_applicability": "MaybeIncorrect"}],
                "children": []
            }]
        }
    });
    let sample =
        format!("{{\"reason\":\"compiler-artifact\"}}\n{msg}\n{{\"reason\":\"build-finished\",\"success\":false}}\n");
    let (diags, rest) = parse_cargo_json_diagnostics(&sample);
    assert!(rest.is_empty());
    assert_eq!(diags.len(), 1);
    let d = &diags[0];
    assert_eq!(
        (d.file.as_deref(), d.line, d.col),
        (Some("src/main.rs"), Some(4), Some(21))
    );
    assert_eq!(d.code.as_deref(), Some("E0308"));
    assert_eq!(d.label.as_deref(), Some("expected `String`, found `i32`"));
    assert!(
        d.notes
            .iter()
            .any(|n| n == "help: try using a conversion method: `.to_string()`"),
        "{d:?}"
    );
    assert!(
        d.notes
            .iter()
            .any(|n| n.starts_with("note: expected due to this (src/main.rs:4:12)")),
        "{d:?}"
    );
    assert_eq!(d.fixes.len(), 1);
    assert_eq!(d.fixes[0].replacement, ".to_string()");
    assert_eq!((d.fixes[0].col, d.fixes[0].end_col), (22, 22));
    assert!(d.short().contains("mismatched types (expected `String`, found `i32`)"));
}

#[test]
fn cargo_parser_drops_summaries_and_deduplicates() {
    let warn = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"code\":{\"code\":\"unused_variables\"},\"message\":\"unused variable: `x`\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":2,\"column_start\":9,\"is_primary\":true}],\"children\":[]}}\n";
    let summary = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"message\":\"1 warning emitted\",\"spans\":[],\"children\":[]}}\n";
    let sample = format!("{warn}{warn}{summary}running 1 test\n{{\"custom\":true}}\ntest works ... ok\n");
    let (diags, rest) = parse_cargo_json_diagnostics(&sample);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        rest.contains("running 1 test") && rest.contains("{\"custom\":true}"),
        "{rest}"
    );
}

#[test]
fn parsers_keep_every_diagnostic_so_totals_are_real() {
    let mut raw = String::new();
    for i in 1..=300 {
        raw.push_str(&format!(
            "{{\"reason\":\"compiler-message\",\"message\":{{\"level\":\"warning\",\"message\":\"w{i}\",\"spans\":[{{\"file_name\":\"src/lib.rs\",\"line_start\":{i},\"column_start\":1,\"is_primary\":true}}],\"children\":[]}}}}\n"
        ));
    }
    raw.push_str(
        "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"code\":{\"code\":\"E0425\"},\"message\":\"boom\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":999,\"column_start\":1,\"is_primary\":true}],\"children\":[]}}\n",
    );
    let (diags, _) = parse_cargo_json_diagnostics(&raw);
    assert_eq!(diags.len(), 301);
    assert!(
        diags.iter().any(|d| d.level == "error" && d.message == "boom"),
        "{:?}",
        diags.last()
    );

    let mut clang = String::new();
    for i in 1..=300 {
        clang.push_str(&format!("src/a.c:{i}:1: warning: unused {i} [-Wunused]\n"));
    }
    clang.push_str("src/a.c:999:1: error: undeclared identifier 'x'\n");
    let cdiags = parse_clang_diagnostics(&clang);
    assert_eq!(cdiags.len(), 301);
    assert!(
        cdiags
            .iter()
            .any(|d| d.level == "error" && d.message.contains("undeclared")),
        "{:?}",
        cdiags.last()
    );
}

#[test]
fn parses_clang_lines_codes_notes_and_fixits() {
    let sample = concat!(
        "/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
        "    6 |     int unused = 5;\n",
        "/proj/main.c:12:5: error: use of undeclared identifier 'foo'; did you mean 'for'?\n",
        "fix-it:\"/proj/main.c\":{12:5-12:8}:\"for\"\n",
        "/proj/util.h:3:5: note: 'for' declared here\n",
        "/src/a.c:7: error: boom\n",
        "/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
    );
    let diags = parse_clang_diagnostics(sample);
    assert_eq!(diags.len(), 3, "{diags:?}");
    assert_eq!(diags[0].code.as_deref(), Some("-Wunused-variable"));
    assert_eq!(diags[0].message, "unused variable 'unused'");
    assert_eq!(diags[1].file.as_deref(), Some("/proj/main.c"));
    assert_eq!(diags[1].fixes.len(), 1);
    assert_eq!(diags[1].fixes[0].replacement, "for");
    assert_eq!(diags[1].fixes[0].file, "/proj/main.c");
    assert_eq!(
        diags[1].notes,
        vec!["note: 'for' declared here (/proj/util.h:3:5)".to_string()]
    );
    assert_eq!((diags[2].line, diags[2].col), (Some(7), None));
}

#[test]
fn parses_gnu_ld_lld_mold_and_driver_errors() {
    let lld_sample = concat!(
        "main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
        "/usr/bin/ld.lld: error: undefined symbol: add(int, int)\n",
        ">>> referenced by /tmp/main-ea6ae1.o:(main)\n",
        "\n",
        "mold: error: undefined symbol: greet()\n",
        ">>> referenced by main.o:(main)\n",
        "/usr/bin/clang-21: error: linker command failed with exit code 1 (use -v to see invocation)\n",
        "/usr/bin/clang++: error: no such file or directory: 'missing.cpp'\n",
        "ninja: build stopped: subcommand failed.\n",
    );
    let diags = parse_clang_diagnostics(lld_sample);
    assert_eq!(diags.len(), 4, "{diags:?}");
    assert_eq!(diags[1].code.as_deref(), Some("linker"));
    assert_eq!(diags[1].level, "error");
    assert_eq!(diags[1].message, "undefined symbol: add(int, int)");
    assert_eq!(
        diags[1].notes,
        vec!["referenced by /tmp/main-ea6ae1.o:(main)".to_string()]
    );
    assert_eq!(diags[2].code.as_deref(), Some("linker"));
    assert_eq!(diags[3].code.as_deref(), Some("driver"));
    assert!(diags.iter().all(|d| !d.message.starts_with("linker command failed")));

    // GNU ld (default Linux linker for gcc and clang).
    let gnu_ld_sample = concat!(
        "/usr/bin/ld: /tmp/main-abc123.o: in function `main':\n",
        "/work/app/main.c:7:(.text+0x15): undefined reference to `missing_fn'\n",
        "/usr/bin/ld: /tmp/a.o:(.text+0x0): multiple definition of `dup'; /tmp/b.o: first defined here\n",
        "/work/app/other.c:3: first defined here\n",
        "/usr/bin/ld: cannot find -lfoo: No such file or directory\n",
        "collect2: error: ld returned 1 exit status\n",
        "clang: error: linker command failed with exit code 1 (use -v to see invocation)\n",
    );
    let gdiags = parse_clang_diagnostics(gnu_ld_sample);
    assert_eq!(gdiags.len(), 3, "{gdiags:?}");
    assert_eq!(gdiags[0].code.as_deref(), Some("linker"));
    assert_eq!(gdiags[0].file.as_deref(), Some("/work/app/main.c"));
    assert_eq!(gdiags[0].line, Some(7));
    assert!(gdiags[0].message.contains("undefined reference to `missing_fn'"));
    assert!(gdiags[0].notes.iter().any(|n| n.contains("in function `main'")));
    assert!(gdiags[1].notes.iter().any(|n| n.contains("first defined here")));
    assert!(gdiags[2].message.contains("cannot find -lfoo"));
    assert!(gdiags[2].notes.iter().any(|n| n.contains("pkg-config")));
    assert!(gdiags.iter().all(|d| d.code.as_deref() == Some("linker")));
}

#[test]
fn attaches_unix_linker_hints_without_windows_baggage() {
    let math = "/usr/bin/ld: /tmp/m.o: in function `main':\nm.c:(.text+0x10): undefined reference to `sin'\n";
    let d = parse_clang_diagnostics(math);
    assert!(d[0].notes.iter().any(|n| n.contains("-lm")), "{d:?}");

    let pth = "ld.lld: error: undefined symbol: pthread_create\n";
    let d = parse_clang_diagnostics(pth);
    assert!(d[0].notes.iter().any(|n| n.contains("-pthread")), "{d:?}");

    let dyn_sym = "(.text+0x52): undefined reference to `_DYNAMIC'\n";
    let d = parse_clang_diagnostics(dyn_sym);
    assert!(d[0].notes.iter().any(|n| n.contains("dynamic linking")), "{d:?}");

    let perm = "ld.lld: error: cannot open output file /tmp/out: Permission denied\n";
    let d = parse_clang_diagnostics(perm);
    assert!(d[0].notes.iter().any(|n| n.contains("permissions")), "{d:?}");
    assert!(!d[0]
        .notes
        .iter()
        .any(|n| n.contains("Windows Defender") || n.contains("Add-MpPreference")));

    let busy = "/usr/bin/ld: cannot open output file ./app: Text file busy\n";
    let d = parse_clang_diagnostics(busy);
    assert!(d[0].notes.iter().any(|n| n.contains("ETXTBSY")), "{d:?}");
}

#[test]
fn parses_cmake_errors() {
    let sample = concat!(
        "-- Configuring incomplete, errors occurred!\n",
        "CMake Error at CMakeLists.txt:4 (add_executable):\n",
        "  Cannot find source file:\n",
        "\n",
        "    src/nope.cpp\n",
        "\n",
        "\n",
        "CMake Error: The source directory \"/tmp/x\" does not exist.\n",
    );
    let diags = parse_clang_diagnostics(sample);
    assert_eq!(diags.len(), 2, "{diags:?}");
    assert_eq!(diags[0].file.as_deref(), Some("CMakeLists.txt"));
    assert_eq!(diags[0].line, Some(4));
    assert_eq!(diags[0].message, "Cannot find source file: src/nope.cpp");
    assert_eq!(diags[1].message, "The source directory \"/tmp/x\" does not exist.");
}

#[test]
fn absolutizes_relative_paths_against_bases_and_ancestors() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let member = ws.join("member");
    std::fs::create_dir_all(member.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("other/src")).unwrap();
    std::fs::write(ws.join("other/src/lib.rs"), "").unwrap();
    // Cargo reports `other/src/lib.rs` relative to the workspace root, not the member.
    let got = absolutize("other/src/lib.rs", &[&member]);
    assert_eq!(got, ws.join("other").join("src").join("lib.rs").display().to_string());
    assert_eq!(absolutize("/a/b.rs", &[&member]), "/a/b.rs");
    assert_eq!(
        absolutize("src/none.rs", &[&member]),
        member.join("src").join("none.rs").display().to_string()
    );
}

#[test]
fn parses_libtest_failures_with_location() {
    let out = concat!(
        "running 3 tests\n",
        "test tests::ok_one ... ok\n",
        "test tests::t ... FAILED\n",
        "test tests::skip ... ignored\n",
        "\n",
        "failures:\n",
        "\n",
        "---- tests::t stdout ----\n",
        "computing 2 + 2\n",
        "thread 'tests::t' panicked at src/main.rs:8:30:\n",
        "assertion `left == right` failed\n",
        "  left: 4\n",
        " right: 5\n",
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
        "\n",
        "\n",
        "failures:\n",
        "    tests::t\n",
        "\n",
        "test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
    );
    let s = parse_libtest(out).unwrap();
    assert_eq!((s.passed, s.failed, s.ignored), (1, 1, 1));
    assert_eq!(s.failures.len(), 1);
    let f = &s.failures[0];
    assert_eq!(f.name, "tests::t");
    assert_eq!(
        (f.file.as_deref(), f.line, f.col),
        (Some("src/main.rs"), Some(8), Some(30))
    );
    assert!(
        f.message.starts_with("assertion `left == right` failed"),
        "{}",
        f.message
    );
    assert!(f.message.contains("right: 5") && !f.message.contains("RUST_BACKTRACE"));
    assert_eq!(f.output.as_deref(), Some("computing 2 + 2"));
    assert!(parse_libtest("Compiling foo\n").is_none());
}

#[test]
fn parses_ctest_output() {
    let out = concat!(
        "Test project /work/p/build\n",
        "    Start 1: ok_test\n",
        "1/3 Test #1: ok_test ..........................   Passed    0.01 sec\n",
        "    Start 2: bad\n",
        "2/3 Test #2: bad ..............................***Failed    0.02 sec\n",
        "expected 3 got 4\n",
        "    Start 3: crash\n",
        "3/3 Test #3: crash ............................***Exception: SegFault  0.01 sec\n",
        "\n",
        "33% tests passed, 2 tests failed out of 3\n",
    );
    let s = parse_ctest(out).unwrap();
    assert_eq!((s.passed, s.failed), (1, 2));
    assert_eq!(s.failures[0].name, "bad");
    assert!(s.failures[0].message.starts_with("Failed"), "{}", s.failures[0].message);
    assert!(s.failures[0].message.contains("expected 3 got 4"));
    assert_eq!(s.failures[1].name, "crash");
    assert!(
        s.failures[1].message.starts_with("Exception: SegFault"),
        "{:?}",
        s.failures[1]
    );
    assert!(parse_ctest("No tests were found!!!\n").is_none());
}

#[test]
fn parses_lldb_and_gdb_linux_transcripts() {
    let t = concat!(
        "(lldb) target create \"./crash\"\n",
        "(lldb) run\n",
        "Process 7360 launched: '/tmp/crash' (x86_64)\n",
        "Process 7360 stopped\n",
        "* thread #1, name = 'crash', stop reason = signal SIGSEGV: address not mapped to object (fault address=0x0)\n",
        "    frame #0: 0x000055555555513c crash`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
        "(lldb) thread backtrace\n",
        "* thread #1, name = 'crash', stop reason = signal SIGSEGV: address not mapped to object (fault address=0x0)\n",
        "  * frame #0: 0x000055555555513c crash`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
        "    frame #1: 0x0000555555555169 crash`main at crash.cpp:3:64\n",
        "    frame #2: 0x00007ffff7decbfc libc.so.6`__libc_start_main + 23\n",
        "(lldb) frame variable\n",
        "(int *) p = 0x0000000000000000\n",
        "(lldb) quit\n",
    );
    let o = parse_lldb(t);
    assert!(o.launched);
    assert!(o.stop_reason.as_deref().unwrap().starts_with("signal SIGSEGV"));
    assert_eq!(o.backtrace.len(), 3);
    assert_eq!(o.backtrace[0].function, "deref(p=0x0000000000000000)");
    assert_eq!(o.backtrace[0].module.as_deref(), Some("crash"));
    assert_eq!(
        (o.backtrace[1].file.as_deref(), o.backtrace[1].line),
        (Some("crash.cpp"), Some(3))
    );
    assert_eq!(o.backtrace[2].file, None);
    assert_eq!(o.variables, vec!["(int *) p = 0x0000000000000000".to_string()]);

    let exited = parse_lldb("Process 1 launched: 'x'\nProcess 1 exited with status = 3 (0x00000003)\n");
    assert_eq!(exited.exit_status, Some(3));
    assert!(exited.backtrace.is_empty());

    // GDB crash + breakpoint + octal exit status.
    let gdb_crash = concat!(
        "[Thread debugging using libthread_db enabled]\n",
        "Program received signal SIGSEGV, Segmentation fault.\n",
        "0x000055555555513c in deref (p=0x0) at /tmp/crash.c:1\n",
        "---ANVIL-BT---\n",
        "#0  0x000055555555513c in deref (p=0x0) at /tmp/crash.c:1\n",
        "#1  0x0000555555555158 in main () at /tmp/crash.c:2\n",
        "---ANVIL-END-BT---\n",
        "---ANVIL-VARS---\n",
        "p = 0x0\n",
        "No locals.\n",
        "---ANVIL-END-VARS---\n",
    );
    let go = parse_gdb(gdb_crash);
    assert!(go.launched);
    assert!(go.stop_reason.as_deref().unwrap().contains("SIGSEGV"));
    assert_eq!(go.backtrace.len(), 2);
    assert_eq!(go.backtrace[0].file.as_deref(), Some("/tmp/crash.c"));
    assert_eq!(go.backtrace[0].line, Some(1));
    assert_eq!(go.variables, vec!["p = 0x0".to_string()]);

    let gdb_exit = parse_gdb("[Inferior 1 (process 9) exited with code 012]\n");
    assert!(gdb_exit.launched);
    assert_eq!(gdb_exit.exit_status, Some(10));
}

#[test]
fn extracts_sanitizer_summaries_and_error_lines() {
    let asan = "==1==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n    #0 main\nSUMMARY: AddressSanitizer: heap-buffer-overflow /work/oob.cpp:4:39 in main\nShadow bytes\n==1==ABORTING";
    assert_eq!(
        sanitizer_summary(asan).as_deref(),
        Some("AddressSanitizer: heap-buffer-overflow /work/oob.cpp:4:39 in main")
    );
    assert_eq!(sanitizer_summary("SUMMARY: 3 tests passed"), None);
    let ubsan =
        "ub.c:6:5: runtime error: signed integer overflow: 2147483647 + 1 cannot be represented in type 'int'\n\
                 SUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:6:5 \n\
                 ub.c:7:13: runtime error: shift exponent 32 is too large for 32-bit type 'int'\n\
                 SUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:7:13 \n";
    assert_eq!(
        sanitizer_summary(ubsan).as_deref(),
        Some("UndefinedBehaviorSanitizer: ub.c:6:5: runtime error: signed integer overflow: 2147483647 + 1 cannot be represented in type 'int' (+1 more)")
    );
    let both = format!("{ubsan}SUMMARY: AddressSanitizer: heap-buffer-overflow a.c:1:2 in main\n");
    assert_eq!(
        sanitizer_summary(&both).as_deref(),
        Some("AddressSanitizer: heap-buffer-overflow a.c:1:2 in main")
    );

    let help = "USAGE: clang-tidy [options] <source0>\n  --checks=<string> - error checks";
    assert_eq!(
        first_error_line(&["Error: no checks enabled.\n", help]).as_deref(),
        Some("Error: no checks enabled.")
    );
    assert_eq!(first_error_line(&["Compiling x\nFinished"]), None);
}

#[test]
fn parses_rustfmt_check_diffs() {
    let out = "Diff in /work/src/main.rs:16:\n mod tests {\n\u{1b}[31m-    fn a() { x(); }\n\u{1b}[0m\u{1b}(B\u{1b}[32m+    fn a() {\n\u{1b}[0m\u{1b}(B }\nDiff in /work/src/lib.rs at line 3:\n-x\n+y\n";
    let d = parse_rustfmt_check(out, true);
    assert_eq!(d.len(), 2);
    assert_eq!(
        (d[0].file.as_deref(), d[0].line, d[0].level.as_str()),
        (Some("/work/src/main.rs"), Some(16), "error")
    );
    assert_eq!(d[0].code.as_deref(), Some("rustfmt"));
    assert_eq!(
        d[0].notes,
        vec!["diff at line 16:\n mod tests {\n-    fn a() { x(); }\n+    fn a() {\n }".to_string()]
    );
    assert_eq!((d[1].file.as_deref(), d[1].line), (Some("/work/src/lib.rs"), Some(3)));
    assert!(parse_rustfmt_check("", true).is_empty());
}

#[test]
fn parses_valgrind_strace_meson_nasm_and_unresolved_breakpoints() {
    let vg = concat!(
        "==4243== Memcheck, a memory error detector\n",
        "==4243== Invalid write of size 4\n",
        "==4243==    at 0x4001191: main (/work/t.c:3)\n",
        "==4243==  Address 0x4a5e050 is 0 bytes after a block of size 16 alloc'd\n",
        "==4243==    at 0x48487C4: malloc (vg_replace_malloc.c:446)\n",
        "==4243==    by 0x4001188: main (/work/t.c:2)\n",
        "==4243== \n",
        "==4243== 16 bytes in 1 blocks are definitely lost in loss record 1 of 1\n",
        "==4243==    at 0x48487C4: malloc (vg_replace_malloc.c:446)\n",
        "==4243==    by 0x4001188: main (/work/t.c:2)\n",
        "==4243== \n",
        "==4243== LEAK SUMMARY:\n",
        "==4243==    definitely lost: 16 bytes in 1 blocks\n",
        "==4243==    indirectly lost: 0 bytes in 0 blocks\n",
        "==4243== ERROR SUMMARY: 2 errors from 2 contexts (suppressed: 0 from 0)\n",
    );
    let parsed_vg = parse_valgrind(vg, &|frames| frames.first().cloned());
    assert_eq!(parsed_vg.error_count, 2);
    assert_eq!(parsed_vg.diagnostics.len(), 2, "{parsed_vg:?}");
    assert_eq!(parsed_vg.diagnostics[0].file.as_deref(), Some("/work/t.c"));
    assert_eq!(parsed_vg.diagnostics[0].line, Some(3));
    // Second diagnostic skips vg_replace_malloc.c and points directly to user frame /work/t.c:2.
    assert_eq!(parsed_vg.diagnostics[1].file.as_deref(), Some("/work/t.c"));
    assert_eq!(parsed_vg.diagnostics[1].line, Some(2));
    assert_eq!(parsed_vg.leak_summary, vec!["definitely lost: 16 bytes in 1 blocks"]);

    let st = concat!(
        "100  execve(\"./app\", [\"./app\"], 0x0) = 0\n",
        "100  access(\"/etc/ld.so.preload\", R_OK) = -1 ENOENT (No such file)\n",
        "100  openat(AT_FDCWD, \"/usr/lib/glibc-hwcaps/x86-64-v3/libc.so.6\", O_RDONLY) = -1 ENOENT (No such file)\n",
        "100  openat(AT_FDCWD, \"/usr/lib/llvm-19/lib/libstdc++.so.6\", O_RDONLY|O_CLOEXEC) = -1 ENOENT (No such file)\n",
        "100  ioctl(2, TCGETS, 0x7ffc) = -1 ENOTTY (Inappropriate ioctl)\n",
        "100  lseek(2, 0, SEEK_CUR) = -1 ESPIPE (Illegal seek)\n",
        "100  readlink(\"/home\", 0x7ffc, 1023) = -1 EINVAL (Invalid argument)\n",
        "100  <... openat resumed>) = -1 ENOENT (No such file)\n",
        "100  openat(AT_FDCWD, \"/etc/myapp.conf\", O_RDONLY) = -1 ENOENT (No such file)\n",
        "100  --- SIGCHLD {si_signo=SIGCHLD} ---\n",
        "100  --- SIGSEGV {si_signo=SIGSEGV, si_addr=NULL} ---\n",
        "100  +++ killed by SIGSEGV +++\n",
    );
    let parsed_st = parse_strace(st);
    assert_eq!(parsed_st.total_syscalls, 9);
    assert_eq!(parsed_st.loader_probes_omitted, 3);
    assert_eq!(parsed_st.noise_omitted, 4);
    assert_eq!(parsed_st.failed_count, 1);
    assert!(parsed_st.failed_syscalls[0].contains("/etc/myapp.conf"));
    assert_eq!(parsed_st.signals.len(), 1);
    assert!(parsed_st.signals[0].starts_with("SIGSEGV"));

    let meson = concat!(
        "1/3 unit_ok      OK              0.01s\n",
        "2/3 unit_bad     FAIL            0.02s   exit status 1\n",
        "3/3 unit_skip    SKIP            0.00s\n",
        "Summary of Failures:\n",
        "2/3 unit_bad     FAIL            0.02s   exit status 1\n",
    );
    let testlog = r#"{"name": "unit_bad", "stdout": "", "stderr": "assertion failed: 1 == 2\n", "result": "FAIL"}"#;
    let mt = parse_meson_test(meson, Some(testlog)).unwrap();
    assert_eq!((mt.passed, mt.failed, mt.ignored), (1, 1, 1));
    assert_eq!(mt.failures[0].name, "unit_bad");
    assert!(mt.failures[0].message.contains("assertion failed: 1 == 2"));

    let nasm = "prog.asm:4: error: parser: instruction expected\nnasm: fatal: unable to open input file `x.asm'\n";
    let ndiags = parse_clang_diagnostics(nasm);
    assert_eq!(ndiags.len(), 2, "{ndiags:?}");
    assert_eq!((ndiags[0].file.as_deref(), ndiags[0].line), (Some("prog.asm"), Some(4)));
    assert_eq!(ndiags[1].level, "error");

    let lldb_bp = concat!(
        "(lldb) breakpoint set --name ghost_fn\n",
        "Breakpoint 1: no locations (pending).\n",
        "WARNING:  Unable to resolve breakpoint to any actual locations.\n",
        "(lldb) run\n",
        "Process 1 launched: './app'\n",
        "Process 1 exited with status = 0\n",
    );
    let lo = parse_lldb(lldb_bp);
    assert_eq!(lo.unresolved_breakpoints, vec!["ghost_fn".to_string()]);

    let gdb_bp = "Function \"ghost_fn\" not defined.\n[Inferior 1 (process 2) exited normally]\n";
    let go = parse_gdb(gdb_bp);
    assert_eq!(
        go.unresolved_breakpoints,
        vec!["Function \"ghost_fn\" not defined.".to_string()]
    );
}

#[test]
fn compacts_sanitizer_reports_but_keeps_the_useful_parts() {
    let asan = concat!(
        "program says hi\n",
        "=================================================================\n",
        "==3566==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x502000000020\n",
        "WRITE of size 4 at 0x502000000020 thread T0\n",
        "    #0 0x55b84eee78f1 in main /p/bug.c:6:14\n",
        "    #1 0x7f3705e46ca7 in __libc_start_call_main csu/libc_start_call_main.h:58:16\n",
        "    #2 0x55b84ee06350 in _start (/p/bug+0x2c350) (BuildId: 5fc4)\n",
        "\n",
        "allocated by thread T0 here:\n",
        "    #0 0x55b84eea6183 in malloc (/p/bug+0xcc183) (BuildId: 5fc4)\n",
        "    #1 0x55b84eee7898 in main /p/bug.c:4:14\n",
        "\n",
        "SUMMARY: AddressSanitizer: heap-buffer-overflow /p/bug.c:6:14 in main\n",
        "Shadow bytes around the buggy address:\n",
        "  0x501ffffffd80: 00 00 00 00\n",
        "=>0x502000000000: fa fa 00 00[fa]fa\n",
        "Shadow byte legend (one shadow byte represents 8 application bytes):\n",
        "  Addressable:           00\n",
        "  Right alloca redzone:    cb\n",
        "==3566==ABORTING\n",
        "  0x10: program output after the report\n",
    );
    let expected = concat!(
        "program says hi\n",
        "==3566==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x502000000020\n",
        "WRITE of size 4 at 0x502000000020 thread T0\n",
        "    #0 0x55b84eee78f1 in main /p/bug.c:6:14\n",
        "\n",
        "allocated by thread T0 here:\n",
        "    #0 0x55b84eea6183 in malloc (/p/bug+0xcc183)\n",
        "    #1 0x55b84eee7898 in main /p/bug.c:4:14\n",
        "\n",
        "SUMMARY: AddressSanitizer: heap-buffer-overflow /p/bug.c:6:14 in main\n",
        "==3566==ABORTING\n",
        "  0x10: program output after the report\n",
    );
    assert_eq!(compact_sanitizer_report(asan).as_deref(), Some(expected));
    // Ordinary program output is never touched.
    assert_eq!(
        compact_sanitizer_report("Shadow bytes around the buggy address:\n  0x1: 00\n"),
        None
    );
}
