//! `cc_test`.

use super::*;

#[derive(Debug, Clone)]
pub struct CcTestRequest {
    pub build: CcBuildRequest,
    pub build_first: bool,
    pub filter: Option<String>,
}

/// What `make -n <target>` says about a target, without running it.
#[derive(Debug, PartialEq, Eq)]
enum MakeTarget {
    Runs,
    /// Known to Make but with nothing to execute, such as a directory called `test`.
    Nothing,
    Missing,
}

fn probe_make_target(make: &Path, target: &str, req: &CcBuildRequest, ctx: &CallContext) -> Result<MakeTarget, String> {
    let mut cmd = Command::new(make);
    cmd.args(["-n", target])
        .args(&req.extra_args)
        .current_dir(&req.workspace);
    let cap = run_cmd(&mut cmd, req.timeout, "make -n", None, &req.env, ctx)?;
    if cap.stderr.contains(&format!("No rule to make target '{target}'")) {
        return Ok(MakeTarget::Missing);
    }
    Ok(if make_did_nothing(&cap.stdout, target) {
        MakeTarget::Nothing
    } else {
        // Any other error shows up, explained, in the real run.
        MakeTarget::Runs
    })
}

fn make_did_nothing(stdout: &str, target: &str) -> bool {
    stdout.lines().any(|l| {
        l.ends_with(&format!("Nothing to be done for '{target}'."))
            || l.ends_with(&format!("'{target}' is up to date."))
    })
}

/// Split `extra_args` of a test call into those that configure the build and those meant for
/// the test runner.
pub(super) fn split_test_args(sys: BuildSystem, extra_args: &[String]) -> (Vec<String>, Vec<String>) {
    // CTest has its own `-D`, `-G` lookalikes only for dashboards, which nobody runs here.
    let (prefixes, valued): (&[&str], &[&str]) = match sys {
        BuildSystem::CMake => (
            &["-D", "-U", "-G", "-W", "--preset", "--toolchain", "--fresh"],
            &["-D", "-U", "-G", "--preset", "--toolchain"],
        ),
        BuildSystem::Meson => (
            &[
                "-D",
                "--buildtype",
                "--default-library",
                "--prefix",
                "--native-file",
                "--cross-file",
                "--wrap-mode",
                "--werror",
                "--warnlevel",
                "--optimization",
                "--debug",
                "--unity",
            ],
            &["-D", "--buildtype", "--native-file", "--cross-file", "--prefix"],
        ),
        BuildSystem::Make => return (extra_args.to_vec(), extra_args.to_vec()),
    };
    let (mut configure, mut test) = (Vec::new(), Vec::new());
    let mut it = extra_args.iter();
    while let Some(a) = it.next() {
        if !prefixes.iter().any(|p| a.starts_with(p)) {
            test.push(a.clone());
            continue;
        }
        configure.push(a.clone());
        if valued.contains(&a.as_str()) {
            configure.extend(it.next().cloned());
        }
    }
    (configure, test)
}

/// Environment for test programs. UBSan reports an error and carries on, so the test exits
/// with 0 and the runner hides its output: stop at the first error unless told otherwise.
fn test_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = env.clone();
    let current = env
        .get("UBSAN_OPTIONS")
        .cloned()
        .or_else(|| std::env::var("UBSAN_OPTIONS").ok())
        .unwrap_or_default();
    if !current.contains("halt_on_error") {
        let sep = if current.is_empty() { "" } else { ":" };
        env.insert(
            "UBSAN_OPTIONS".into(),
            format!("{current}{sep}halt_on_error=1:print_stacktrace=1"),
        );
    }
    env
}

/// `name, name, ... (+N more)`.
fn name_list(names: &[String]) -> String {
    const SHOWN: usize = 12;
    let more = names.len().saturating_sub(SHOWN);
    let mut out = names[..names.len() - more].join(", ");
    if more > 0 {
        out.push_str(&format!(" (+{more} more)"));
    }
    out
}

/// Why a runner that found nothing to run is not a success.
fn no_tests_reason(filter: Option<&str>, available: &[String], hint: &str) -> String {
    match filter {
        Some(f) if !available.is_empty() => {
            format!("no tests matched filter `{f}`; available: {}", name_list(available))
        }
        _ if !available.is_empty() => format!("no tests selected; available: {}", name_list(available)),
        _ => format!("no tests found: {hint}"),
    }
}

/// Tests all skipped or disabled count as nothing having run.
fn note_all_skipped(tests: &mut Option<TestSummary>) {
    if let Some(t) = tests {
        if t.passed + t.failed == 0 && t.unfinished == 0 && t.ignored > 0 {
            t.nothing_ran = Some(format!("no tests ran: all {} were skipped or disabled", t.ignored));
        }
    }
}

