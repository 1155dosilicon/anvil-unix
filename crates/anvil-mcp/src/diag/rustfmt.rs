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

/// Parse `cargo fmt --check` output: one diagnostic per unformatted hunk, with the
/// diff in `notes`.
pub fn parse_rustfmt_check(stdout: &str) -> Vec<CompilerDiagnostic> {
    let text = strip_ansi(stdout);
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut diff: Vec<&str> = Vec::new();
    let flush = |out: &mut Vec<CompilerDiagnostic>, diff: &mut Vec<&str>| {
        if let Some(d) = out.last_mut() {
            if !diff.is_empty() {
                let mut text = diff.join("\n");
                if text.len() > MAX_FAILURE_MESSAGE {
                    let mut end = MAX_FAILURE_MESSAGE;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    text.push('…');
                }
                d.notes.push(format!("diff:\n{}", text.trim_end()));
            }
        }
        diff.clear();
    };
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        if let Some((file, line_no)) = parse_rustfmt_header(line) {
            flush(&mut out, &mut diff);
            if out.len() >= MAX_DIAGNOSTICS {
                break;
            }
            let mut d = CompilerDiagnostic::new("error", "code is not rustfmt-formatted (run rust_cargo action=fmt)");
            d.file = Some(native_path(&file));
            d.line = Some(line_no);
            d.code = Some("rustfmt".into());
            out.push(d);
        } else if !out.is_empty() {
            diff.push(line);
        }
    }
    flush(&mut out, &mut diff);
    out
}
