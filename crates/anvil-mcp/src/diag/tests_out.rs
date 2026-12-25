//! Test runners: libtest, CTest and Meson.

use super::*;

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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TestSummary {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<TestFailure>,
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

/// Parse libtest's human output (all test binaries of a `cargo test` run).
pub fn parse_libtest(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let (mut line_pass, mut line_fail, mut line_ignored) = (0u32, 0u32, 0u32);
    let mut saw_result = false;
    let mut saw_any = false;
    let mut failed_names: Vec<String> = Vec::new();
    let mut blocks: Vec<(String, Vec<&str>)> = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(rest) = line.strip_prefix("test result: ") {
            saw_result = true;
            summary.passed += count_before(rest, " passed").unwrap_or(0);
            summary.failed += count_before(rest, " failed").unwrap_or(0);
            summary.ignored += count_before(rest, " ignored").unwrap_or(0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some((name, status)) = rest.rsplit_once(" ... ") {
                saw_any = true;
                let status = status.trim();
                if status.starts_with("ok") {
                    line_pass += 1;
                } else if status.starts_with("FAILED") {
                    line_fail += 1;
                    failed_names.push(name.trim().to_string());
                } else if status.starts_with("ignored") {
                    line_ignored += 1;
                }
            }
            continue;
        }
        if let Some(name) = line.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")) {
            let mut body = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                if l.starts_with("---- ") || l == "failures:" || l.starts_with("test result: ") {
                    break;
                }
                body.push(l);
                i += 1;
            }
            blocks.push((name.to_string(), body));
        }
    }
    if !saw_any && !saw_result {
        return None;
    }
    if !saw_result {
        summary.passed = line_pass;
        summary.failed = line_fail;
        summary.ignored = line_ignored;
    }
    for name in failed_names {
        let body = blocks
            .iter()
            .position(|(n, _)| *n == name)
            .map(|pos| blocks.remove(pos).1)
            .unwrap_or_default();
        let mut failure = TestFailure {
            name: name.clone(),
            message: String::new(),
            file: None,
            line: None,
            col: None,
            output: None,
        };
        let panic_idx = body.iter().position(|l| l.contains("panicked at "));
        let mut msg_lines: Vec<&str> = Vec::new();
        if let Some(pi) = panic_idx {
            let printed = clip(&body[..pi].join("\n"), MAX_FAILURE_MESSAGE);
            if !printed.is_empty() {
                failure.output = Some(printed);
            }
            let after = body[pi].split_once("panicked at ").map(|(_, r)| r).unwrap_or("");
            // 1.73+: `panicked at src\main.rs:8:30:` + message lines.
            // Older: `panicked at 'msg', src/main.rs:8:30`.
            if let Some(stripped) = after.strip_prefix('\'') {
                if let Some((msg, loc)) = stripped.rsplit_once("', ") {
                    msg_lines.push(msg);
                    if let Some((f, l, c)) = split_location(loc) {
                        failure.file = Some(f);
                        failure.line = Some(l);
                        failure.col = c;
                    }
                }
            } else if let Some((f, l, c)) = split_location(after) {
                failure.file = Some(f);
                failure.line = Some(l);
                failure.col = c;
            }
            for l in &body[pi + 1..] {
                if l.starts_with("note: run with `RUST_BACKTRACE") || l.starts_with("stack backtrace:") {
                    break;
                }
                msg_lines.push(l);
            }
        } else {
            msg_lines.extend(body.iter().copied());
        }
        failure.message = clip(&msg_lines.join("\n"), MAX_FAILURE_MESSAGE);
        if failure.message.is_empty() {
            failure.message = "test failed (no output captured)".into();
        }
        summary.failures.push(failure);
    }
    Some(summary)
}

