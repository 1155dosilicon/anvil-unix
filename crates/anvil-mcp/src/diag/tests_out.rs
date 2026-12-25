//! Test runners: libtest, CTest and Meson.

use super::*;

/// Message of a failure that left no explanation in the output.
pub(crate) const NO_OUTPUT: &str = "test failed (no output captured)";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestFailure {
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// What the test printed before failing (`println!` output).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Project frames of the panic backtrace (with `RUST_BACKTRACE=1`): `function (file:line:col)`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub backtrace: Vec<String>,
}

impl TestFailure {
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            file: None,
            line: None,
            col: None,
            output: None,
            backtrace: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TestSummary {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<TestFailure>,
    /// Failed tests counted in `failed` whose details were left out of `failures`.
    #[serde(skip_serializing_if = "is_zero")]
    pub failures_omitted: usize,
    /// Names of the failed tests left out of `failures`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_failed: Vec<String>,
    /// Tests that were running when the run was cut short (timeout or crash).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<String>,
    /// Tests of an interrupted run that have no result (those in `running` included).
    #[serde(skip_serializing_if = "is_zero")]
    pub unfinished: usize,
    /// Why no test ran, when that means the request was not fulfilled.
    #[serde(skip)]
    pub nothing_ran: Option<String>,
}

impl TestSummary {
    /// Detail the first `details` failures and only name the others, up to `names`.
    pub(crate) fn compact(&mut self, details: usize, names: usize) {
        if self.failures.len() > details {
            let rest = self.failures.split_off(details);
            self.failures_omitted += rest.len();
            self.other_failed.extend(rest.into_iter().map(|f| f.name));
            if self.other_failed.len() > names {
                let more = self.other_failed.len() - names;
                self.other_failed.truncate(names);
                self.other_failed.push(format!("(+{more} more)"));
            }
        }
        if self.failures.len() > 3 {
            for f in &mut self.failures {
                f.message = clip_log(&f.message, 500);
                f.output = f.output.take().map(|o| clip_log(&o, 300));
            }
        }
    }
}

/// Shorten `text` to about `max` bytes keeping a little of the start and more of the end,
/// where test programs report what went wrong. Lines of the removed part that look like the
/// cause are kept too.
pub(crate) fn clip_log(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.len() <= max {
        return t.to_string();
    }
    let mut head_end = max / 4;
    while !t.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = t.len() - max * 3 / 4;
    while !t.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let cut = &t[head_end..tail_start];
    let mut out = format!("{}\n…[{} bytes cut]…\n", &t[..head_end], cut.len());
    let is_cause = |l: &&str| {
        [
            "Assertion",
            "assert",
            "FAILED",
            "panicked at",
            "runtime error:",
            "SUMMARY: ",
            "ERROR",
            "error:",
        ]
        .iter()
        .any(|k| l.contains(k))
    };
    for line in cut.lines().filter(is_cause).take(3) {
        out.push_str(&clip(line, 200));
        out.push_str("\n…\n");
    }
    out.push_str(&t[tail_start..]);
    out
}

pub(super) fn clip(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.len() <= max {
        return t.to_string();
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &t[..end])
}

/// Number before `word` in `"... 3 passed; 1 failed; ..."`.
pub(super) fn count_before(text: &str, word: &str) -> Option<u32> {
    let idx = text.find(word)?;
    text[..idx].split_whitespace().last()?.parse().ok()
}

/// `src\main.rs:8:30` → (file, line, col).
pub(super) fn split_location(loc: &str) -> Option<(String, u32, Option<u32>)> {
    let loc = loc.trim().trim_end_matches(':');
    let (rest, last) = loc.rsplit_once(':')?;
    let last: u32 = last.parse().ok()?;
    match rest.rsplit_once(':') {
        Some((file, l)) if l.parse::<u32>().is_ok() && !file.is_empty() => {
            Some((file.to_string(), l.parse().ok()?, Some(last)))
        }
        _ => Some((rest.to_string(), last, None)),
    }
}

/// One test binary (or doctest run) that started but never printed its `test result:` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterruptedRun {
    /// Tests the binary announced (`running N tests`).
    pub expected: u32,
    /// Tests that did report a result.
    pub seen: Vec<String>,
    /// Results already added to the summary: passed, failed and ignored.
    pub counts: (u32, u32, u32),
    /// Names of the failed ones, also in the summary.
    pub failed: Vec<String>,
    /// Names of the ignored ones.
    pub ignored: Vec<String>,
}

