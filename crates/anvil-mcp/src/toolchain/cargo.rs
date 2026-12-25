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

/// Directories of the packages whose targets were built, from Cargo's JSON messages.
fn cargo_package_dirs(stdout: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for line in stdout.lines().filter(|l| l.contains("\"compiler-artifact\"")) {
        let dir = serde_json::from_str::<Value>(line)
            .ok()
            .filter(|v| v["executable"].is_string())
            .and_then(|v| Some(Path::new(v["manifest_path"].as_str()?).parent()?.to_path_buf()));
        if let Some(dir) = dir.filter(|d| !out.contains(d)) {
            out.push(dir);
        }
    }
    out
}

/// Root of the Cargo workspace containing `dir`: rustc and panics report paths relative to it.
pub(super) fn cargo_root(dir: &Path) -> &Path {
    let manifests = || dir.ancestors().filter(|d| d.join("Cargo.toml").is_file());
    manifests()
        .find(|d| {
            std::fs::read_to_string(d.join("Cargo.toml"))
                .is_ok_and(|t| t.lines().any(|l| l.trim_start().starts_with("[workspace")))
        })
        .or_else(|| manifests().next())
        .unwrap_or(dir)
}

/// A test binary Cargo ran, with what it printed on stderr. Doctests have no `exe`.
#[derive(Default)]
struct RanBinary {
    exe: Option<PathBuf>,
    stderr: Vec<String>,
    /// `SIGABRT`, `exit status: 3`: how it ended, unless it was a plain test failure.
    crash: Option<String>,
}

fn ran_binaries(stderr: &str, root: &Path) -> Vec<RanBinary> {
    let mut out: Vec<RanBinary> = Vec::new();
    for line in stderr.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Running ") {
            if let Some((_, exe)) = rest.strip_suffix(')').and_then(|r| r.rsplit_once(" (")) {
                out.push(RanBinary {
                    exe: Some(root.join(exe)),
                    ..RanBinary::default()
                });
                continue;
            }
        }
        if t.starts_with("Doc-tests ") {
            out.push(RanBinary::default());
            continue;
        }
        // Cargo's closing list of failed targets.
        if t.starts_with("error: ") && (t.ends_with(" target failed:") || t.ends_with(" targets failed:")) {
            break;
        }
        let Some(last) = out.last_mut() else {
            continue;
        };
        if let Some(rest) = t.strip_prefix("process didn't exit successfully: ") {
            let status = rest.rsplit_once(" (").map_or("", |(_, s)| s.trim_end_matches(')'));
            if status != "exit status: 101" {
                // `signal: 6, SIGABRT: process abort signal`
                let name = status.strip_prefix("signal: ").and_then(|s| s.split_once(", "));
                let name = name.map_or(status, |(_, s)| s.split(':').next().unwrap_or(s));
                last.crash = Some(if name.is_empty() { "unknown status" } else { name }.to_string());
            }
        } else if !t.is_empty() && !t.starts_with("error: test failed") && t != "Caused by:" {
            last.stderr.push(line.to_string());
        }
    }
    out
}

/// Arguments after `--`, which go to the test binary.
fn harness_args(extra_args: &[String]) -> &[String] {
    match extra_args.iter().position(|a| a == "--") {
        Some(i) => &extra_args[i + 1..],
        None => &[],
    }
}

fn harness_threads(args: &[String], env: &BTreeMap<String, String>) -> usize {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--test-threads" {
            if let Some(n) = it.next().and_then(|n| n.parse().ok()) {
                return n;
            }
        } else if let Some(n) = a.strip_prefix("--test-threads=").and_then(|n| n.parse().ok()) {
            return n;
        }
    }
    env.get("RUST_TEST_THREADS")
        .cloned()
        .or_else(|| std::env::var("RUST_TEST_THREADS").ok())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(default_test_threads)
}