/// Parse `ctest --output-on-failure` output.
pub fn parse_ctest(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let mut saw_any = false;
    let is_test_line = |l: &str| -> Option<(String, String)> {
        let t = l.trim_start();
        let (counter, rest) = t.split_once(" Test ")?;
        let (n, m) = counter.split_once('/')?;
        if n.trim().parse::<u32>().is_err() || m.trim().parse::<u32>().is_err() {
            return None;
        }
        let rest = rest.trim_start().strip_prefix('#')?;
        let (_, rest) = rest.split_once(": ")?;
        let name_end = rest.find(" .").or_else(|| rest.find("***")).unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_string();
        let status = rest[name_end..].trim_start_matches([' ', '.']).trim();
        // Strip the trailing "0.01 sec".
        let status = status
            .rsplit_once("   ")
            .map(|(s, t)| if t.trim().ends_with("sec") { s } else { status })
            .unwrap_or(status)
            .trim()
            .to_string();
        Some((name, status))
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let Some((name, status)) = is_test_line(line) else {
            continue;
        };
        saw_any = true;
        let st = status.trim_start_matches('*');
        if st.starts_with("Passed") {
            summary.passed += 1;
            continue;
        }
        if st.contains("Disabled") || st.starts_with("Skipped") {
            summary.ignored += 1;
            continue;
        }
        summary.failed += 1;
        let mut output = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            let t = l.trim_start();
            if is_test_line(l).is_some()
                || t.starts_with("Start ")
                    && t[6..]
                        .split(':')
                        .next()
                        .is_some_and(|n| n.trim().parse::<u32>().is_ok())
                || t.contains("% tests passed")
            {
                break;
            }
            output.push(l);
            i += 1;
        }
        let out_text = output.join("\n");
        let message = if out_text.trim().is_empty() {
            st.trim_end_matches(char::is_whitespace).to_string()
        } else {
            format!("{st}\n{}", out_text.trim())
        };
        summary.failures.push(TestFailure {
            name,
            message: clip(&message, MAX_FAILURE_MESSAGE),
            file: None,
            line: None,
            col: None,
            output: None,
        });
    }
    saw_any.then_some(summary)
}

/// Parse `meson test --print-errorlogs` output into a structured [`TestSummary`].
pub fn parse_meson_test(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let mut saw_any = false;
    let mut failed_names: Vec<(String, String)> = Vec::new();
    let mut detail_blocks: Vec<(String, Vec<&str>)> = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let t = line.trim();
        // Match `1/3 test_name   OK   0.01s` or `2/3 bad_test   FAIL   0.02s   exit status 1`.
        if let Some((counter, rest)) = t.split_once(' ') {
            if let Some((n, m)) = counter.split_once('/') {
                if n.parse::<u32>().is_ok() && m.parse::<u32>().is_ok() {
                    let tokens: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(status_idx) = tokens.iter().position(|tok| {
                        matches!(
                            *tok,
                            "OK" | "EXPECTEDFAIL" | "FAIL" | "UNEXPECTEDPASS" | "TIMEOUT" | "SKIP" | "ERROR"
                        )
                    }) {
                        saw_any = true;
                        let name = tokens[..status_idx].join(" ");
                        let status = tokens[status_idx];
                        match status {
                            "OK" | "EXPECTEDFAIL" => summary.passed += 1,
                            "SKIP" => summary.ignored += 1,
                            _ => {
                                summary.failed += 1;
                                let extra = tokens[status_idx..].join(" ");
                                failed_names.push((name, extra));
                            }
                        }
                        continue;
                    }
                }
            }
        }
        // Detail blocks under `--print-errorlogs`: `▶ 2/3 bad_test ...`
        if let Some(rest) = t.strip_prefix("▶ ").or_else(|| t.strip_prefix("> ")) {
            let header = rest.trim();
            let mut body = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                let lt = l.trim();
                if lt.starts_with("▶ ")
                    || lt.starts_with("Summary of Failures:")
                    || lt.starts_with("Ok:")
                    || lt.starts_with("Full log written to")
                {
                    break;
                }
                if !lt.is_empty() && !lt.chars().all(|c| c == '─' || c == '-') {
                    body.push(l);
                }
                i += 1;
            }
            detail_blocks.push((header.to_string(), body));
        }
    }

    if !saw_any {
        return None;
    }
    for (name, status_line) in failed_names {
        let mut msg = status_line;
        if let Some(pos) = detail_blocks.iter().position(|(h, _)| h.contains(&name)) {
            let (_, body) = detail_blocks.remove(pos);
            let joined = body.join("\n");
            if !joined.trim().is_empty() {
                msg = format!("{msg}\n{}", joined.trim());
            }
        }
        summary.failures.push(TestFailure {
            name,
            message: clip(&msg, MAX_FAILURE_MESSAGE),
            file: None,
            line: None,
            col: None,
            output: None,
        });
    }
    Some(summary)
}

// ---------------------------------------------------------------------------
// Sanitizers, rustfmt, LLDB and GDB output
// ---------------------------------------------------------------------------