impl InterruptedRun {
    /// Number of tests with a result. `--quiet` counts them without naming them in `seen`.
    pub fn reported(&self) -> usize {
        (self.counts.0 + self.counts.1 + self.counts.2) as usize
    }
}

/// Everything read from the output of `cargo test`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibtestRun {
    pub summary: TestSummary,
    /// Tests excluded by a filter.
    pub filtered_out: u32,
    pub interrupted: Vec<InterruptedRun>,
    /// Tests run and names seen by each binary that printed its `test result:` line.
    pub completed: Vec<(u32, Vec<String>)>,
    /// `test x ... FAILED` printed outside any `running N tests` block, by a program with a
    /// format of its own. Counted in the summary.
    pub loose_failures: Vec<String>,
}

impl LibtestRun {
    /// Take back what was counted for `names` and `counts`; returns the failures.
    fn uncount(&mut self, (passed, failed, ignored): (u32, u32, u32), names: &[String]) -> Vec<TestFailure> {
        let s = &mut self.summary;
        s.passed = s.passed.saturating_sub(passed);
        s.failed = s.failed.saturating_sub(failed);
        s.ignored = s.ignored.saturating_sub(ignored);
        // The last one: an equal name of a real test binary comes with its own details.
        let take = |name: &String| {
            let at = s.failures.iter().rposition(|f| f.name == *name)?;
            Some(s.failures.remove(at))
        };
        names.iter().filter_map(take).collect()
    }

    /// Take back what an interrupted block added to the summary; returns its failures.
    pub fn discard(&mut self, part: &InterruptedRun) -> Vec<TestFailure> {
        self.uncount(part.counts, &part.failed)
    }

    /// Drop every failure, when the run is known to have passed: they are output of the tests
    /// themselves, such as the report of another test run. Returns how many there were.
    pub fn discard_failures(&mut self) -> u32 {
        self.loose_failures.clear();
        self.summary.failures.clear();
        std::mem::take(&mut self.summary.failed)
    }
}

/// Parse libtest's human output (all test binaries of a `cargo test` run).
pub fn parse_libtest(stdout: &str) -> Option<TestSummary> {
    parse_libtest_run(stdout, "").map(|r| r.summary)
}

/// Results of the test binary being read.
#[derive(Default)]
struct Segment {
    expected: u32,
    passed: u32,
    failed: u32,
    ignored: u32,
    seen: Vec<String>,
    failed_names: Vec<String>,
    ignored_names: Vec<String>,
}