struct RunnerOutput {
    tool: &'static str,
    action: String,
    command: Vec<String>,
    cap: Captured,
    stdout: String,
    stderr: String,
    diagnostics: Vec<CompilerDiagnostic>,
    tests: Option<TestSummary>,
    keep_program_output: bool,
}

pub fn run_cc_test(req: &CcTestRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    let sys = detect_build_system(&req.build.workspace, req.build.build_system.as_deref())?;
    let sanitizers = normalize_sanitizers(&req.build.sanitizers)?;
    let (configure_args, test_args) = split_test_args(sys, &req.build.extra_args);
    let build_path = effective_build_dir(&req.build, &sanitizers);
    let mut refresh_clangd = false;
    let mut warnings = Vec::new();
    if req.build_first {
        let mut build = req.build.clone();
        if sys != BuildSystem::Make {
            build.extra_args = configure_args;
        }
        let build_report = match sys {
            BuildSystem::CMake => build_cmake_project(&build, ctx)?,
            BuildSystem::Meson => build_meson_project(&build, ctx)?,
            BuildSystem::Make => build_make_project(&build, ctx)?,
        };
        refresh_clangd = build_report.refresh_clangd;
        if !build_report.ok {
            return Ok(build_report);
        }
        warnings = build_report.warnings;
        // The list of programs is not part of a test report.
        warnings.retain(|w| !w.starts_with("`executables`"));
    } else {
        let b = &req.build;
        let given = [
            ("compiler", b.compiler.is_some()),
            ("build_type", !b.build_type.is_empty() && !is_multi_config(&build_path)),
            ("static_link", b.static_link.is_some()),
            ("reconfigure", b.reconfigure),
            ("sanitizers", !sanitizers.is_empty() && sys == BuildSystem::Make),
        ];
        let names: Vec<&str> = given.iter().filter(|(_, g)| *g).map(|(n, _)| *n).collect();
        warnings.extend(ignored_params(&names, "`build: false`"));
        if sys != BuildSystem::Make && !configure_args.is_empty() {
            warnings.push(format!(
                "ignored with `build: false`: {} (configure options)",
                configure_args.join(" ")
            ));
        }
    }

    let out = match sys {
        BuildSystem::CMake => run_ctest(req, &build_path, &test_args, ctx)?,
        BuildSystem::Meson => run_meson_test(req, &build_path, &test_args, ctx)?,
        BuildSystem::Make => {
            if let Some(f) = &req.filter {
                warnings.push(format!(
                    "`filter` `{f}` had no effect: a Makefile has no standard way to select tests, so the whole target ran"
                ));
            }
            run_make_test(req, &test_args, ctx)?
        }
    };
    Ok(finish_report(
        ctx,
        RunParts {
            tool: out.tool.into(),
            action: out.action,
            command: out.command,
            cwd: req.build.workspace.clone(),
            cap: out.cap,
            stdout: out.stdout,
            stderr: out.stderr,
            diagnostics: out.diagnostics,
            tests: out.tests,
            strace: None,
            output: None,
            executables: Vec::new(),
            compile_commands: None,
            warnings,
            keep_program_output: out.keep_program_output,
            ok_override: None,
            issue_override: None,
            refresh_clangd,
        },
    ))
}

fn run_ctest(
    req: &CcTestRequest,
    build_path: &Path,
    test_args: &[String],
    ctx: &CallContext,
) -> Result<RunnerOutput, String> {
    let ctest = require_tool("ctest")?;
    let mut args = vec!["--test-dir".into(), build_path.display().to_string()];
    if is_multi_config(build_path) && !test_args.iter().any(|a| a.starts_with("-C") || a == "--build-config") {
        let config = if req.build.build_type.is_empty() {
            "Debug"
        } else {
            &req.build.build_type
        };
        args.extend(["-C".into(), config.into()]);
    }
    let list_args = args.clone();
    args.push("--output-on-failure".into());
    if let Some(f) = &req.filter {
        args.push("-R".into());
        args.push(f.clone());
    }
    args.extend(test_args.iter().cloned());
    let mut cmd = Command::new(&ctest);
    cmd.args(&args).current_dir(&req.build.workspace);
    let env = test_env(&req.build.env);
    let cap = run_cmd(&mut cmd, req.build.timeout, "ctest", None, &env, ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut tests = parse_ctest(&stdout);
    note_all_skipped(&mut tests);
    let listing_only = test_args.iter().any(|a| a == "-N" || a.starts_with("--show-only"));
    if tests.is_none() && !listing_only && format!("{stdout}\n{stderr}").contains("No tests were found") {
        let mut cmd = Command::new(&ctest);
        cmd.args(&list_args).arg("-N").current_dir(&req.build.workspace);
        let listed = run_cmd(&mut cmd, Duration::from_secs(20), "ctest -N", None, &req.build.env, ctx)?;
        let available: Vec<String> = clean_text(&listed.stdout)
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("Test")?.split_once(": "))
            .filter(|(n, _)| n.trim_start().starts_with('#'))
            .map(|(_, name)| name.trim().to_string())
            .collect();
        tests = Some(TestSummary {
            nothing_ran: Some(no_tests_reason(
                req.filter.as_deref(),
                &available,
                "the top-level CMakeLists.txt needs enable_testing() before its add_test() calls",
            )),
            ..TestSummary::default()
        });
    }
    Ok(RunnerOutput {
        tool: "ctest",
        action: "ctest".into(),
        command: full_command(&ctest, &args),
        cap,
        stdout,
        stderr,
        diagnostics: Vec::new(),
        tests,
        keep_program_output: false,
    })
}

