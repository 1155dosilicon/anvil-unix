//! LLDB and GDB transcripts.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Frame {
    pub index: u32,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LldbOutcome {
    pub launched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub backtrace: Vec<Frame>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved_breakpoints: Vec<String>,
}

/// `frame #0: 0x00007ff7 crash.exe`deref(p=0x0) at crash.cpp:2:28`
pub(super) fn parse_frame(line: &str) -> Option<Frame> {
    let t = line.trim_start().trim_start_matches('*').trim_start();
    let rest = t.strip_prefix("frame #")?;
    let (idx, rest) = rest.split_once(':')?;
    let index: u32 = idx.trim().parse().ok()?;
    let rest = rest.trim();
    // Drop the address.
    let rest = match rest.split_once(' ') {
        Some((addr, r)) if addr.starts_with("0x") => r.trim(),
        _ => rest,
    };
    let (module, func_part) = match rest.split_once('`') {
        Some((m, f)) => (Some(m.trim().to_string()), f),
        None => (None, rest),
    };
    let (function, loc) = match func_part.rsplit_once(" at ") {
        Some((f, l)) => (f.trim(), Some(l.trim())),
        None => (func_part.trim(), None),
    };
    let mut frame = Frame {
        index,
        function: function.to_string(),
        module,
        file: None,
        line: None,
        col: None,
    };
    if let Some((f, l, c)) = loc.and_then(split_location) {
        frame.file = Some(f);
        frame.line = Some(l);
        frame.col = c;
    }
    Some(frame)
}

pub(super) fn extract_lldb_bp_spec(cmd: &str) -> String {
    let rest = cmd.strip_prefix("(lldb) breakpoint set ").unwrap_or(cmd).trim();
    if let Some(after) = rest.strip_prefix("--name ") {
        return after.trim().trim_matches('"').to_string();
    }
    if let Some(after_file) = rest.strip_prefix("--file ") {
        if let Some((f, l)) = after_file.split_once(" --line ") {
            return format!("{}:{}", f.trim().trim_matches('"'), l.trim());
        }
    }
    rest.to_string()
}

/// Extract stop reason, exit status, backtrace and frame variables from an `lldb -b` transcript.
pub fn parse_lldb(transcript: &str) -> LldbOutcome {
    let mut out = LldbOutcome::default();
    let lines: Vec<&str> = transcript.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut frames: Vec<Frame> = Vec::new();
    let mut in_vars = false;
    let mut last_bp_spec: Option<String> = None;
    for line in &lines {
        let t = line.trim();
        if t.starts_with("(lldb) ") {
            if t.starts_with("(lldb) breakpoint set ") {
                last_bp_spec = Some(extract_lldb_bp_spec(t));
            } else {
                last_bp_spec = None;
            }
            in_vars = t == "(lldb) frame variable" || t.starts_with("(lldb) frame variable ");
            if in_vars {
                out.variables.clear();
            }
            continue;
        }
        if t.contains("no locations (pending)") || t.contains("Unable to resolve breakpoint to any actual locations") {
            let label = last_bp_spec.clone().unwrap_or_else(|| t.to_string());
            if !out.unresolved_breakpoints.contains(&label) {
                out.unresolved_breakpoints.push(label);
            }
            continue;
        }
        if t.starts_with("Process ") && (t.contains(" launched") || t.contains(" stopped")) {
            out.launched = true;
        }
        if let Some(rest) = t.split_once(" exited with status = ").map(|(_, r)| r) {
            out.launched = true;
            out.exit_status = rest.split_whitespace().next().and_then(|n| n.parse().ok());
            in_vars = false;
            continue;
        }
        if let Some((_, reason)) = t.split_once("stop reason = ") {
            out.stop_reason = Some(reason.trim().to_string());
            continue;
        }
        if let Some(frame) = parse_frame(line) {
            // The stop print repeats frame #0; a later backtrace replaces it.
            if frame.index == 0 {
                frames.clear();
            }
            frames.push(frame);
            continue;
        }
        if in_vars && !t.is_empty() && out.variables.len() < 40 {
            out.variables.push(t.to_string());
        }
    }
    out.backtrace = frames;
    out
}