/// Parse the human output of every test binary of a run. `stderr` supplies the panics of
/// tests that were not captured (`--nocapture`).
pub fn parse_libtest_run(stdout: &str, stderr: &str) -> Option<LibtestRun> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut run = LibtestRun::default();
    // `running N tests` blocks without a result yet. More than one: either a binary died, or a
    // test printed such a line itself; the totals of the result line tell which one it closes.
    let mut open: Vec<Segment> = Vec::new();
    let mut failed_names: Vec<String> = Vec::new();
    let mut blocks: Vec<(String, Vec<&str>)> = Vec::new();
    // `test name ... ` whose result comes later, after what the test printed, and its block.
    let mut pending: Option<(usize, String)> = None;
    let mut saw_any = false;

    fn interrupt(run: &mut LibtestRun, failed_names: &mut Vec<String>, seg: Segment) {
        run.summary.passed += seg.passed;
        run.summary.failed += seg.failed;
        run.summary.ignored += seg.ignored;
        run.interrupted.push(InterruptedRun {
            expected: seg.expected,
            seen: seg.seen,
            counts: (seg.passed, seg.failed, seg.ignored),
            failed: seg.failed_names.clone(),
            ignored: seg.ignored_names,
        });
        failed_names.extend(seg.failed_names);
    }

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(n) = line
            .strip_prefix("running ")
            .and_then(|r| r.strip_suffix(" tests").or_else(|| r.strip_suffix(" test")))
            .and_then(|n| n.parse::<u32>().ok())
        {
            saw_any = true;
            open.push(Segment {
                expected: n,
                ..Segment::default()
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("test result: ") {
            saw_any = true;
            pending = None;
            let count = |word| count_before(rest, word).unwrap_or(0);
            let (passed, failed, ignored) = (count(" passed"), count(" failed"), count(" ignored"));
            let total = passed + failed + ignored + count(" measured");
            let own = open.iter().rposition(|seg| seg.expected == total);
            let mut seen = Vec::new();
            for seg in open.split_off(own.unwrap_or(open.len().saturating_sub(1))) {
                seen.extend(seg.seen);
                if failed > 0 {
                    failed_names.extend(seg.failed_names);
                }
            }
            for seg in open.drain(..) {
                interrupt(&mut run, &mut failed_names, seg);
            }
            run.completed.push((total, seen));
            run.summary.passed += passed;
            run.summary.failed += failed;
            run.summary.ignored += ignored;
            run.filtered_out += count_before(rest, " filtered out").unwrap_or(0);
            continue;
        }
        // The closing list of failed names, the only complete one in every output format.
        if line == "failures:" && lines.get(i).is_some_and(|l| l.starts_with("    ")) {
            while let Some(name) = lines.get(i).and_then(|l| l.strip_prefix("    ")) {
                if let Some(seg) = open.last_mut().filter(|s| !s.failed_names.iter().any(|n| n == name)) {
                    seg.failed_names.push(name.to_string());
                }
                i += 1;
            }
            continue;
        }
        if let Some(name) = line.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")) {
            let mut body = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                let next_block = l.starts_with("---- ") && l.ends_with(" stdout ----");
                let closing_list = l == "failures:" && lines.get(i + 1).is_some_and(|n| n.starts_with("    "));
                if next_block || closing_list || l.starts_with("test result: ") {
                    break;
                }
                body.push(l);
                i += 1;
            }
            blocks.push((name.to_string(), body));
            continue;
        }
        let mut result: Option<(String, &str)> = None;
        let mut block = open.len().saturating_sub(1);
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some((name, status)) = rest.split_once(" ... ") {
                let name = name.trim().trim_end_matches(" - should panic").to_string();
                if ["ok", "FAILED", "ignored"].iter().any(|s| status.trim().starts_with(s)) {
                    result = Some((name, status.trim()));
                } else if !status.contains("has been running for over") {
                    pending = Some((block, name));
                }
            }
        } else if let Some((name, status)) = line.split_once(" --- ").filter(|(_, s)| s.trim() == "FAILED") {
            // `--quiet`: only failures are named.
            result = Some((name.trim().to_string(), status.trim()));
        } else if matches!(line.trim(), "ok" | "FAILED") {
            if let Some((of, name)) = pending.take() {
                block = of;
                result = Some((name, line.trim()));
            }
        } else if let Some(seg) = open.last_mut() {
            // `--quiet` progress: `..i.. 5/7`.
            let dots = line.split(' ').next().unwrap_or("");
            if !dots.is_empty() && dots.bytes().all(|b| matches!(b, b'.' | b'i')) {
                let ignored = dots.bytes().filter(|b| *b == b'i').count() as u32;
                seg.ignored += ignored;
                seg.passed += dots.len() as u32 - ignored;
            }
        }
        let Some((name, status)) = result else {
            continue;
        };
        if pending.as_ref().is_some_and(|(of, _)| *of == block) {
            pending = None;
        }
        let Some(seg) = open.get_mut(block) else {
            // Not libtest, which announces its tests first.
            if status.starts_with("FAILED") {
                saw_any = true;
                run.summary.failed += 1;
                run.loose_failures.push(name.clone());
                failed_names.push(name);
            }
            continue;
        };
        if status.starts_with("ok") {
            seg.passed += 1;
        } else if status.starts_with("ignored") {
            seg.ignored += 1;
            seg.ignored_names.push(name.clone());
        } else {
            seg.failed += 1;
            seg.failed_names.push(name.clone());
        }
        seg.seen.push(name);
    }
    if !saw_any {
        return None;
    }
    for seg in open {
        interrupt(&mut run, &mut failed_names, seg);
    }

    let stderr_lines: Vec<&str> = stderr.lines().collect();
    for name in failed_names {
        let body = blocks
            .iter()
            .position(|(n, _)| *n == name)
            .map(|pos| blocks.remove(pos).1)
            .unwrap_or_default();
        let mut failure = libtest_failure(&name, &body);
        if failure.message.is_empty() {
            let marker = format!("thread '{name}'");
            if let Some(at) = stderr_lines
                .iter()
                .position(|l| l.contains(&marker) && l.contains("panicked at "))
            {
                failure = libtest_failure(&name, panic_block(&stderr_lines[at..]));
            }
        }
        if failure.message.is_empty() {
            failure.message = NO_OUTPUT.into();
        }
        run.summary.failures.push(failure);
    }
    Some(run)
}

/// The lines of the panic report starting at `lines[0]`, which other tests' output may follow.
fn panic_block<'a, 'b>(lines: &'a [&'b str]) -> &'a [&'b str] {
    let end = lines
        .iter()
        .skip(1)
        .position(|l| l.trim().is_empty() || l.starts_with("note: ") || l.starts_with("thread '"))
        .map_or(lines.len(), |p| p + 1);
    &lines[..end.min(20)]
}

