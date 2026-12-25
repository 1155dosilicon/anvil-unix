//! `rust_cargo`.

use std::cell::OnceCell;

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
#[derive(Clone, Default)]
struct RanBinary {
    exe: Option<PathBuf>,
    stderr: Vec<String>,
    /// `SIGABRT`, `exit status: 3`: how it ended, unless it was a plain test failure.
    crash: Option<String>,
    /// The option that Cargo gave to run its target again, when it failed: `-p app --lib`.
    failed: Option<String>,
}

/// Read a word that Cargo quoted for a shell. Returns it with the text from its end on: a space or
/// the closing backtick. A quoted value, such as the description of a package in a variable, may
/// contain both, and line breaks.
fn quoted_word(text: &str) -> Option<(String, &str)> {
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\'' => quoted = !quoted,
            _ if quoted => word.push(c),
            ' ' | '`' => return Some((word, &text[at..])),
            '\\' => word.push(chars.next()?.1),
            _ => word.push(c),
        }
    }
    None
}

/// Read a command that Cargo printed between backticks, from after the first one. Returns the
/// test binary it runs, if any, and the text that follows.
fn read_command<'a>(text: &'a str, cwd: &Path, artifacts: &[TestArtifact]) -> Option<(Option<PathBuf>, &'a str)> {
    let mut left = text;
    // Variables, with `-vv`.
    while let Some((key, _)) = left.split_once('=') {
        if key.is_empty() || key.contains(['/', ' ', '`', '\'', '\n']) {
            break;
        }
        left = quoted_word(left)?.1.strip_prefix(' ')?;
    }
    // Cargo does not quote the program.
    let ends = |rest: &&str| rest.starts_with([' ', '`']);
    let mut exe = None;
    for a in artifacts {
        if let Some(rest) = left.strip_prefix(a.exe.to_string_lossy().as_ref()).filter(ends) {
            (exe, left) = (Some(a.exe.clone()), rest);
            break;
        }
    }
    loop {
        if let Some(rest) = left.strip_prefix('`') {
            return Some((exe, rest));
        }
        let (word, rest) = quoted_word(left.strip_prefix(' ').unwrap_or(left))?;
        left = rest;
        // With `target.runner`, the binary is an argument of another program.
        let word = cwd.join(word);
        if exe.is_none() && artifacts.iter().any(|a| a.exe == word) {
            exe = Some(word);
        }
    }
}

/// `SIGABRT`, `exit status: 3`: how a process ended, from `(signal: 6, SIGABRT: process abort
/// signal)`. `None` for the status of a plain test failure.
fn crash_status(text: &str) -> Option<String> {
    let status = text.trim_start_matches('(').trim_end_matches(')');
    if status == "exit status: 101" {
        return None;
    }
    let name = status.strip_prefix("signal: ").and_then(|s| s.split_once(", "));
    let name = name.map_or(status, |(_, s)| s.split(':').next().unwrap_or(s));
    Some(if name.is_empty() { "unknown status" } else { name }.to_string())
}

const ENDED: &str = "process didn't exit successfully: ";

/// Read `process didn't exit successfully: `command` (status)`, given from the command on. Returns
/// how the process ended, unless it was a plain test failure, and the text that follows. A command
/// other than that of `exe` was printed by a test: it gives no status.
fn read_end<'a>(
    text: &'a str,
    exe: &mut Option<PathBuf>,
    cwd: &Path,
    artifacts: &[TestArtifact],
) -> (Option<String>, &'a str) {
    let command = text.strip_prefix('`').and_then(|t| read_command(t, cwd, artifacts));
    let (line, after) = {
        let rest = command.as_ref().map_or(text, |c| c.1);
        rest.split_once('\n').unwrap_or((rest, ""))
    };
    let Some((ended, _)) = command else {
        return (
            crash_status(line.trim_end().rsplit_once(" (").map_or("", |(_, s)| s)),
            after,
        );
    };
    let own = match (&ended, &exe) {
        (Some(ended), Some(exe)) => same_file(ended, exe),
        (None, Some(_)) => artifacts.is_empty(),
        (_, None) => true,
    };
    if !own {
        return (None, after);
    }
    *exe = ended.or(exe.take());
    (crash_status(line.trim()), after)
}

/// The option that selects the target, from ``error: test failed, to rerun pass `-p app --lib` ``.
fn rerun_option(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("error: test failed, to rerun pass ")?;
    Some(rest.trim_matches(['`', '\'']))
}

/// The test binaries that failed in a `--quiet` run, which does not show those it starts.
fn quiet_failures(stderr: &str, cwd: &Path, artifacts: &[TestArtifact]) -> Vec<RanBinary> {
    let mut out: Vec<RanBinary> = Vec::new();
    let mut printed: Vec<String> = Vec::new();
    let mut left = stderr;
    while !left.is_empty() {
        let (line, after) = left.split_once('\n').unwrap_or((left, ""));
        let text = line.trim_start();
        if let Some(option) = rerun_option(line) {
            // Packages may have targets of the same name; a crash tells which one it was below.
            let mut named = artifacts.iter().filter(|a| a.is_selected_by(option));
            let exe = named.next().filter(|_| named.next().is_none()).map(|a| a.exe.clone());
            out.push(RanBinary {
                exe,
                stderr: std::mem::take(&mut printed),
                failed: Some(option.to_string()),
                crash: None,
            });
        } else if let Some(last) = out.last_mut().filter(|_| printed.is_empty() && text.starts_with(ENDED)) {
            let end = &left[line.len() - text.len() + ENDED.len()..];
            (last.crash, left) = read_end(end, &mut last.exe, cwd, artifacts);
            continue;
        } else if !text.is_empty() && text.trim_end() != "Caused by:" {
            printed.push(line.to_string());
        }
        left = after;
    }
    out
}