/// Sentinel lines echoed by `debug_run` around `info args` / `info locals` in GDB batch mode.
pub const GDB_VARS_BEGIN: &str = "---ANVIL-VARS---";
pub const GDB_VARS_END: &str = "---ANVIL-END-VARS---";

/// Parse a GDB backtrace frame line:
/// `#0  helper (x=20) at /path/dbg.c:1`
/// `#1  0x0000555555555169 in main () at /path/dbg.c:2`
/// `#2  0x00007ffff7... in __libc_start_main () from /lib64/libc.so.6`
pub(super) fn parse_gdb_frame(line: &str) -> Option<Frame> {
    let t = line.trim_start();
    let rest = t.strip_prefix('#')?;
    let (idx_str, rest) = rest.split_once(char::is_whitespace)?;
    let index: u32 = idx_str.parse().ok()?;
    let mut rest = rest.trim_start();
    if let Some((addr, after)) = rest.split_once(" in ") {
        if addr.trim().starts_with("0x") {
            rest = after.trim_start();
        }
    }
    let (rest, module) = match rest.rsplit_once(" from ") {
        Some((before, m)) => (before.trim_end(), Some(m.trim().to_string())),
        None => (rest, None),
    };
    let (function, loc) = match rest.rsplit_once(" at ") {
        Some((f, l)) => (f.trim(), Some(l.trim())),
        None => (rest.trim(), None),
    };
    if function.is_empty() {
        return None;
    }
    let mut frame = Frame {
        index,
        function: function.to_string(),
        module,
        file: None,
        line: None,
        col: None,
    };
    if let Some((f, l, c)) = loc.and_then(split_location) {
        frame.file = Some(f);
        frame.line = Some(l);
        frame.col = c;
    }
    Some(frame)
}

/// GDB prints `[Inferior 1 (process N) exited with code 01]` in octal (with leading `0`).
pub(super) fn parse_gdb_exit_code(raw: &str) -> Option<i32> {
    let s = raw.trim().trim_end_matches(']');
    if let Some(oct) = s.strip_prefix('0').filter(|r| !r.is_empty()) {
        i32::from_str_radix(oct, 8).ok()
    } else {
        s.parse().ok()
    }
}

/// Extract stop reason, exit status, backtrace and frame variables from a `gdb --batch` transcript.
pub fn parse_gdb(transcript: &str) -> LldbOutcome {
    let mut out = LldbOutcome::default();
    let mut in_vars = false;
    for line in transcript.lines().map(|l| l.trim_end_matches('\r')) {
        let t = line.trim();
        if t == GDB_VARS_BEGIN {
            in_vars = true;
            out.variables.clear();
            continue;
        }
        if t == GDB_VARS_END {
            in_vars = false;
            continue;
        }
        if in_vars {
            if !t.is_empty()
                && t != "No arguments."
                && t != "No locals."
                && !t.starts_with("No frame selected")
                && out.variables.len() < 40
            {
                out.variables.push(t.to_string());
            }
            continue;
        }
        if t.starts_with("Starting program:") || t.starts_with("[Thread debugging using ") {
            out.launched = true;
            continue;
        }
        if t.starts_with("[Inferior ") {
            out.launched = true;
            if t.contains("exited normally") {
                out.exit_status = Some(0);
            } else if let Some((_, code)) = t.split_once("exited with code ") {
                out.exit_status = parse_gdb_exit_code(code);
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("Program received signal ") {
            out.launched = true;
            out.stop_reason = Some(format!("signal {rest}"));
            continue;
        }
        if let Some((bp_head, _)) = t.split_once(", ") {
            if bp_head.starts_with("Breakpoint ") {
                out.launched = true;
                out.stop_reason = Some(bp_head.to_ascii_lowercase());
                continue;
            }
        }
        if (t.starts_with("Function \"") && t.ends_with("not defined."))
            || t.starts_with("No source file named ")
            || (t.starts_with("No line ") && t.contains(" in file "))
        {
            if !out.unresolved_breakpoints.contains(&t.to_string()) {
                out.unresolved_breakpoints.push(t.to_string());
            }
            continue;
        }
        if let Some(frame) = parse_gdb_frame(line) {
            out.launched = true;
            if frame.index == 0 {
                out.backtrace.clear();
            }
            out.backtrace.push(frame);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Valgrind & strace structured parsers
// ---------------------------------------------------------------------------