/// Names of the tests `exe` would run, in execution order (empty when it cannot tell).
fn list_tests(exe: &Path, req: &CargoRequest, ctx: &CallContext) -> Vec<String> {
    let mut cmd = Command::new(exe);
    cmd.args(req.test_filter.iter())
        .args(harness_args(&req.extra_args))
        .args(["--list", "--format", "terse"])
        .current_dir(&req.workspace);
    match run_cmd(&mut cmd, Duration::from_secs(10), "list tests", None, &req.env, ctx) {
        Ok(cap) if cap.success() => cap
            .stdout
            .lines()
            .filter_map(|l| l.strip_suffix(": test").map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Account for test binaries that never printed their result: name the test that crashed the
/// process, or the ones that were running when time ran out.
fn explain_interrupted(run: &mut LibtestRun, stderr: &str, req: &CargoRequest, timed_out: bool, ctx: &CallContext) {
    let binaries = ran_binaries(stderr, cargo_root(&req.workspace));
    let crashed: Vec<&RanBinary> = binaries.iter().filter(|b| b.crash.is_some()).collect();
    let threads = harness_threads(harness_args(&req.extra_args), &req.env);
    let mut crashes = Vec::new();
    let total = run.interrupted.len();
    for (i, part) in run.interrupted.iter().enumerate() {
        let hung = timed_out && i + 1 == total;
        let binary = if hung {
            binaries.last()
        } else if let Some(b) = crashed.get(i) {
            Some(*b)
        } else {
            binaries.iter().find(|_| binaries.len() == 1)
        };
        let all = match binary.and_then(|b| b.exe.as_deref()) {
            Some(exe) if !ctx.cancel.load(std::sync::atomic::Ordering::Relaxed) => list_tests(exe, req, ctx),
            _ => Vec::new(),
        };
        let (left, running) = if all.len() == part.expected as usize {
            unfinished_tests(&all, &part.seen, threads)
        } else {
            ((part.expected as usize).saturating_sub(part.seen.len()), Vec::new())
        };
        if hung {
            run.summary.unfinished += left;
            run.summary.running = running;
            continue;
        }
        let printed = binary.map(|b| b.stderr.join("\n")).unwrap_or_default();
        // `thread 'tests::deep' (123) has overflowed its stack`
        let culprit = printed
            .lines()
            .find(|l| l.contains("has overflowed its stack"))
            .and_then(|l| l.split('\'').nth(1))
            .map(str::to_string);
        let name = culprit.unwrap_or_else(|| match running.as_slice() {
            [] => "(unknown test)".to_string(),
            [one] => one.clone(),
            many => {
                let more = many.len().saturating_sub(5);
                let suffix = if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                };
                format!("one of: {}{suffix}", many[..many.len() - more].join(", "))
            }
        });
        let cause = binary
            .and_then(|b| b.crash.clone())
            .unwrap_or_else(|| "it exited in the middle of a test".into());
        let hint = if name.starts_with("one of: ") {
            "\nadd `--test-threads=1` after `--` in extra_args to find out which"
        } else {
            ""
        };
        let message = format!(
            "test process ended early ({cause}){hint}\n{}",
            clip_log(&printed, 1_000)
        );
        crashes.push(TestFailure::new(name, message.trim_end()));
        run.summary.failed += 1;
        run.summary.unfinished += left.saturating_sub(1);
    }
    if total > 0 {
        for f in &mut run.summary.failures {
            if f.message == NO_OUTPUT {
                f.message = "failed; the details were lost because the test process did not finish".into();
            }
        }
    }
    run.summary.failures.splice(0..0, crashes);
}

/// Make the paths of `tests` absolute. Backtrace frames are relative to the package.
fn absolutize_failures(tests: &mut TestSummary, bases: &[&Path], packages: &[PathBuf]) {
    for f in &mut tests.failures {
        if let Some(file) = &f.file {
            f.file = Some(absolutize(file, bases));
        }
        let own = f.file.as_deref().map(Path::new);
        let mut dirs: Vec<&Path> = packages.iter().map(PathBuf::as_path).collect();
        dirs.sort_by_key(|d| !own.is_some_and(|o| o.starts_with(d)));
        dirs.extend(bases);
        for frame in &mut f.backtrace {
            if let Some((function, loc)) = frame.strip_suffix(')').and_then(|r| r.rsplit_once(" (")) {
                let loc = loc.strip_prefix("./").unwrap_or(loc);
                *frame = format!("{function} ({})", absolutize_location(loc, &dirs));
            }
        }
    }
}

/// A successful run without a single test: a filter that matches nothing is a mistake to
/// report, while a crate without tests is only worth a warning.
fn note_empty_run(run: &mut LibtestRun, req: &CargoRequest, warnings: &mut Vec<String>) {
    let t = &mut run.summary;
    if t.passed + t.failed > 0 || t.unfinished > 0 {
        return;
    }
    if req.test_filter.is_none() && run.filtered_out == 0 {
        warnings.push("no test was executed, so nothing was verified".into());
        return;
    }
    let what = match &req.test_filter {
        Some(f) => format!("filter `{f}`"),
        None => "the filters in `extra_args`".into(),
    };
    t.nothing_ran = Some(if t.ignored > 0 {
        format!(
            "no tests ran: {what} only matched {} #[ignore] test(s) (run them with extra_args [\"--\", \"--ignored\"])",
            t.ignored
        )
    } else {
        format!("no tests matched {what} ({} test(s) available)", run.filtered_out)
    });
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
        "test" => {
            args.extend(["test".into(), "--message-format=json".into()]);
            // Without it Cargo stops at the first test binary that fails and the counts look
            // like the whole run.
            if !req.extra_args.iter().any(|a| a == "--no-fail-fast") {
                args.push("--no-fail-fast".into());
            }
        }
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
    let mut label = format!("cargo {}", req.action);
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
        // A file rustfmt cannot parse comes before those it would reformat.
        let mut diags = parse_rustc_text(&raw_stderr);
        diags.extend(parse_rustfmt_check(&raw_stdout, ctx.verbose));
        (diags, raw_stdout.clone())
    } else if req.action == "fmt" {
        (parse_rustc_text(&raw_stderr), raw_stdout.clone())
    } else {
        (Vec::new(), raw_stdout.clone())
    };
    let bases = [cargo_root(&req.workspace), req.workspace.as_path()];
    absolutize_diagnostics(&mut diagnostics, &bases);

    let mut tests = None;
    if req.action == "test" {
        if let Some(mut run) = parse_libtest_run(&plain_stdout, &raw_stderr) {
            if !cap.cancelled {
                explain_interrupted(&mut run, &raw_stderr, req, cap.timed_out(), ctx);
            }
            absolutize_failures(&mut run.summary, &bases, &cargo_package_dirs(&raw_stdout));
            let uncaptured = harness_args(&req.extra_args)
                .iter()
                .any(|a| a == "--nocapture" || a == "--no-capture");
            for f in run
                .summary
                .failures
                .iter_mut()
                .filter(|f| uncaptured && f.message == NO_OUTPUT)
            {
                f.message = "test failed (output not captured; see it with `verbose: true`)".into();
            }
            if cap.success() {
                note_empty_run(&mut run, req, &mut warnings);
            }
            tests = Some(run.summary);
        } else if cap.timed_out() && !raw_stderr.contains(" Running ") {
            warnings.push("timed out while still compiling: no test had started".into());
        }
        if req.extra_args.iter().any(|a| a == "--no-run") {
            label.push_str(" --no-run");
        }
    }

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

#[cfg(test)]
mod cargo_tests {
    use super::*;

    fn package(dir: &Path, name: &str, lib: &str) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        // A package on its own must not join a workspace above the temporary directory.
        let member = dir.parent().is_some_and(|p| p.join("Cargo.toml").is_file());
        let root = if member { "" } else { "[workspace]\n" };
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{root}"),
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), lib).unwrap();
    }

    fn test_request(ws: &Path) -> CargoRequest {
        CargoRequest {
            action: "test".into(),
            workspace: ws.to_path_buf(),
            release: false,
            package: None,
            test_filter: None,
            extra_args: Vec::new(),
            env: BTreeMap::from([
                ("CARGO_TARGET_DIR".into(), ws.join("target").display().to_string()),
                ("RUST_BACKTRACE".into(), "0".into()),
            ]),
            timeout: Duration::from_secs(120),
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn names_the_tests_that_crash_or_hang() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        package(
            tmp.path(),
            "crashy",
            r#"
            #[test] fn fails() { assert_eq!(1, 2, "simple failure"); }
            #[test] fn passes() {}
            #[test] #[ignore] fn overflow() { fn f(n: u64) -> u64 { let a = [n; 1000]; if n == u64::MAX { 0 } else { f(n + 1) + a[(n % 1000) as usize] } } println!("{}", f(0)); }
            #[test] #[ignore] fn stuck() { loop { std::thread::sleep(std::time::Duration::from_secs(1)); } }
            #[test] #[ignore] fn quits() { std::process::exit(0); }
            "#,
        );
        let ctx = CallContext::default();
        let mut req = test_request(tmp.path());

        req.extra_args = args(&[
            "--lib",
            "--",
            "--include-ignored",
            "--skip",
            "stuck",
            "--skip",
            "quits",
            "--test-threads=1",
        ]);
        let rep = run_cargo(&req, &ctx).unwrap();
        let t = rep.tests.as_ref().unwrap();
        assert_eq!((t.passed, t.failed, t.unfinished), (0, 2, 1), "{rep:?}");
        assert!(
            rep.summary.contains("overflow: test process ended early (SIGABRT)"),
            "{}",
            rep.summary
        );
        assert!(t.failures[0].message.contains("overflowed its stack"), "{rep:?}");

        // Exit code 0 in the middle of the run is not a success.
        req.extra_args = args(&["--lib", "--", "--ignored", "quits"]);
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(!rep.ok && rep.summary.contains("First failure: quits"), "{rep:?}");

        req.extra_args = args(&[
            "--lib",
            "--",
            "--include-ignored",
            "--skip",
            "overflow",
            "--skip",
            "quits",
        ]);
        req.timeout = Duration::from_secs(3);
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(rep.timed_out, "{rep:?}");
        assert!(
            rep.summary
                .contains("(1 failed, 1 passed until then); still running: stuck."),
            "{}",
            rep.summary
        );
    }

    #[test]
    fn covers_every_target_and_reports_absolute_paths() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        let app = ws.join("app");
        package(
            &app,
            "app",
            "pub fn open(v: Option<i32>) -> i32 { v.unwrap() }\n#[test]\nfn unit() {\n    open(None);\n}\n",
        );
        std::fs::create_dir(app.join("tests")).unwrap();
        std::fs::write(
            app.join("tests/integ.rs"),
            "#[test]\nfn integ() { panic!(\"broken\"); }\n",
        )
        .unwrap();
        let ctx = CallContext::default();
        let mut req = test_request(ws);
        req.workspace = app.clone();
        req.env.insert("RUST_BACKTRACE".into(), "1".into());
        let rep = run_cargo(&req, &ctx).unwrap();
        // Without --no-fail-fast Cargo would stop after the unit tests.
        assert!(rep.summary.contains("(2 failed, 0 passed)"), "{}", rep.summary);
        let unit = &rep.tests.as_ref().unwrap().failures[0];
        let lib = app.join("src/lib.rs").display().to_string();
        assert_eq!(
            (unit.file.as_deref(), unit.line),
            (Some(lib.as_str()), Some(1)),
            "{unit:?}"
        );
        assert_eq!(unit.backtrace.len(), 2, "{unit:?}");
        assert!(unit.backtrace[1].contains(&format!("{lib}:4")), "{unit:?}");

        // `--quiet` prints no test names except in the closing list.
        req.extra_args = args(&["-q"]);
        let rep = run_cargo(&req, &ctx).unwrap();
        assert_eq!(rep.tests.unwrap().failures.len(), 2);
        // Uncaptured panics are only on stderr.
        req.extra_args = args(&["--", "--nocapture"]);
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(rep.tests.unwrap().failures[1].message.contains("broken"));
    }

    #[test]
    fn a_filter_that_matches_nothing_fails_but_an_empty_crate_does_not() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        package(
            tmp.path(),
            "few",
            "#[test] fn one() {}\n#[test] #[ignore] fn slow() {}\n",
        );
        let ctx = CallContext::default();
        let mut req = test_request(tmp.path());
        req.test_filter = Some("typo".into());
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(!rep.ok, "{rep:?}");
        assert!(
            rep.summary
                .contains("no tests matched filter `typo` (2 test(s) available)"),
            "{}",
            rep.summary
        );
        req.test_filter = Some("slow".into());
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(!rep.ok && rep.summary.contains("#[ignore]"), "{}", rep.summary);

        std::fs::write(tmp.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        req.test_filter = None;
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(rep.ok && rep.summary.contains("ran no tests"), "{rep:?}");
        assert!(
            rep.warnings.iter().any(|w| w.contains("nothing was verified")),
            "{rep:?}"
        );
    }
}