/// Build a failure from what libtest captured; `message` stays empty when that is nothing.
fn libtest_failure(name: &str, body: &[&str]) -> TestFailure {
    let mut failure = TestFailure::new(name, "");
    let mut msg_lines: Vec<&str> = Vec::new();
    if let Some(pi) = body.iter().position(|l| l.contains("panicked at ")) {
        let printed = clip_log(&body[..pi].join("\n"), MAX_FAILURE_MESSAGE);
        if !printed.is_empty() {
            failure.output = Some(printed);
        }
        let after = body[pi].split_once("panicked at ").map(|(_, r)| r).unwrap_or("");
        // 1.73+: `panicked at src\main.rs:8:30:` + message lines.
        // Older: `panicked at 'msg', src/main.rs:8:30`.
        let mut location = split_location(after);
        if let Some((msg, loc)) = after.strip_prefix('\'').and_then(|s| s.rsplit_once("', ")) {
            msg_lines.push(msg);
            location = split_location(loc);
        }
        if let Some((f, l, c)) = location {
            failure.file = Some(f);
            failure.line = Some(l);
            failure.col = c;
        }
        for (n, l) in body.iter().enumerate().skip(pi + 1) {
            if l.starts_with("stack backtrace:") {
                failure.backtrace = project_frames(&body[n + 1..]);
                break;
            }
            if l.starts_with("note: run with `RUST_BACKTRACE") {
                break;
            }
            msg_lines.push(l);
        }
    } else {
        msg_lines.extend(body.iter().copied());
    }
    // `#[should_panic(expected = "...")]`: without this it reads as an ordinary panic.
    if let Some(at) = body
        .iter()
        .position(|l| l.starts_with("note: panic did not contain expected string"))
    {
        if !msg_lines.contains(&body[at]) {
            msg_lines.extend(body[at..].iter().take(3).copied());
        }
    }
    // `src/lib.rs - dobro (line 11)`: the panic counts lines from the start of the doctest.
    if let Some((file, line)) = name
        .split_once(" - ")
        .and_then(|(f, rest)| Some((f, rest.rsplit_once("(line ")?.1.trim_end_matches(')').parse().ok()?)))
    {
        failure.file = Some(file.to_string());
        failure.line = Some(line);
        failure.col = None;
    }
    if let Some((f, l, c)) = body
        .iter()
        .find_map(|l| split_location(l.strip_prefix("note: test did not panic as expected at ")?))
    {
        failure.file = Some(f);
        failure.line = Some(l);
        failure.col = c;
        msg_lines = vec!["test did not panic as expected"];
    }
    failure.message = clip_log(&msg_lines.join("\n"), MAX_FAILURE_MESSAGE);
    failure
}

/// Frames of a Rust backtrace that belong to the project, as `function (file:line:col)`.
fn project_frames(lines: &[&str]) -> Vec<String> {
    const MAX_FRAMES: usize = 8;
    let mut out: Vec<String> = Vec::new();
    let mut omitted = 0usize;
    for pair in lines.windows(2) {
        let Some(loc) = pair[1].trim().strip_prefix("at ") else {
            continue;
        };
        let Some((_, function)) = pair[0].trim().split_once(": ") else {
            continue;
        };
        // The closure libtest wraps each test in points back at the `fn` line.
        let same_as_last = out.last().is_some_and(|l| {
            let outer = function.split("::{closure").next().unwrap_or(function);
            outer != function && l.starts_with(&format!("{outer} ("))
        });
        if same_as_last || is_system_path(loc) || loc.contains("/.rustup/") || function.contains("::call_once") {
            continue;
        }
        if out.len() < MAX_FRAMES {
            out.push(format!("{function} ({loc})"));
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        out.push(format!("(+{omitted} more)"));
    }
    out
}

/// Parse `ctest --output-on-failure` output.
pub fn parse_ctest(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    // By test number: `--repeat` runs a test several times and only its last result counts.
    let mut tests: Vec<CtestEntry> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some((number, name)) = ctest_start(line, &tests) {
            tests.retain(|t| t.number != number);
            tests.push(CtestEntry {
                number,
                name: name.to_string(),
                result: None,
            });
            continue;
        }
        let Some((number, name, status)) = ctest_result(line, &tests) else {
            continue;
        };
        let status = status.trim_start_matches('*').trim_end();
        let result = if status.starts_with("Passed") {
            CtestResult::Passed
        } else if status.contains("Disabled") || status.starts_with("Skipped") {
            CtestResult::Ignored
        } else {
            let from = i;
            while i < lines.len()
                && ctest_result(lines[i], &tests).is_none()
                && ctest_start(lines[i], &tests).is_none()
                && !lines[i].contains("% tests passed")
            {
                i += 1;
            }
            let out_text = lines[from..i].join("\n");
            CtestResult::Failed(if out_text.trim().is_empty() {
                status.to_string()
            } else {
                format!("{status}\n{}", clip_test_output(&out_text))
            })
        };
        match tests.iter_mut().find(|t| t.number == number) {
            Some(t) => t.result = Some(result),
            None => tests.push(CtestEntry {
                number,
                name,
                result: Some(result),
            }),
        }
    }
    if tests.is_empty() {
        return None;
    }
    let mut summary = TestSummary::default();
    for t in tests {
        match t.result {
            Some(CtestResult::Passed) => summary.passed += 1,
            Some(CtestResult::Ignored) => summary.ignored += 1,
            Some(CtestResult::Failed(message)) => {
                summary.failed += 1;
                summary.failures.push(TestFailure::new(t.name, message));
            }
            // Whatever started and has no result was running when the output ended.
            None => {
                summary.unfinished += 1;
                summary.running.push(t.name);
            }
        }
    }
    Some(summary)
}

