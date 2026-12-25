//! `cargo fmt --check` output.

use super::*;

/// `Diff in <file>:16:` (rustfmt 1.8+) or `Diff in <file> at line 16:` (older).
pub(super) fn parse_rustfmt_header(line: &str) -> Option<(String, u32)> {
    let rest = line.trim_end().strip_prefix("Diff in ")?.strip_suffix(':')?;
    if let Some((file, l)) = rest.rsplit_once(" at line ") {
        return Some((file.to_string(), l.trim().parse().ok()?));
    }
    let (file, l) = rest.rsplit_once(':')?;
    Some((file.to_string(), l.trim().parse().ok()?))
}

/// Parse `cargo fmt --check` output: one diagnostic per file, naming the lines of its hunks.
/// `with_diff` adds the diff in `notes`.
pub fn parse_rustfmt_check(stdout: &str, with_diff: bool) -> Vec<CompilerDiagnostic> {
    let text = strip_ansi(stdout);
    let mut hunks: Vec<(String, u32, Vec<&str>)> = Vec::new();
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        if let Some((file, line_no)) = parse_rustfmt_header(line) {
            hunks.push((file, line_no, Vec::new()));
        } else if let Some((_, _, diff)) = hunks.last_mut() {
            diff.push(line);
        }
    }
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut by_file: HashMap<String, (usize, Vec<u32>)> = HashMap::new();
    for (file, line_no, diff) in hunks {
        let (idx, lines) = by_file.entry(file.clone()).or_insert_with(|| {
            let mut d = CompilerDiagnostic::new("error", "");
            d.file = Some(native_path(&file));
            d.line = Some(line_no);
            d.code = Some("rustfmt".into());
            out.push(d);
            (out.len() - 1, Vec::new())
        });
        // A file shared by several targets is reported once per target.
        if lines.contains(&line_no) {
            continue;
        }
        lines.push(line_no);
        if with_diff && !diff.is_empty() {
            let mut text = diff.join("\n").trim_end().to_string();
            if text.len() > MAX_FAILURE_MESSAGE {
                text = clip(&text, MAX_FAILURE_MESSAGE);
            }
            out[*idx].push_note(format!("diff at line {line_no}:\n{text}"));
        }
    }
    for (idx, lines) in by_file.values() {
        out[*idx].message = format!("not rustfmt-formatted at {}", line_list(lines));
    }
    out
}

/// `line 3`, `lines 3, 9, 14 (+12 more)`.
pub(super) fn line_list(lines: &[u32]) -> String {
    const SHOWN: usize = 8;
    let shown: Vec<String> = lines.iter().take(SHOWN).map(u32::to_string).collect();
    let more = lines.len().saturating_sub(SHOWN);
    format!(
        "line{} {}{}",
        if lines.len() == 1 { "" } else { "s" },
        shown.join(", "),
        if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        }
    )
}

/// `clang-format --dry-run` reports the same message for every line: fold them into one
/// diagnostic per file. Anything else (a bad `.clang-format`) is kept as it is.
pub fn fold_clang_format(diags: Vec<CompilerDiagnostic>) -> Vec<CompilerDiagnostic> {
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut by_file: HashMap<Option<String>, (usize, Vec<u32>)> = HashMap::new();
    for d in diags {
        if !d.message.starts_with("code should be clang-formatted") {
            out.push(d);
            continue;
        }
        let line = d.line.unwrap_or(0);
        let (_, lines) = by_file.entry(d.file.clone()).or_insert_with(|| {
            let mut first = d;
            first.code = Some("clang-format".into());
            first.col = None;
            out.push(first);
            (out.len() - 1, Vec::new())
        });
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
    for (idx, lines) in by_file.values() {
        out[*idx].message = format!("not clang-formatted at {}", line_list(lines));
    }
    out
}

/// `error: message` followed by ` --> file:line:col`: rustc-style text, which rustfmt prints
/// on stderr for a file it cannot parse.
pub fn parse_rustc_text(stderr: &str) -> Vec<CompilerDiagnostic> {
    let mut sink = DiagSink::default();
    let mut message: Option<&str> = None;
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("error") {
            message = rest.split_once(": ").map(|(_, m)| m.trim());
        } else if let Some(loc) = line.trim_start().strip_prefix("--> ") {
            if let (Some(m), Some((file, l, c))) = (message.take(), split_location(loc)) {
                let mut d = CompilerDiagnostic::new("error", m);
                d.file = Some(file);
                d.line = Some(l);
                d.col = c;
                sink.push(d);
            }
        }
    }
    sink.out
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn one_diagnostic_per_unformatted_file() {
        let mut out = String::new();
        for line in 1..=20 {
            out.push_str(&format!("Diff in /w/a.rs:{line}:\n-x\n+y\n"));
        }
        out.push_str("Diff in /w/b.rs:7:\n-x\n+y\n");
        let d = parse_rustfmt_check(&out, false);
        assert_eq!(d.len(), 2);
        assert_eq!(
            d[0].message,
            "not rustfmt-formatted at lines 1, 2, 3, 4, 5, 6, 7, 8 (+12 more)"
        );
        assert_eq!(d[1].message, "not rustfmt-formatted at line 7");
        assert!(d[0].notes.is_empty());
        assert_eq!(parse_rustfmt_check(&out, true)[0].notes.len(), 20);
    }

    #[test]
    fn syntax_errors_found_by_rustfmt_are_not_lost() {
        let d = parse_rustc_text("error: expected `;`, found `}`\n --> /w/src/lib.rs:2:14\n  |\n");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].short(), "/w/src/lib.rs:2:14: expected `;`, found `}`");
    }
}