fn run_meson_test(
    req: &CcTestRequest,
    build_path: &Path,
    test_args: &[String],
    ctx: &CallContext,
) -> Result<RunnerOutput, String> {
    let meson = require_tool("meson")?;
    let mut args = vec![
        "test".into(),
        "-C".into(),
        build_path.display().to_string(),
        "--print-errorlogs".into(),
    ];
    let selection: Vec<String> = req.filter.iter().chain(test_args).cloned().collect();
    args.extend(selection.iter().cloned());
    let mut env = req.build.env.clone();
    // Otherwise the results of an interrupted run are lost in Python's buffer.
    env.entry("PYTHONUNBUFFERED".into()).or_insert_with(|| "1".into());
    let log = build_path.join("meson-logs/testlog.json");
    let modified = || std::fs::metadata(&log).and_then(|m| m.modified()).ok();
    let before = modified();
    let mut cmd = Command::new(&meson);
    cmd.args(&args).current_dir(&req.build.workspace);
    let cap = run_cmd(&mut cmd, req.build.timeout, "meson test", None, &env, ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let testlog = std::fs::read_to_string(&log).ok().filter(|_| modified() != before);
    let mut tests = parse_meson_test(&stdout, testlog.as_deref());
    note_all_skipped(&mut tests);
    if cap.timed_out() {
        let mut cmd = Command::new(&meson);
        cmd.args(["test", "--list", "--no-rebuild", "-C"])
            .arg(build_path)
            .args(&selection)
            .current_dir(&req.build.workspace);
        let listed = run_cmd(&mut cmd, Duration::from_secs(20), "meson test --list", None, &env, ctx)?;
        let all: Vec<String> = clean_text(&listed.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .collect();
        let seen: Vec<String> = meson_results(&stdout).into_iter().map(|(name, _)| name).collect();
        let threads = meson_threads(test_args, &env);
        let (left, running) = unfinished_tests(&all, &seen, threads);
        // Names that do not match the list would accuse the wrong tests.
        if listed.success() && left + seen.len() == all.len() {
            let t = tests.get_or_insert_with(TestSummary::default);
            t.unfinished = left;
            t.running = running;
        }
    } else if tests.is_none() && cap.success() {
        let combined = format!("{stdout}\n{stderr}");
        if combined.contains("No tests defined") || combined.contains("No suitable tests defined") {
            tests = Some(TestSummary {
                nothing_ran: Some(no_tests_reason(
                    req.filter.as_deref(),
                    &[],
                    "meson.build defines none with test()",
                )),
                ..TestSummary::default()
            });
        }
    }
    Ok(RunnerOutput {
        tool: "meson",
        action: "meson test".into(),
        command: full_command(&meson, &args),
        cap,
        stdout,
        stderr,
        diagnostics: Vec::new(),
        tests,
        keep_program_output: false,
    })
}

fn meson_threads(test_args: &[String], env: &BTreeMap<String, String>) -> usize {
    let mut it = test_args.iter();
    while let Some(a) = it.next() {
        let value = match a.as_str() {
            "-j" | "--num-processes" => it.next().map(String::as_str),
            _ => a.strip_prefix("--num-processes=").or_else(|| a.strip_prefix("-j")),
        };
        if let Some(n) = value.and_then(|v| v.parse().ok()) {
            return n;
        }
    }
    ["MESON_TESTTHREADS", "MESON_NUM_PROCESSES"]
        .iter()
        .find_map(|k| env.get(*k).cloned().or_else(|| std::env::var(k).ok()))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(default_test_threads)
}

fn run_make_test(req: &CcTestRequest, args: &[String], ctx: &CallContext) -> Result<RunnerOutput, String> {
    if !has_makefile(&req.build.workspace) {
        return Err(format!("no Makefile in {}", req.build.workspace.display()));
    }
    let make = require_tool("make")?;
    let mut target = None;
    let mut found_empty = None;
    for name in ["test", "check"] {
        match probe_make_target(&make, name, &req.build, ctx)? {
            MakeTarget::Runs => {
                target = Some(name);
                break;
            }
            MakeTarget::Nothing => found_empty = found_empty.or(Some(name)),
            MakeTarget::Missing => {}
        }
    }
    let Some(target) = target else {
        return Err(match found_empty {
            Some(name) => format!(
                "no tests ran: `make {name}` has nothing to do (no recipe, or its result is already up to date)"
            ),
            None => "no tests ran: the Makefile has no `test` or `check` target".into(),
        });
    };
    let mut args_all = vec![target.to_string()];
    args_all.extend(args.iter().cloned());
    let mut cmd = Command::new(&make);
    cmd.args(&args_all).current_dir(&req.build.workspace);
    let action = format!("make {target}");
    let env = test_env(&req.build.env);
    let cap = run_cmd(&mut cmd, req.build.timeout, &action, None, &env, ctx)?;
    let stdout = clean_text(&cap.stdout);
    let stderr = clean_text(&cap.stderr);
    let mut diagnostics = parse_clang_diagnostics(&format!("{stdout}\n{stderr}"));
    absolutize_diagnostics(&mut diagnostics, &[req.build.workspace.as_path()]);
    Ok(RunnerOutput {
        tool: "make",
        action,
        command: full_command(&make, &args_all),
        cap,
        stdout,
        stderr,
        diagnostics,
        tests: None,
        keep_program_output: true,
    })
}

#[cfg(test)]
mod runner_tests {
    use super::*;

    fn test_request(ws: &Path) -> CcTestRequest {
        CcTestRequest {
            build: CcBuildRequest::bare(ws),
            build_first: true,
            filter: None,
        }
    }

    fn write(ws: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            std::fs::write(ws.join(name), text).unwrap();
        }
    }

    #[test]
    fn ctest_reports_missing_hung_and_undefined_behavior_tests() {
        if !have_tools(&["cmake", "ctest", "clang"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        write(
            ws,
            &[
                (
                    "CMakeLists.txt",
                    "cmake_minimum_required(VERSION 3.16)\nproject(p C)\nenable_testing()\nforeach(t good bad hang ub)\nadd_executable(${t} ${t}.c)\nadd_test(NAME ${t} COMMAND ${t})\nendforeach()\n",
                ),
                ("good.c", "int main(void) { return 0; }\n"),
                (
                    "bad.c",
                    "#include <stdio.h>\nint main(void) { for (int i = 0; i < 400; i++) printf(\"log line %d\\n\", i); puts(\"REAL CAUSE\"); return 1; }\n",
                ),
                ("hang.c", "#include <unistd.h>\nint main(void) { for (;;) sleep(1); }\n"),
                (
                    "ub.c",
                    "#include <limits.h>\nint main(int argc, char **argv) { (void)argv; volatile int x = INT_MAX; x = x + argc; return 0; }\n",
                ),
            ],
        );
        let ctx = CallContext::default();
        let mut req = test_request(ws);

        req.filter = Some("nothing_like_it".into());
        let rep = run_cc_test(&req, &ctx).unwrap();
        assert!(!rep.ok, "{rep:?}");
        assert!(
            rep.summary
                .contains("no tests matched filter `nothing_like_it`; available: good, bad, hang, ub"),
            "{}",
            rep.summary
        );

        req.filter = Some("^(good|bad)$".into());
        // `-j2` belongs to ctest, `-DX=1` to the configure step.
        req.build.extra_args = vec!["-j2".into(), "-DX=1".into()];
        let rep = run_cc_test(&req, &ctx).unwrap();
        assert!(rep.summary.contains("(1 failed, 1 passed)"), "{rep:?}");
        let message = &rep.tests.as_ref().unwrap().failures[0].message;
        assert!(
            message.contains("REAL CAUSE") && message.contains("bytes cut"),
            "{message}"
        );
        req.build.extra_args.clear();

        req.filter = Some("^(good|bad|hang)$".into());
        req.build_first = false;
        req.build.timeout = Duration::from_secs(2);
        let rep = run_cc_test(&req, &ctx).unwrap();
        assert!(
            rep.timed_out && rep.summary.contains("still running: hang"),
            "{}",
            rep.summary
        );

        req = test_request(ws);
        req.filter = Some("^ub$".into());
        req.build.sanitizers = vec!["undefined".into()];
        let rep = run_cc_test(&req, &ctx).unwrap();
        assert!(!rep.ok && rep.summary.contains("(1 failed, 0 passed)"), "{rep:?}");
    }

    #[test]
    fn ctest_without_enable_testing_is_not_a_success() {
        if !have_tools(&["cmake", "ctest"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            &[
                (
                    "CMakeLists.txt",
                    "cmake_minimum_required(VERSION 3.16)\nproject(p C)\nadd_executable(t t.c)\nadd_test(NAME t COMMAND t)\n",
                ),
                ("t.c", "int main(void) { return 1; }\n"),
            ],
        );
        let rep = run_cc_test(&test_request(tmp.path()), &CallContext::default()).unwrap();
        assert!(!rep.ok && rep.summary.contains("enable_testing()"), "{rep:?}");
    }

    #[test]
    fn make_needs_a_test_target_that_does_something() {
        if !have_tools(&["make"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        write(ws, &[("Makefile", "all:\n\t@true\n")]);
        let ctx = CallContext::default();
        let mut req = test_request(ws);
        let err = run_cc_test(&req, &ctx).unwrap_err();
        assert!(err.contains("no `test` or `check` target"), "{err}");
        std::fs::create_dir(ws.join("test")).unwrap();
        let err = run_cc_test(&req, &ctx).unwrap_err();
        assert!(err.contains("nothing to do"), "{err}");

        // A target that comes from an included file counts; parameters without effect are named.
        write(
            ws,
            &[
                ("Makefile", "all:\n\t@true\ninclude tests.mk\n"),
                ("tests.mk", "check:\n\t@echo ran everything\n"),
            ],
        );
        req.filter = Some("one".into());
        req.build.static_link = Some(true);
        let rep = run_cc_test(&req, &ctx).unwrap();
        assert!(rep.ok && rep.stdout.contains("ran everything"), "{rep:?}");
        for name in ["`filter`", "`static_link`"] {
            assert!(rep.warnings.iter().any(|w| w.starts_with(name)), "{name}: {rep:?}");
        }
    }

    #[test]
    fn meson_failures_are_counted_once_and_explained() {
        if !have_tools(&["meson", "ninja"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            &[
                (
                    "meson.build",
                    "project('m', 'c')\ntest('good', executable('good', 'good.c'))\ntest('bad', executable('bad', 'bad.c'))\ntest('hang', executable('hang', 'hang.c'), timeout: 0)\n",
                ),
                ("good.c", "int main(void) { return 0; }\n"),
                ("bad.c", "#include <assert.h>\nint main(void) { assert(1 == 2); }\n"),
                ("hang.c", "#include <unistd.h>\nint main(void) { for (int i = 0; i < 20; i++) sleep(1); }\n"),
            ],
        );
        let mut req = test_request(tmp.path());
        req.filter = Some("bad".into());
        let ctx = CallContext::default();
        let rep = run_cc_test(&req, &ctx).unwrap();
        let t = rep.tests.as_ref().unwrap();
        assert_eq!((t.failed, t.failures.len()), (1, 1), "{rep:?}");
        assert!(t.failures[0].message.contains("1 == 2"), "{rep:?}");

        req.filter = None;
        req.build_first = false;
        req.build.timeout = Duration::from_secs(4);
        let rep = run_cc_test(&req, &ctx).unwrap();
        assert!(
            // Older Meson leaves the project name out.
            rep.timed_out && (rep.summary.contains("running: m:hang") || rep.summary.contains("running: hang")),
            "{rep:?}"
        );
        assert!(rep.tests.unwrap().failures[0].message.contains("1 == 2"));
    }

    #[test]
    fn splits_configure_and_runner_arguments() {
        let split = |sys, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            split_test_args(sys, &args)
        };
        assert_eq!(
            split(
                BuildSystem::CMake,
                &["-j4", "-D", "A=1", "-DB=2", "-L", "fast", "--preset=dev"]
            ),
            (
                vec!["-D".into(), "A=1".into(), "-DB=2".into(), "--preset=dev".into()],
                vec!["-j4".into(), "-L".into(), "fast".into()]
            )
        );
        assert_eq!(
            split(BuildSystem::Meson, &["--suite", "unit", "-Dx=1"]),
            (vec!["-Dx=1".into()], vec!["--suite".into(), "unit".into()])
        );
    }
}