struct CtestEntry {
    number: u32,
    name: String,
    /// `None` while it runs.
    result: Option<CtestResult>,
}

enum CtestResult {
    Passed,
    Ignored,
    Failed(String),
}

/// `      Start  3: name`, followed by ` (run 1/3)` with `--repeat`.
fn ctest_start<'a>(line: &'a str, known: &[CtestEntry]) -> Option<(u32, &'a str)> {
    let (number, name) = line.trim_start().strip_prefix("Start ")?.split_once(": ")?;
    let name = name.trim();
    let repeated = name
        .rsplit_once(" (run ")
        .filter(|(_, run)| run.strip_suffix(')').is_some_and(is_counter));
    let number = number.trim().parse().ok()?;
    let name = repeated.map_or(name, |(name, _)| name);
    // The number of another test: this was printed by a test that runs CTest itself.
    let foreign = known.iter().any(|t| t.number == number && t.name != name);
    (!foreign).then_some((number, name))
}

/// `3/7`.
fn is_counter(text: &str) -> bool {
    text.split_once('/')
        .is_some_and(|(n, m)| n.trim().parse::<u32>().is_ok() && m.trim().parse::<u32>().is_ok())
}

/// Number, name and status of `1/3 Test  #1: name .....***Failed    0.01 sec`. The counter is
/// missing when `--repeat` runs the test again, or already ran it.
fn ctest_result(line: &str, known: &[CtestEntry]) -> Option<(u32, String, String)> {
    let line = line.trim_start();
    let (counted, rest) = match line.strip_prefix("Test ") {
        Some(rest) => (false, rest),
        None => {
            let (counter, rest) = line.split_once(" Test ")?;
            (is_counter(counter), rest)
        }
    };
    let (number, rest) = rest.trim_start().strip_prefix('#')?.split_once(": ")?;
    let number = number.trim().parse().ok()?;
    let started = known.iter().find(|t| t.number == number);
    let own_name = started.map(|t| t.name.as_str()).filter(|name| {
        rest.strip_prefix(name)
            .is_some_and(|r| r.trim_start().starts_with(['.', '*']) || r.starts_with(" (run "))
    });
    let name_end = match own_name {
        Some(name) => name.len(),
        // Without a counter, or with the number of another test, it is output of a test.
        None if !counted || started.is_some() => return None,
        None => rest.find(" .").or_else(|| rest.find("***")).unwrap_or(rest.len()),
    };
    let status = rest[name_end..].trim_start_matches([' ', '.']).trim();
    // Strip the trailing "0.01 sec".
    let status = match status.rsplit_once("   ") {
        Some((s, time)) if time.trim().ends_with("sec") => s,
        _ => status,
    };
    Some((number, rest[..name_end].trim().to_string(), status.trim().to_string()))
}

/// Output of a failed test, without the bulk of sanitizer reports and cut in the middle.
fn clip_test_output(text: &str) -> String {
    let compact = compact_sanitizer_report(text);
    clip_log(compact.as_deref().unwrap_or(text), MAX_FAILURE_MESSAGE)
}