/// `cwd` is where Cargo ran: it prints paths relative to it. `artifacts` tell the test binaries
/// from the other commands that `--verbose` shows.
fn ran_binaries(stderr: &str, cwd: &Path, artifacts: &[TestArtifact]) -> Vec<RanBinary> {
    let mut out: Vec<RanBinary> = Vec::new();
    let mut left = stderr;
    while !left.is_empty() {
        let (line, after) = left.split_once('\n').unwrap_or((left, ""));
        let text = &left[line.len() - line.trim_start().len()..];
        left = after;
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Running ") {
            let exe = rest.strip_suffix(')').and_then(|r| r.rsplit_once(" ("));
            // A test may print such a line, too.
            let exe = exe.map(|(_, exe)| cwd.join(exe));
            let exe = exe.filter(|e| artifacts.iter().any(|a| a.exe == *e) || e.is_file());
            if exe.is_some() {
                out.push(RanBinary {
                    exe,
                    ..RanBinary::default()
                });
                continue;
            }
        }
        // `--verbose` shows the command instead, which may go on in the next lines.
        let read = |t| read_command(t, cwd, artifacts);
        if let Some((exe, rest)) = text.strip_prefix("Running `").and_then(read) {
            let of_doctests = out.last().is_some_and(|b| b.exe.is_none() && b.stderr.is_empty());
            if exe.is_some() || of_doctests {
                left = rest.split_once('\n').map_or("", |(_, after)| after);
                if exe.is_some() {
                    out.push(RanBinary {
                        exe,
                        ..RanBinary::default()
                    });
                }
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
        if t.starts_with(ENDED) {
            let (crash, after) = read_end(&text[ENDED.len()..], &mut last.exe, cwd, artifacts);
            last.crash = crash.or(last.crash.take());
            left = after;
        } else if let Some(option) = rerun_option(t) {
            // Not that of another run, started by a test.
            let own =
                |a: &TestArtifact| last.exe.as_ref().is_some_and(|e| same_file(e, &a.exe)) && a.is_selected_by(option);
            if artifacts.iter().any(own) {
                last.failed = Some(option.to_string());
            }
        } else if !t.is_empty() && !t.starts_with("error: test failed") && t != "Caused by:" {
            last.stderr.push(line.to_string());
        }
    }
    out
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// A test executable from Cargo's JSON messages, which `--quiet` does not silence.
struct TestArtifact {
    exe: PathBuf,
    name: String,
    /// `test`, `bench`, `bin`, `example`, or a kind of library.
    kind: String,
    manifest: PathBuf,
    /// Empty when unknown.
    package: String,
}

/// The name in a package id: `path+file:///w/app#0.1.0`, `path+file:///w/dir#app@0.1.0` or, before
/// Cargo 1.77, `app 0.1.0 (path+file:///w/app)`.
fn package_name(id: &str) -> &str {
    let Some((source, version)) = id.rsplit_once('#') else {
        return id.split_once(' ').map_or("", |(name, _)| name);
    };
    match version.split_once('@') {
        Some((name, _)) => name,
        None => source.rsplit('/').next().unwrap_or(""),
    }
}

fn test_artifacts(stdout: &str) -> Vec<TestArtifact> {
    stdout
        .lines()
        .filter(|l| l.contains("\"compiler-artifact\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["profile"]["test"] == true)
        .filter_map(|v| {
            Some(TestArtifact {
                exe: v["executable"].as_str()?.into(),
                name: v["target"]["name"].as_str()?.into(),
                kind: v["target"]["kind"][0].as_str()?.into(),
                manifest: v["manifest_path"].as_str()?.into(),
                package: package_name(v["package_id"].as_str().unwrap_or("")).into(),
            })
        })
        .collect()
}

impl TestArtifact {
    fn is_lib(&self) -> bool {
        !matches!(self.kind.as_str(), "test" | "bench" | "bin" | "example")
    }

    /// `--lib`, `--test name`: the option of Cargo that selects this target.
    fn option(&self) -> String {
        if self.is_lib() {
            "--lib".into()
        } else {
            format!("--{} {}", self.kind, self.name)
        }
    }

    /// `option` may also select the package: `-p app --lib`.
    fn is_selected_by(&self, option: &str) -> bool {
        let own = self.option();
        let Some(before) = option.strip_suffix(own.as_str()) else {
            return false;
        };
        match before.trim_end().strip_prefix("-p ") {
            Some(package) if before.ends_with(' ') => {
                self.package.is_empty() || package.split('@').next() == Some(self.package.as_str())
            }
            _ => before.is_empty() || before.ends_with(' '),
        }
    }

    /// Whether the manifest gives this target `harness = false`.
    fn has_own_harness(&self) -> bool {
        let text = std::fs::read_to_string(&self.manifest).unwrap_or_default();
        let section = if self.is_lib() {
            "[lib]".to_string()
        } else {
            format!("[[{}]]", self.kind)
        };
        // One table at a time, from its header to the next one.
        let (mut here, mut named, mut off) = (false, false, false);
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                here = line.starts_with(&section);
                (named, off) = (self.is_lib(), false);
            } else if let Some((key, value)) = line.split_once('=').filter(|_| here) {
                let value = value.split('#').next().unwrap_or("").trim();
                match key.trim() {
                    "name" => named |= value.trim_matches(['"', '\'']) == self.name,
                    "harness" => off = value == "false",
                    _ => {}
                }
            }
            if named && off {
                return true;
            }
        }
        false
    }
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
        .arg("--list")
        .current_dir(&req.workspace);
    match run_cmd(&mut cmd, Duration::from_secs(10), "list tests", None, &req.env, ctx) {
        Ok(cap) if cap.success() => cap
            .stdout
            .lines()
            .filter_map(|l| l.strip_suffix(": test").or_else(|| l.strip_suffix(": benchmark")))
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether `part` announced as many tests as there are in `all`.
fn same_size(part: &InterruptedRun, all: &[String]) -> bool {
    !all.is_empty() && all.len() == part.expected as usize
}

/// Which binary each interrupted block belongs to.
enum Origin {
    /// Index in the list of binaries, unless unknown.
    Crashed(Option<usize>),
    Hung(Option<usize>),
    /// Not known to be a test binary cut short: text printed by a test (`--nocapture`), or a
    /// program with a format of its own.
    Unknown,
}

/// The block that `all` tests of a binary printed: one of the same size, better with their names.
fn best_match(parts: &[&InterruptedRun], all: &[String]) -> Option<usize> {
    let named = |p: &InterruptedRun| p.seen.iter().any(|t| all.contains(t));
    parts
        .iter()
        .position(|p| same_size(p, all) && named(p))
        .or_else(|| parts.iter().position(|p| same_size(p, all)))
}

/// The block of the last binary, the only one that was running when time ran out, unless it had
/// printed none. What follows that block was printed by a test.
fn hung_block<'a>(run: &LibtestRun, binaries: &[RanBinary], tests_of: &dyn Fn(usize) -> &'a [String]) -> Option<usize> {
    let parts = &run.interrupted;
    let newest = parts.len().checked_sub(1)?;
    let Some(last) = binaries.len().checked_sub(1) else {
        return Some(newest);
    };
    let all = tests_of(last);
    let fits: Vec<usize> = (0..parts.len()).filter(|&i| same_size(&parts[i], all)).collect();
    if fits.is_empty() {
        // It cannot list its tests, as doctests. The binaries that crashed before it came first.
        let mut next = 0;
        for b in (0..last).filter(|&b| binaries[b].crash.is_some()) {
            let at = parts[next..].iter().position(|p| same_size(p, tests_of(b)));
            next += at.map_or(0, |at| at + 1);
        }
        return (next < parts.len()).then_some(newest);
    }
    if fits.len() == 1 {
        return Some(fits[0]);
    }
    // Skip the blocks of the earlier binaries of this size that never gave a result.
    let doctest = |seen: &[String]| seen.iter().any(|t| t.contains(" (line "));
    let started = (0..last).filter(|&b| tests_of(b).len() == all.len()).count();
    let finished = run
        .completed
        .iter()
        .filter(|(n, seen)| *n as usize == all.len() && !doctest(seen))
        .count();
    let left = &fits[started.saturating_sub(finished).min(fits.len() - 1)..];
    let named = left.iter().find(|&&i| parts[i].seen.iter().any(|t| all.contains(t)));
    Some(*named.unwrap_or(&left[0]))
}

/// Find out where the blocks without a result come from. A run that exited with 0 only counts
/// as cut short when a binary proves it: libtest lists exactly the tests that were announced.
fn trace_interrupted<'a>(
    run: &LibtestRun,
    binaries: &[RanBinary],
    end: &Captured,
    tests_of: &dyn Fn(usize) -> &'a [String],
) -> Vec<Origin> {
    let parts = &run.interrupted;
    let mut origins: Vec<Origin> = parts.iter().map(|_| Origin::Unknown).collect();
    // The result line of a complete run may be in the part of the output that was dropped.
    if parts.is_empty() || (end.success() && end.stdout_omitted > 0) {
        return origins;
    }
    let mut used = vec![false; binaries.len()];
    let mut todo: Vec<usize> = (0..parts.len()).collect();

    if end.timed_out() {
        let last = binaries.len().checked_sub(1);
        if let Some(hung) = hung_block(run, binaries, tests_of) {
            origins[hung] = Origin::Hung(last);
            todo.truncate(hung);
        }
        if let Some(b) = last {
            used[b] = true;
        }
    }
    let crashed: Vec<usize> = (0..binaries.len()).filter(|&b| binaries[b].crash.is_some()).collect();
    for &b in &crashed {
        let open: Vec<&InterruptedRun> = todo.iter().map(|&i| &parts[i]).collect();
        if let Some(at) = best_match(&open, tests_of(b)).filter(|_| !used[b]) {
            origins[todo.remove(at)] = Origin::Crashed(Some(b));
            used[b] = true;
        }
    }
    // The others exited by themselves. As many binaries of a size as results of that size: all
    // of them finished, so a block without a result was printed by a test.
    let doctest = |seen: &[String]| seen.iter().any(|t| t.contains(" (line "));
    let others = || (0..binaries.len()).filter(|&b| binaries[b].crash.is_none());
    // Of several candidates, first those whose tests appear in no result.
    for (b, sure) in others().map(|b| (b, true)).chain(others().map(|b| (b, false))) {
        if used[b] || todo.is_empty() {
            continue;
        }
        let all = tests_of(b);
        let same: Vec<usize> = (0..binaries.len())
            .filter(|&o| !used[o] && !all.is_empty() && tests_of(o).len() == all.len())
            .collect();
        let finished: Vec<&Vec<String>> = run
            .completed
            .iter()
            .filter(|(total, seen)| *total as usize == all.len() && !doctest(seen))
            .map(|(_, seen)| seen)
            .collect();
        let named_result = finished.iter().any(|seen| seen.iter().any(|t| all.contains(t)));
        if same.len() <= finished.len() || (sure && named_result) {
            continue;
        }
        let open: Vec<&InterruptedRun> = todo.iter().map(|&i| &parts[i]).collect();
        if let Some(at) = best_match(&open, all) {
            origins[todo.remove(at)] = Origin::Crashed(Some(b));
            used[b] = true;
        }
    }
    // Binaries that did crash but cannot list their tests.
    for (i, b) in todo.into_iter().zip(crashed.into_iter().filter(|&b| !used[b])) {
        origins[i] = Origin::Crashed(Some(b));
    }
    origins
}

/// Account for test binaries that never printed their result: name the test that crashed the
/// process, or the ones that were running when time ran out. Returns how many binaries ended
/// early, not counting the one that was still running, and those of them that are known.
fn explain_interrupted(
    run: &mut LibtestRun,
    binaries: &[RanBinary],
    req: &CargoRequest,
    end: &Captured,
    ctx: &CallContext,
) -> (usize, Vec<PathBuf>) {
    let lists: Vec<OnceCell<Vec<String>>> = binaries.iter().map(|_| OnceCell::new()).collect();
    let tests_of = |b: usize| {
        let list = || match binaries[b].exe.as_deref() {
            Some(exe) if !ctx.cancel.load(std::sync::atomic::Ordering::Relaxed) => list_tests(exe, req, ctx),
            _ => Vec::new(),
        };
        lists[b].get_or_init(list).as_slice()
    };
    let origins = trace_interrupted(run, binaries, end, &tests_of);
    let threads = harness_threads(harness_args(&req.extra_args), &req.env);
    let mut crashes = Vec::new();
    let mut explained = 0;
    let known = origins.iter().filter_map(|o| match *o {
        Origin::Crashed(Some(b)) => binaries[b].exe.clone(),
        _ => None,
    });
    let known = known.collect();
    let parts = std::mem::take(&mut run.interrupted);
    // Count again only what turns out to belong to a test binary.
    let mut failures: Vec<TestFailure> = parts.iter().flat_map(|p| run.discard(p)).collect();
    let mut failed = |run: &mut LibtestRun, name: &str| {
        let details = failures
            .iter()
            .position(|f| f.name == name)
            .map(|at| failures.remove(at));
        run.summary.failed += 1;
        run.summary
            .failures
            .push(details.unwrap_or_else(|| TestFailure::new(name, NO_OUTPUT)));
    };
    let ended = origins.iter().filter(|o| !matches!(o, Origin::Unknown)).count();
    // Lines of a program with its own format, not of a test: some target gave no result.
    let foreign_failures = !end.success() && binaries.len() > run.completed.len() + ended;
    for (i, origin) in origins.iter().enumerate() {
        let part = &parts[i];
        let (binary, hung) = match *origin {
            Origin::Unknown => {
                for name in part.failed.iter().filter(|_| foreign_failures) {
                    failed(run, name);
                }
                continue;
            }
            Origin::Crashed(b) => (b, false),
            Origin::Hung(b) => (b, true),
        };
        let all = binary.map(tests_of).unwrap_or_default();
        let (left, running) = if same_size(part, all) && part.seen.len() == part.reported() {
            // Blocks printed by its tests may have taken some of its results.
            let printed = origins[i + 1..]
                .iter()
                .take_while(|o| matches!(o, Origin::Unknown))
                .count();
            let mut seen: Vec<String> = Vec::new();
            for from in &parts[i..=i + printed] {
                for name in &from.seen {
                    let own = all.contains(name) && !seen.contains(name);
                    if from.failed.contains(name) {
                        if own || (foreign_failures && std::ptr::eq(from, part)) {
                            failed(run, name);
                        }
                    } else if own && from.ignored.contains(name) {
                        run.summary.ignored += 1;
                    } else if own {
                        run.summary.passed += 1;
                    }
                    if own {
                        seen.push(name.clone());
                    }
                }
            }
            unfinished_tests(all, &seen, threads)
        } else {
            // Without names (`--quiet`) or a list to check them against, take it as it is.
            run.summary.passed += part.counts.0;
            run.summary.ignored += part.counts.2;
            for name in &part.failed {
                failed(run, name);
            }
            ((part.expected as usize).saturating_sub(part.reported()), Vec::new())
        };
        if hung {
            run.summary.unfinished += left;
            run.summary.running = running;
            continue;
        }
        explained += 1;
        if left == 0 && part.counts.1 > 0 {
            // Every test reported, and the failure is already in the summary.
            continue;
        }
        let binary = binary.map(|b| &binaries[b]);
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
    if explained > 0 || end.timed_out() {
        for f in &mut run.summary.failures {
            if f.message == NO_OUTPUT {
                f.message = "failed; the details were lost because the test process did not finish".into();
            }
        }
    }
    run.summary.failures.splice(0..0, crashes);
    (explained, known)
}

/// Warning for the targets whose failure may not show in the failed tests: programs with `harness =
/// false`, unless they ended like a standard test binary and `all_reported` a standard result, and
/// binaries that crashed outside the tests in `known`. Which target printed a result is not known.
fn failed_targets(
    failures: &[RanBinary],
    known: &[PathBuf],
    all_reported: bool,
    artifacts: &[TestArtifact],
) -> Option<String> {
    let mut names = Vec::new();
    for b in failures {
        let Some(option) = &b.failed else {
            continue;
        };
        let Some(a) = artifacts
            .iter()
            .find(|a| b.exe.as_ref().is_some_and(|e| same_file(e, &a.exe)))
        else {
            continue;
        };
        let missed = b.crash.is_some() || (a.has_own_harness() && !all_reported);
        if !missed || known.iter().any(|k| same_file(k, &a.exe)) {
            continue;
        }
        let status = b.crash.as_deref().unwrap_or("exit status: 101");
        names.push(format!("`{option}` ({status})"));
    }
    (!names.is_empty()).then(|| {
        format!(
            "test target(s) that failed, for reasons that may be missing from the failed tests: {}",
            super::cc_test::name_list(&names)
        )
    })
}

/// Warning for targets that ran without printing a standard `test result:` line. `reported` is
/// the number of blocks that were read; `binaries` is empty when Cargo did not list them.
fn uncounted_targets(
    binaries: &[RanBinary],
    reported: usize,
    end: &Captured,
    artifacts: &[TestArtifact],
    args: &[String],
) -> Option<String> {
    let has = |flags: &[&str]| args.iter().any(|a| flags.contains(&a.as_str()));
    if end.cancelled || has(&["--no-run", "--list", "--help", "-h"]) {
        return None;
    }
    if binaries.is_empty() {
        // `--quiet`: whether there were doctests, one more block per library, is not known.
        let libs = artifacts.iter().filter(|a| a.is_lib()).count();
        let own: Vec<String> = artifacts
            .iter()
            .filter(|a| a.has_own_harness())
            .map(|a| format!("`{}`", a.name))
            .collect();
        let doubt = end.success() && !own.is_empty() && reported < artifacts.len() + libs;
        return doubt.then(|| {
            format!(
                "{} ran with `harness = false`: cases reported in a format of its own are not counted here",
                own.join(", ")
            )
        });
    }
    // The last target may have been compiling its doctests, or about to start, when time ran out.
    let ran = binaries.len() - usize::from(end.timed_out());
    let missing = ran.saturating_sub(reported);
    (missing > 0).then(|| {
        let result = if end.success() {
            " (Cargo reported no failure)"
        } else {
            ""
        };
        format!(
            "{missing} of the {} test target(s) that ran printed no standard test result, as those with `harness = false` may do: their cases are not counted here{result}",
            binaries.len()
        )
    })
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
        let packages = cargo_package_dirs(&raw_stdout);
        let artifacts = test_artifacts(&raw_stdout);
        let ran = ran_binaries(&raw_stderr, &req.workspace, &artifacts);
        let quiet_failed = if ran.is_empty() && !cap.success() {
            quiet_failures(&raw_stderr, &req.workspace, &artifacts)
        } else {
            Vec::new()
        };
        let (mut reported, mut known) = (0, Vec::new());
        let parsed = parse_libtest_run(&plain_stdout, &raw_stderr).map(|mut run| {
            if cap.success() {
                let foreign = run.discard_failures();
                if foreign > 0 {
                    warnings.push(format!(
                        "{foreign} failure(s) in the output are not from this run: cargo exited with 0, so a test printed them"
                    ));
                }
            }
            reported = run.completed.len();
            if !cap.cancelled {
                let quiet = ran.is_empty() && !run.interrupted.is_empty();
                let crash_of = |exe: &Path| {
                    let crashed = quiet_failed.iter().filter(|b| b.crash.is_some());
                    crashed.into_iter().find(|b| b.exe.as_deref() == Some(exe)).cloned()
                };
                let from_json: Vec<RanBinary> = if !quiet {
                    Vec::new()
                } else if cap.timed_out() {
                    // The one that hung is not known, and must be the last.
                    quiet_failed.iter().cloned().chain([RanBinary::default()]).collect()
                } else {
                    // Not in the order they ran, which matters to tell the one that hung.
                    let binary = |a: &TestArtifact| {
                        crash_of(&a.exe).unwrap_or_else(|| RanBinary {
                            exe: Some(a.exe.clone()),
                            ..RanBinary::default()
                        })
                    };
                    artifacts.iter().map(binary).collect()
                };
                let binaries = if quiet { &from_json } else { &ran };
                let (explained, crashed) = explain_interrupted(&mut run, binaries, req, &cap, ctx);
                reported += explained;
                known = crashed;
            }
            run
        });
        let uncounted = uncounted_targets(&ran, reported, &cap, &artifacts, &args);
        if let Some(mut run) = parsed {
            absolutize_failures(&mut run.summary, &bases, &packages);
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
            let t = &run.summary;
            let nothing_counted = t.passed + t.failed == 0 && t.unfinished == 0;
            if uncounted.is_some() && nothing_counted && !cap.timed_out() {
                // "No tests ran" would be false: some target ran, with tests of its own or not.
                if let Some(f) = req.test_filter.as_ref().filter(|_| cap.success()) {
                    warnings.push(format!("no standard test ran with the filter `{f}`"));
                }
            } else {
                if cap.success() {
                    note_empty_run(&mut run, req, &mut warnings);
                }
                tests = Some(run.summary);
            }
        } else if cap.timed_out() && ran.is_empty() {
            warnings.push("timed out while still compiling: no test had started".into());
        }
        warnings.extend(uncounted);
        if !cap.success() && !cap.cancelled {
            let all_reported = if ran.is_empty() {
                // `--quiet`: each library may give one more result, for its doctests.
                let libs = artifacts.iter().filter(|a| a.is_lib()).count();
                !cap.timed_out() && reported >= artifacts.len() + libs
            } else {
                reported + usize::from(cap.timed_out()) >= ran.len()
            };
            let failures = if ran.is_empty() { &quiet_failed } else { &ran };
            warnings.extend(failed_targets(failures, &known, all_reported, &artifacts));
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

    /// `--verbose` shows the command of each test binary instead of its target.
    #[test]
    fn verbose_does_not_hide_binaries_that_end_early() {
        if !have_tools(&["cargo"]) {
            return;
        }
        // Both the path and the description, which `-vv` prints, need quotes.
        let tmp = tempfile::Builder::new().prefix("it's `a` =b").tempdir().unwrap();
        let ws = tmp.path();
        let lib = "/// ```\n/// assert_eq!(v::two(), 2);\n/// ```\npub fn two() -> i32 { 2 }\n#[test] fn good() {}\n";
        package(ws, "v", lib);
        let manifest = std::fs::read_to_string(ws.join("Cargo.toml")).unwrap();
        let described = "[package]\ndescription = \"it's `x`\\n  Running `y` (z)\\nend\"\n";
        assert!(manifest.contains("[package]\n"));
        std::fs::write(ws.join("Cargo.toml"), manifest.replacen("[package]\n", described, 1)).unwrap();
        std::fs::create_dir(ws.join("tests")).unwrap();
        let test = |name: &str, text: &str| std::fs::write(ws.join("tests").join(name), text).unwrap();
        test("aborts.rs", "#[test] fn boom() { std::process::abort() }\n");
        test("exits.rs", "#[test] fn quits() { std::process::exit(0) }\n");
        test("panics.rs", "#[test] fn plain() { panic!(\"oops\") }\n");

        let mut req = test_request(ws);
        for flag in ["-v", "-vv", "--verbose"] {
            req.extra_args = args(&[flag]);
            let rep = run_cargo(&req, &CallContext::default()).unwrap();
            let t = rep.tests.as_ref().unwrap();
            // The unit test and the doctest passed.
            assert_eq!((rep.ok, t.passed, t.failed), (false, 2, 3), "{flag}: {rep:?}");
            let message = |name: &str| &t.failures.iter().find(|f| f.name == name).unwrap().message;
            assert!(message("boom").contains("SIGABRT"), "{flag}: {rep:?}");
            assert!(message("quits").contains("ended early"), "{flag}: {rep:?}");
            assert!(message("plain").contains("oops"), "{flag}: {rep:?}");
            assert!(rep.warnings.is_empty(), "{flag}: {rep:?}");
        }

        // Cargo itself exits with 0 here.
        std::fs::remove_file(ws.join("tests/aborts.rs")).unwrap();
        std::fs::remove_file(ws.join("tests/panics.rs")).unwrap();
        let rep = run_cargo(&req, &CallContext::default()).unwrap();
        assert!(!rep.ok && rep.summary.contains("quits"), "{rep:?}");
        std::fs::remove_file(ws.join("tests/exits.rs")).unwrap();
        let rep = run_cargo(&req, &CallContext::default()).unwrap();
        assert!(rep.ok && rep.warnings.is_empty(), "{rep:?}");
        assert_eq!(rep.tests.unwrap().passed, 2);
    }

    #[test]
    fn reads_the_commands_of_a_verbose_run() {
        let artifact = |exe: &str| TestArtifact {
            exe: exe.into(),
            name: "t".into(),
            kind: "test".into(),
            manifest: "/w/Cargo.toml".into(),
            package: String::new(),
        };
        let artifacts = [artifact("/w/target/a-1"), artifact("/w x/b-2")];
        let text = concat!(
            "     Running `rustc --crate-name a src/lib.rs`\n",
            "    Finished `test` profile\n",
            "     Running `qemu -L /usr target/a-1 --nocapture`\n",
            "printed by a test\n     Running `something else\n",
            "error: test failed, to rerun pass `--lib`\n\nCaused by:\n",
            "  process didn't exit successfully: `/w/target/a-1 --nocapture` (exit status: 3)\n",
            "     Running `A=1 D='one\ntwo `x`' /w x/b-2`\n",
            "  process didn't exit successfully: `A=1 D='one\ntwo' /w x/b-2` (signal: 11, SIGSEGV: invalid memory reference)\n",
            "   Doc-tests a\n     Running `rustdoc --test src/lib.rs`\n",
            "error: 2 targets failed:\n",
        );
        let ran = ran_binaries(text, Path::new("/w"), &artifacts);
        let seen: Vec<_> = ran
            .iter()
            .map(|b| {
                (
                    b.exe.as_ref().and_then(|e| e.to_str()),
                    b.crash.as_deref(),
                    b.stderr.len(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (Some("/w/target/a-1"), Some("exit status: 3"), 2),
                (Some("/w x/b-2"), Some("SIGSEGV"), 0),
                (None, None, 0)
            ]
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

    /// Package with an integration test per `(name, own harness, source)`.
    fn package_with_targets(dir: &Path, lib: &str, targets: &[(&str, bool, &str)]) {
        package(dir, "mixed", lib);
        std::fs::create_dir(dir.join("tests")).unwrap();
        let mut manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        for (name, own_harness, source) in targets {
            manifest.push_str(&format!("[[test]]\nname = \"{name}\"\nharness = {}\n", !own_harness));
            std::fs::write(dir.join(format!("tests/{name}.rs")), source).unwrap();
        }
        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    }

    fn counts(rep: &ToolchainRunReport) -> (u32, u32, usize) {
        let t = rep.tests.as_ref().unwrap_or_else(|| panic!("{rep:?}"));
        (t.passed, t.failed, t.unfinished)
    }

    #[test]
    fn a_passing_target_with_its_own_format_is_not_a_failure() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        package_with_targets(
            tmp.path(),
            "#[test] fn unit() {}\n",
            &[
                (
                    "lines",
                    true,
                    r#"fn main() { println!("test alpha ... ok\ntest beta ... FAILED\n1 passed"); }"#,
                ),
                (
                    "block",
                    true,
                    r#"fn main() { println!("running 2 tests\ntest gamma ... ok"); }"#,
                ),
                (
                    "prints",
                    false,
                    r#"
                    #[test] fn a_noisy() { println!("\nrunning 3 tests\ntest fake ... FAILED"); }
                    #[test] fn b_noisy() { println!("\nrunning 2 tests\n"); }
                    #[test] #[ignore] fn quits() { std::process::exit(0); }
                    "#,
                ),
            ],
        );
        let ctx = CallContext::default();
        let mut req = test_request(tmp.path());
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(rep.ok, "{rep:?}");
        assert_eq!(counts(&rep), (3, 0, 0), "{rep:?}");
        assert!(rep.tests.as_ref().unwrap().failures.is_empty(), "{rep:?}");
        assert!(
            rep.warnings.iter().any(|w| w.starts_with("2 of the 5 test target(s)")),
            "{rep:?}"
        );

        // What a passing test prints is not a test binary either.
        req.extra_args = args(&["--test", "prints", "--", "--nocapture", "--test-threads=1"]);
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(rep.ok && rep.warnings.is_empty(), "{rep:?}");
        assert_eq!(counts(&rep), (2, 0, 0), "{rep:?}");

        // A real test binary that exits half way still is a failure, next to all of that.
        req.extra_args = args(&["--", "--include-ignored", "--nocapture", "--test-threads=1"]);
        let rep = run_cargo(&req, &ctx).unwrap();
        assert_eq!(rep.exit_code, Some(0), "{rep:?}");
        assert!(!rep.ok && rep.summary.contains("First failure: quits"), "{rep:?}");
    }

    #[test]
    fn a_failing_target_with_its_own_format_is_reported() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        package_with_targets(
            tmp.path(),
            "#[test] fn unit() {}\n",
            &[
                (
                    "lines",
                    true,
                    r#"fn main() { println!("test alpha ... ok\ntest beta ... FAILED"); std::process::exit(3); }"#,
                ),
                (
                    "aborts",
                    false,
                    "#[test] fn a() {}\n#[test] fn dies() { std::process::abort(); }\n",
                ),
            ],
        );
        let mut req = test_request(tmp.path());
        req.extra_args = args(&["--", "--test-threads=1"]);
        let rep = run_cargo(&req, &CallContext::default()).unwrap();
        assert_eq!(counts(&rep), (2, 2, 0), "{rep:?}");
        let failures = &rep.tests.as_ref().unwrap().failures;
        assert!(failures.iter().any(|f| f.name == "beta"), "{rep:?}");
        assert!(
            failures
                .iter()
                .any(|f| f.name == "dies" && f.message.contains("SIGABRT")),
            "{rep:?}"
        );
        assert!(
            rep.warnings.iter().any(|w| w.starts_with("1 of the 4 test target(s)")),
            "{rep:?}"
        );
        let cited = "may be missing from the failed tests: `--test lines` (exit status: 3)";
        assert!(rep.warnings.iter().any(|w| w.ends_with(cited)), "{rep:?}");
    }

    /// A failed test elsewhere must not hide that such a target failed too.
    #[test]
    fn a_failing_target_with_its_own_harness_is_named() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        package_with_targets(
            tmp.path(),
            "#[test] fn plain() { panic!(\"oops\") }\n",
            &[
                ("fine", true, "fn main() {}\n"),
                ("exits", true, "fn main() { std::process::exit(4) }\n"),
                ("panics", true, "fn main() { panic!(\"own\") }\n"),
                (
                    // Shows the output of another run, but passes.
                    "nested",
                    true,
                    "fn main() { eprintln!(\"     Running tests/x.rs (target/x-1)\\nerror: test failed, to rerun pass `--lib`\nprocess didn't exit successfully: `x` (signal: 6, SIGABRT: process abort signal)\") }\n",
                ),
            ],
        );
        for extra in [&[][..], &["-v"], &["-q"]] {
            let mut req = test_request(tmp.path());
            req.extra_args = args(extra);
            let rep = run_cargo(&req, &CallContext::default()).unwrap();
            assert_eq!(counts(&rep), (0, 1, 0), "{extra:?}: {rep:?}");
            let cited = "failed tests: `--test exits` (exit status: 4), `--test panics` (exit status: 101)";
            assert!(rep.warnings.iter().any(|w| w.ends_with(cited)), "{extra:?}: {rep:?}");
        }
    }

    /// Such a target may print its results like a standard one, and they are counted.
    #[test]
    fn counted_failures_are_not_said_to_be_missing() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let like_libtest = r#"fn main() {
            println!("\nrunning 2 tests\ntest mim_a ... ok\ntest mim_b ... FAILED\n\nfailures:\n\n---- mim_b ----\nbroken\n\n\nfailures:\n    mim_b\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n");
            std::process::exit(101)
        }"#;
        for (others, extra) in [
            (false, &[][..]),
            (false, &["-q"]),
            (true, &[]),
            (true, &["-v"]),
            (true, &["-q"]),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut targets = vec![("m", true, like_libtest)];
            if others {
                targets.push(("mute", true, "fn main() {}\n"));
            }
            package_with_targets(tmp.path(), "#[test] fn unit() {}\n", &targets);
            let mut req = test_request(tmp.path());
            req.extra_args = args(extra);
            let rep = run_cargo(&req, &CallContext::default()).unwrap();
            assert_eq!(counts(&rep), (2, 1, 0), "{extra:?}: {rep:?}");
            let cited: Vec<_> = rep.warnings.iter().filter(|w| w.contains("`--test m`")).collect();
            if others {
                // Which of the two printed the results is not known.
                assert!(
                    cited.len() == 1 && cited[0].contains("may be missing"),
                    "{extra:?}: {rep:?}"
                );
            } else {
                assert!(cited.is_empty(), "{extra:?}: {rep:?}");
            }
        }
    }

    #[test]
    fn a_failing_target_is_named_with_its_package() {
        for (id, name) in [
            ("path+file:///w/app#0.1.0", "app"),
            ("path+file:///w/dir#app@0.1.0", "app"),
            ("app 0.1.0 (path+file:///w/dir)", "app"),
            ("", ""),
        ] {
            assert_eq!(package_name(id), name);
        }
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"aa\", \"dir\", \"cc\"]\n",
        )
        .unwrap();
        for (dir, name, own) in [
            ("aa", "aa", ""),
            ("dir", "bb", "std::process::exit(9)"),
            ("cc", "cc", "panic!()"),
        ] {
            let dir = tmp.path().join(dir);
            package_with_targets(&dir, "", &[("cu", true, &format!("fn main() {{ {own} }}\n"))]);
            let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
            // The name of a package need not be that of its directory.
            let manifest = manifest.replace("\"mixed\"", &format!("{name:?}"));
            std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
        }
        for extra in [&[][..], &["-v"], &["-q"]] {
            let mut req = test_request(tmp.path());
            req.extra_args = args(extra);
            let rep = run_cargo(&req, &CallContext::default()).unwrap();
            let cited = "failed tests: `-p bb --test cu` (exit status: 9), `-p cc --test cu` (exit status: 101)";
            assert!(rep.warnings.iter().any(|w| w.ends_with(cited)), "{extra:?}: {rep:?}");
        }
    }

    /// Binaries with as many tests as the one that hangs, which end early before it.
    #[test]
    fn a_crash_is_not_taken_for_a_later_hang() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let hang = "#[test] fn same() { loop { std::thread::sleep(std::time::Duration::from_secs(1)) } }\n";
        package_with_targets(
            tmp.path(),
            "#[test] fn good() {}\n",
            &[
                ("a_aborts", false, "#[test] fn same() { std::process::abort() }\n"),
                ("b_fails", false, "#[test] fn plain() { panic!(\"oops\") }\n"),
                ("c_quits", false, "#[test] fn quits() { std::process::exit(0) }\n"),
                ("d_hangs", false, hang),
            ],
        );
        let mut req = test_request(tmp.path());
        // The limit below is for the tests alone.
        req.extra_args = args(&["--no-run"]);
        assert!(run_cargo(&req, &CallContext::default()).unwrap().ok);
        req.timeout = Duration::from_secs(8);
        for extra in [&[][..], &["-v"], &["-q"]] {
            req.extra_args = args(extra);
            let rep = run_cargo(&req, &CallContext::default()).unwrap();
            let t = rep.tests.as_ref().unwrap();
            assert!(rep.timed_out, "{extra:?}: {rep:?}");
            let message = |name: &str| t.failures.iter().find(|f| f.name == name).map(|f| f.message.as_str());
            assert!(
                message("same").is_some_and(|m| m.contains("SIGABRT")),
                "{extra:?}: {rep:?}"
            );
            assert!(
                message("plain").is_some_and(|m| m.contains("oops")),
                "{extra:?}: {rep:?}"
            );
            if extra != ["-q"] {
                // `--quiet` does not show which binaries ran.
                assert!(message("quits").is_some(), "{extra:?}: {rep:?}");
                assert_eq!((t.passed, t.failed, t.unfinished), (1, 3, 1), "{extra:?}: {rep:?}");
                assert!(rep.summary.contains("still running: same"), "{extra:?}: {rep:?}");
            }
        }
    }

    #[test]
    fn only_a_target_with_its_own_harness_did_run_something() {
        if !have_tools(&["cargo"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        package_with_targets(
            tmp.path(),
            "pub fn f() {}\n",
            &[("own", true, r#"fn main() { println!("all good: 5 cases"); }"#)],
        );
        let ctx = CallContext::default();
        for extra in [&[][..], &["-q"]] {
            for filter in [None, Some("case".to_string())] {
                let mut req = test_request(tmp.path());
                req.extra_args = args(extra);
                req.test_filter = filter;
                let rep = run_cargo(&req, &ctx).unwrap();
                assert!(rep.ok && !rep.summary.contains("no tests"), "{rep:?}");
                assert!(rep.warnings.iter().any(|w| w.contains("not counted here")), "{rep:?}");
                assert!(
                    !rep.warnings.iter().any(|w| w.contains("nothing was verified")),
                    "{rep:?}"
                );
            }
        }
        // Targets that did not run excuse nothing.
        let mut req = test_request(tmp.path());
        req.extra_args = args(&["-q", "--lib"]);
        req.test_filter = Some("typo".into());
        let rep = run_cargo(&req, &ctx).unwrap();
        assert!(!rep.ok && rep.summary.contains("no tests matched"), "{rep:?}");
    }
}
