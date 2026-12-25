//! Sanitizer reports and generic error lines.

use super::*;

/// The `SUMMARY: AddressSanitizer: heap-buffer-overflow <file>:4:39 in main` line that
/// ASan/UBSan/LSan print last, without the `SUMMARY: ` prefix.
pub fn sanitizer_summary(stderr: &str) -> Option<String> {
    let summaries: Vec<(&str, &str)> = stderr
        .lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("SUMMARY: ")?;
            let (tool, _) = rest.split_once(": ")?;
            tool.ends_with("Sanitizer").then_some((tool, rest))
        })
        .collect();
    // A memory error (ASan & co.) ends the program and matters most: its last SUMMARY.
    // ASan prints `dir\sub/file.cpp`: make the path consistently native.
    if let Some((_, rest)) = summaries.iter().rev().find(|(t, _)| *t != "UndefinedBehaviorSanitizer") {
        return Some(clip(&native_path(rest), 300));
    }
    // UBSan reports and keeps going (exit code 0): its `file:line:col: runtime error: ...`
    // lines say more than `SUMMARY: ... undefined-behavior file:line`.
    let mut hits = stderr.lines().filter(|l| is_ubsan_line(l));
    if let Some(first) = hits.next() {
        let more = hits.count();
        let extra = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        return Some(clip(
            &format!("UndefinedBehaviorSanitizer: {}{extra}", native_path(first.trim())),
            300,
        ));
    }
    summaries.last().map(|(_, rest)| clip(&native_path(rest), 300))
}

/// `file:line:col: runtime error: ...`, as UBSan writes it. Interpreters use the same words with
/// only a line (`script.lua:3: runtime error: ...`) or no location.
fn is_ubsan_line(line: &str) -> bool {
    line.trim()
        .split_once(": runtime error: ")
        .and_then(|(at, _)| split_location(at))
        .is_some_and(|(_, _, col)| col.is_some())
}

/// Drop the bulky, low-value parts of ASan/LSan/TSan/MSan reports: the shadow-memory dump and its
/// legend, `=====` rulers, libc startup frames and `(BuildId: ...)` suffixes. The error, the
/// project's stack frames, allocation sites and the program's own output are kept.
/// `None` when `text` has no sanitizer report or nothing was dropped.
pub fn compact_sanitizer_report(text: &str) -> Option<String> {
    if !text.lines().any(|l| l.contains("Sanitizer: ")) {
        return None;
    }
    #[derive(PartialEq)]
    enum Block {
        None,
        Shadow,
        Legend,
    }
    let mut block = Block::None;
    let mut dropped = false;
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if line.starts_with("Shadow bytes around the buggy address") {
            block = Block::Shadow;
            dropped = true;
            continue;
        }
        if line.starts_with("Shadow byte legend") {
            block = Block::Legend;
            dropped = true;
            continue;
        }
        let in_block = match block {
            Block::None => false,
            Block::Shadow => line.starts_with("  0x") || line.starts_with("=>0x"),
            Block::Legend => line.starts_with("  "),
        };
        if in_block {
            dropped = true;
            continue;
        }
        block = Block::None;

        let t = line.trim();
        let ruler = t.len() >= 60 && t.bytes().all(|b| b == b'=');
        let is_frame = t.starts_with('#') && t.contains(" 0x");
        let startup_frame = is_frame
            && [" in __libc_start_call_main", " in __libc_start_main", " in _start "]
                .iter()
                .any(|f| t.contains(f));
        if ruler || startup_frame {
            dropped = true;
            continue;
        }
        match line.rfind(" (BuildId: ") {
            Some(at) if is_frame => {
                dropped = true;
                out.push_str(&line[..at]);
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    dropped.then_some(out)
}

/// First line of `texts` that reports an error (`Error: no checks enabled.`,
/// `error: ...`, `fatal ...`), for summaries of failures nothing else explains.
pub fn first_error_line(texts: &[&str]) -> Option<String> {
    texts.iter().flat_map(|t| t.lines()).find_map(|l| {
        let t = l.trim();
        let lower = t.to_ascii_lowercase();
        let is_error = lower.starts_with("error")
            || lower.starts_with("fatal")
            || lower.contains(": error")
            || lower.contains(": fatal");
        (is_error && t.len() > 5).then(|| clip(t, 200))
    })
}

/// Remove ANSI color/charset escapes (`ESC[31m`, `ESC(B`).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if n.is_ascii_alphabetic() {
                            break;
                        }
                    }
                    continue;
                }
                Some('(' | ')') => {
                    chars.next();
                    let _ = chars.next();
                    continue;
                }
                _ => {}
            }
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn only_the_ubsan_format_counts_as_undefined_behavior() {
        for text in [
            "script.lua:3: runtime error: division by zero",
            "app: runtime error: out of cheese",
            "main.c: runtime error: x",
        ] {
            assert_eq!(sanitizer_summary(text), None, "{text}");
        }
        assert!(sanitizer_summary("/w/ub.c:6:5: runtime error: division by zero").is_some());
    }
}