/// `(name, status line)` of every test `meson test` reported.
pub fn meson_results(stdout: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let t = line.trim();
        // The closing list repeats every failure already seen.
        if t.starts_with("Summary of Failures:") {
            break;
        }
        // Match `1/3 test_name   OK   0.01s` or `2/3 bad_test   FAIL   0.02s   exit status 1`.
        let Some((counter, rest)) = t.split_once(' ') else {
            continue;
        };
        if !is_counter(counter) {
            continue;
        }
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        // The first token belongs to the name, which may itself be `OK`.
        let status = tokens.iter().skip(1).position(|tok| {
            matches!(
                *tok,
                "OK" | "EXPECTEDFAIL"
                    | "FAIL"
                    | "UNEXPECTEDPASS"
                    | "TIMEOUT"
                    | "SKIP"
                    | "IGNORED"
                    | "ERROR"
                    | "INTERRUPT"
            )
        });
        if let Some(at) = status.map(|p| p + 1) {
            out.push((tokens[..at].join(" "), tokens[at..].join(" ")));
        }
    }
    out
}

/// Passed, failed and skipped tests from the totals that end a complete `meson test` run. They
/// are right even when the lines of some tests are missing: `--quiet` hides those that passed.
fn meson_totals(stdout: &str) -> Option<(u32, u32, u32)> {
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    // The last ones: a test may print the totals of another run.
    let end = lines.iter().rposition(|l| l.starts_with("Full log written to "))?;
    let is_total = |l: &&&str| l.split_once(':').is_some_and(|(_, n)| n.trim().parse::<u32>().is_ok());
    let totals = lines[..end]
        .iter()
        .rev()
        .skip_while(|l| l.is_empty())
        .take_while(is_total);
    let (mut passed, mut failed, mut ignored) = (None, None, 0);
    for line in totals {
        let (label, n) = line.split_once(':')?;
        let n: u32 = n.trim().parse().ok()?;
        match label {
            // Not among the totals of a run without any (Meson 0.61 always prints both).
            "Ok" | "Expected Fail" => *passed.get_or_insert(0) += n,
            "Fail" | "Unexpected Pass" | "Timeout" => *failed.get_or_insert(0) += n,
            "Skipped" | "Ignored" => ignored += n,
            _ => return None,
        }
    }
    Some((passed?, failed?, ignored))
}

/// What `--print-errorlogs` shows for `name`, between a `――― ✀ ―――` rule and the next one. Used
/// when the run was cut before `testlog.json` was written.
fn meson_error_log(stdout: &str, name: &str) -> String {
    stdout
        .lines()
        .skip_while(|l| !(l.contains(&format!(" {name} ")) && l.contains('/')))
        .skip(1)
        .take_while(|l| meson_results(l).is_empty())
        .skip_while(|l| !l.contains('✀'))
        .skip(1)
        .take_while(|l| !l.starts_with('―'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse `meson test` output into a structured [`TestSummary`]. `testlog` is the content of
/// `meson-logs/testlog.json`, which holds what each test printed.
pub fn parse_meson_test(stdout: &str, testlog: Option<&str>) -> Option<TestSummary> {
    let mut summary = TestSummary::default();
    let mut failed: Vec<(String, String)> = Vec::new();
    let results = meson_results(stdout);
    let totals = meson_totals(stdout);
    if results.is_empty() && totals.is_none_or(|t| t == (0, 0, 0)) {
        return None;
    }
    for (name, status) in results {
        match status.split(' ').next() {
            Some("OK" | "EXPECTEDFAIL") => summary.passed += 1,
            Some("SKIP" | "IGNORED") => summary.ignored += 1,
            _ => {
                summary.failed += 1;
                failed.push((name, status));
            }
        }
    }
    let mut logs: Vec<Value> = testlog
        .unwrap_or("")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    for (name, status) in failed {
        let printed = logs
            .iter()
            .position(|l| l["name"].as_str() == Some(name.as_str()))
            .map(|pos| logs.remove(pos))
            .map(|l| {
                let part = |k: &str| l[k].as_str().unwrap_or("").trim().to_string();
                format!("{}\n{}", part("stdout"), part("stderr")).trim().to_string()
            })
            .unwrap_or_else(|| meson_error_log(stdout, &name));
        let message = if printed.is_empty() {
            status
        } else {
            format!("{status}\n{}", clip_test_output(&strip_ansi(&printed)))
        };
        summary.failures.push(TestFailure::new(name, message));
    }
    if let Some(totals) = totals {
        (summary.passed, summary.failed, summary.ignored) = totals;
        summary.failures_omitted = (summary.failed as usize).saturating_sub(summary.failures.len());
    }
    Some(summary)
}

/// Remaining tests of an interrupted run, given the full list in execution order: how many
/// have no result and which of them were running with `threads` at a time.
pub fn unfinished_tests(all: &[String], seen: &[String], threads: usize) -> (usize, Vec<String>) {
    let mut seen: Vec<&String> = seen.iter().collect();
    let left: Vec<&String> = all
        .iter()
        .filter(|t| match seen.iter().position(|s| s == t) {
            Some(pos) => {
                seen.swap_remove(pos);
                false
            }
            None => true,
        })
        .collect();
    let running = left.iter().take(threads.max(1)).map(|t| t.to_string()).collect();
    (left.len(), running)
}

// ---------------------------------------------------------------------------
// Sanitizers, rustfmt, LLDB and GDB output
// ---------------------------------------------------------------------------

#[cfg(test)]
mod runner_output_tests {
    use super::*;

    #[test]
    fn counts_the_results_of_an_interrupted_binary() {
        let out = concat!(
            "running 2 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n\n---- b stdout ----\nboom\n\n",
            "failures:\n    b\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s\n",
            "running 4 tests\ntest c ... FAILED\ntest d - should panic ... ok\n",
        );
        let run = parse_libtest_run(out, "").unwrap();
        assert_eq!((run.summary.passed, run.summary.failed, run.filtered_out), (2, 2, 3));
        assert_eq!(run.interrupted.len(), 1);
        assert_eq!(run.interrupted[0].expected, 4);
        assert_eq!(run.interrupted[0].seen, vec!["c".to_string(), "d".to_string()]);
        let all: Vec<String> = ["c", "d", "e", "f"].map(String::from).to_vec();
        assert_eq!(
            unfinished_tests(&all, &run.interrupted[0].seen, 1),
            (2, vec!["e".to_string()])
        );
    }

    #[test]
    fn long_output_keeps_its_end_and_the_cause() {
        let noise = "some log line\n".repeat(400);
        let text = format!("start\n{noise}x.c:3: Assertion `n == 1' failed.\n{noise}the end");
        let cut = clip_log(&text, 1_000);
        assert!(cut.len() < 1_400, "{}", cut.len());
        for part in ["start", "Assertion `n == 1'", "the end", "bytes cut"] {
            assert!(cut.contains(part), "{part}");
        }
        // Multi-byte text is cut at character boundaries.
        assert!(clip_log(&"é―".repeat(900), 1_001).contains("bytes cut"));
    }

    #[test]
    fn mass_failures_are_detailed_named_and_counted() {
        let mut t = TestSummary {
            failed: 200,
            failures: (0..200)
                .map(|i| TestFailure::new(format!("t{i}"), "x".repeat(1_500)))
                .collect(),
            ..TestSummary::default()
        };
        t.compact(10, 40);
        assert_eq!(
            (t.failures.len(), t.failures_omitted, t.other_failed.len()),
            (10, 190, 41)
        );
        assert_eq!(t.other_failed[40], "(+150 more)");
        assert!(serde_json::to_string(&t).unwrap().len() < 9_000);
    }

    #[test]
    fn ctest_names_the_tests_still_running() {
        let out = concat!(
            "      Start  1: a\n1/3 Test  #1: a ................   Passed    0.01 sec\n",
            "      Start  2: b\n      Start  3: c d\n2/3 Test  #2: b ................***Failed    0.01 sec\n",
        );
        let t = parse_ctest(out).unwrap();
        assert_eq!((t.passed, t.failed, t.unfinished), (1, 1, 1));
        assert_eq!(t.running, vec!["c d".to_string()]);
    }

    #[test]
    fn meson_summary_does_not_count_failures_twice() {
        // Output of Meson 1.13, cut before it wrote its JSON log.
        let out = concat!(
            "1/3 m:passa OK              0.00s\n",
            "2/3 m:falha FAIL            0.09s   killed by signal 6 SIGABRT\n",
            ">>> UBSAN_OPTIONS=halt_on_error=1 /w/build/f\n",
            "――――――――――――――― ✀  ―――――――――――――――\nstderr:\nf: ../f.c:2: main: Assertion `x' failed.\n",
            "――――――――――――――――――――――――――――――――――\n\n",
            "3/3 m:OK OK        0.02s\n",
            "\nSummary of Failures:\n\n2/3 m:falha FAIL            0.09s   killed by signal 6 SIGABRT\n",
        );
        let t = parse_meson_test(out, None).unwrap();
        assert_eq!((t.passed, t.failed, t.failures.len()), (2, 1, 1));
        assert!(t.failures[0].message.contains("Assertion `x' failed."), "{t:?}");
        assert!(!t.failures[0].message.contains("UBSAN_OPTIONS"));
    }

    #[test]
    fn meson_totals_count_the_tests_that_quiet_hides() {
        let lines = "2/4 m / xp      UNEXPECTEDPASS  0.01s\n3/4 m / bad     FAIL            0.01s   exit status 1\n";
        // What a test printed is not a total.
        let printed = "――― ✀  ―――\nOk:   70\nFail:   7\n\nFull log written to elsewhere\n――――――\n";
        let end = "\nFull log written to /w/meson-logs/testlog.txt\n";
        let old = "\n\nOk:                 2   \nExpected Fail:      1   \nFail:               1   \nUnexpected Pass:    1   \nSkipped:            4   \nTimeout:            0   \n";
        let new = "\nOk:                2   \nExpected Fail:     1   \nFail:              1   \nUnexpected Pass:   1   \nSkipped:           4   \n";
        for totals in [old, new] {
            let t = parse_meson_test(&format!("{lines}{printed}{totals}{end}"), None).unwrap();
            assert_eq!((t.passed, t.failed, t.ignored), (3, 2, 4), "{totals}");
            assert_eq!((t.failures.len(), t.failures_omitted), (2, 0));
        }
        // Nothing but totals, as when every test passes; and a run cut before them.
        let t = parse_meson_test(&format!("\nOk:    5   \nFail:    0   \n{end}"), None).unwrap();
        assert_eq!((t.passed, t.failed), (5, 0));
        let t = parse_meson_test(lines, None).unwrap();
        assert_eq!((t.passed, t.failed), (0, 2));
        assert!(parse_meson_test("ninja: no work to do.\n", None).is_none());
    }

    #[test]
    fn ctest_repeated_runs_keep_the_last_result() {
        let out = concat!(
            "    Start 1: a (run 1/3)\n    Start 2: b (run 1/3)\n",
            "1/2 Test #2: b ....***Failed    0.00 sec\nTest #1: inner ....   Passed    0.01 sec\nflaked\n\n",
            "    Start 2: b (run 2/3)\n",
            "1/2 Test #1: a ....   Passed    0.01 sec\n",
            "    Test #2: b ....   Passed    0.01 sec\n",
        );
        let t = parse_ctest(out).unwrap();
        assert_eq!((t.passed, t.failed, t.unfinished), (2, 0, 0), "{t:?}");
        // Cut while the second attempt was running.
        let cut = &out[..out.find("    Test #2").unwrap()];
        let t = parse_ctest(cut).unwrap();
        assert_eq!((t.passed, t.failed, t.running), (1, 0, vec!["b".to_string()]));
        // Older CTest does not number the runs.
        let old = concat!(
            "    Start 1: a\n    Test #1: a ....   Passed    0.01 sec\n",
            "    Start 1: a\n1/1 Test #1: a ....***Failed    0.01 sec\nwhy\n",
        );
        let t = parse_ctest(old).unwrap();
        assert_eq!((t.passed, t.failed, t.unfinished), (0, 1, 0), "{t:?}");
        assert!(t.failures[0].message.contains("why"));
    }

    #[test]
    fn libtest_blocks_are_matched_with_their_own_result() {
        // The first `running` line belongs to the result; the second was printed by a test.
        let out = concat!(
            "running 2 tests\ntest a ... ok\nrunning 3 tests\ntest fake ... FAILED\ntest b ... ok\n\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
            "test alpha ... ok\ntest beta ... FAILED\n",
        );
        let mut run = parse_libtest_run(out, "").unwrap();
        assert!(run.interrupted.is_empty(), "{run:?}");
        assert_eq!((run.summary.passed, run.summary.failed), (2, 1));
        assert_eq!(run.loose_failures, vec!["beta".to_string()]);
        assert_eq!(run.discard_failures(), 1);
        assert_eq!((run.summary.failed, run.summary.failures.len()), (0, 0), "{run:?}");

        // Discarding a block takes back exactly what it added.
        let mut run = parse_libtest_run("running 2 tests\ntest c ... ok\ntest d ... FAILED\n", "").unwrap();
        assert_eq!((run.summary.passed, run.summary.failed), (1, 1));
        let part = run.interrupted.remove(0);
        assert_eq!(run.discard(&part).len(), 1);
        assert_eq!(run.summary, TestSummary::default());
    }
}
