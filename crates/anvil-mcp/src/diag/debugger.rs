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

/// How many frames `debug_run` asks the debugger for. Unwinding a runaway recursion to its end
/// takes many seconds and megabytes.
pub const BACKTRACE_REQUEST: usize = 100;
/// Frames kept from the innermost and the outermost end of a long backtrace.
const BACKTRACE_HEAD: usize = 30;
const BACKTRACE_TAIL: usize = 10;
/// Frames kept of a stack of unknown depth, almost always a runaway recursion.
const BACKTRACE_DEEP: usize = 20;

/// Shorten `frames`. Returns how many were left out, and whether the stack goes on beyond what the
/// debugger was asked for (its total depth is then unknown).
pub fn limit_backtrace(frames: &mut Vec<Frame>) -> (usize, bool) {
    let total = frames.len();
    let deeper = total >= BACKTRACE_REQUEST;
    if total > BACKTRACE_HEAD + BACKTRACE_TAIL {
        if deeper {
            // The last ones are not the outermost, so they say nothing more than the first.
            frames.truncate(BACKTRACE_DEEP);
        } else {
            frames.drain(BACKTRACE_HEAD..total - BACKTRACE_TAIL);
        }
    }
    (total - frames.len(), deeper)
}

/// Cut the panic machinery above the code that panicked and the runtime below `main` (or below
/// the thread's closure).
fn trim_panic_frames(mut frames: Vec<Frame>) -> Vec<Frame> {
    if let Some(mut end) = frames
        .iter()
        .position(|f| f.function.contains("__rust_begin_short_backtrace"))
    {
        if end > 1 && frames[end - 1].function.contains("FnOnce") {
            end -= 1;
        }
        frames.truncate(end);
    }
    let machinery = |f: &Frame| {
        [
            "core::panicking::",
            "std::panicking::",
            "rust_panic",
            "rust_begin_unwind",
            "__rust_end_short_backtrace",
            "::unwrap_failed",
            "::expect_failed",
        ]
        .iter()
        .any(|m| f.function.contains(m))
    };
    if let Some(last) = frames.iter().take(25).rposition(machinery) {
        if last + 1 < frames.len() {
            frames.drain(..=last);
        }
    }
    frames
}

/// Follows `thread 'main' (123) panicked at src/main.rs:3:5:` and the message on the next line.
#[derive(Default)]
struct PanicWatch {
    message: Option<String>,
    wants_text: bool,
}

impl PanicWatch {
    fn line(&mut self, t: &str) {
        if self.wants_text {
            self.wants_text = false;
            if let Some(m) = &mut self.message {
                m.push(' ');
                m.push_str(&clip(t, 300));
            }
        } else if let Some((who, rest)) = t.split_once(" panicked at ") {
            if who.starts_with("thread ") {
                self.message = Some(clip(rest, 300));
                self.wants_text = rest.ends_with(':');
            }
        }
    }
}

/// Number of the fatal signals a debugger stops on.
fn signal_number(reason: &str) -> Option<i32> {
    let name = reason.strip_prefix("signal ")?;
    let name = &name[..name.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(name.len())];
    Some(match name {
        "SIGILL" => 4,
        "SIGTRAP" => 5,
        "SIGABRT" => 6,
        "SIGBUS" => 7,
        "SIGFPE" => 8,
        "SIGKILL" => 9,
        "SIGSEGV" => 11,
        "SIGPIPE" => 13,
        "SIGALRM" => 14,
        "SIGTERM" => 15,
        "SIGSYS" => 31,
        _ => return None,
    })
}

/// State of the debugged program at the end of a debugger transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LldbOutcome {
    pub launched: bool,
    /// The program stopped at least once, whatever happened later.
    #[serde(skip)]
    pub ever_stopped: bool,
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
    /// Location and message of the last Rust panic, and its frames without the panic machinery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panic: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub panic_backtrace: Vec<Frame>,
    /// Frames of the panic backtrace that were cut as machinery.
    #[serde(skip)]
    pub panic_frames_cut: usize,
}

impl LldbOutcome {
    /// The program stopped again: what was known about the previous stop is stale.
    fn stopped(&mut self, reason: String) {
        self.launched = true;
        self.ever_stopped = true;
        self.stop_reason = Some(reason);
        self.exit_status = None;
        self.backtrace.clear();
        self.variables.clear();
    }

    /// The program ended. Resuming after a fatal signal only delivers it: the crash stays the
    /// result, and the "status" some debuggers print is the signal number.
    fn exited(&mut self, status: Option<i32>) {
        self.launched = true;
        let fatal = self.stop_reason.as_deref().and_then(signal_number);
        if fatal.is_some() && fatal == status {
            return;
        }
        self.exit_status = status;
        self.stop_reason = None;
        self.backtrace.clear();
        self.variables.clear();
    }

    fn set_panic_backtrace(&mut self, frames: Vec<Frame>) {
        let total = frames.len();
        self.panic_backtrace = trim_panic_frames(frames);
        self.panic_frames_cut = total - self.panic_backtrace.len();
    }
}

/// A line of a variable listing. The indentation tells members from variables.
fn clip_variable(line: &str) -> String {
    let indent = line.len() - line.trim_start().len();
    format!("{}{}", &line[..indent], clip(line, 300))
}

/// Does `frames` start where Rust's runtime begins to unwind a panic?
fn is_panic_stop(frames: &[Frame]) -> bool {
    frames.first().is_some_and(|f| f.function.contains("rust_panic"))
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
        function: clip(function, 200),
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
    let rest = cmd.strip_prefix("breakpoint set ").unwrap_or(cmd).trim();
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

/// Extract the final state of the program from an LLDB transcript.
///
/// Commands are echoed as `(lldb) command`. Frames are only read after `thread backtrace`: other
/// commands (`frame select 1`) print lines that look the same.
pub fn parse_lldb(transcript: &str) -> LldbOutcome {
    #[derive(PartialEq)]
    enum Section {
        Other,
        Backtrace,
        Variables,
    }
    let mut out = LldbOutcome::default();
    let mut panic = PanicWatch::default();
    let mut section = Section::Other;
    let mut frames: Vec<Frame> = Vec::new();
    // Only the first of each after a stop: later ones may describe another selected frame.
    let (mut have_frames, mut have_vars) = (false, false);
    let mut wants_reason = false;
    let mut wants_frame = false;
    // `thread list` and `process status` repeat the current stop; it is not a new one.
    let mut repeats_stop = false;
    // Breakpoint being set, until LLDB confirms it.
    let mut last_bp_spec: Option<String> = None;
    // Unresolved breakpoints as (number, spec): a library loaded later may resolve them.
    let mut pending: Vec<(String, String)> = Vec::new();

    fn close_backtrace(out: &mut LldbOutcome, frames: &mut Vec<Frame>, have_frames: &mut bool) {
        let frames = std::mem::take(frames);
        // Unless the user asked to stop there.
        if is_panic_stop(&frames) && !is_panic_stop(&out.backtrace) {
            out.set_panic_backtrace(frames);
        } else if !frames.is_empty() && out.stop_reason.is_some() && !*have_frames {
            out.backtrace = frames;
            *have_frames = true;
        }
    }

    for line in transcript.lines().map(|l| l.trim_end_matches('\r')) {
        let t = line.trim();
        if let Some(cmd) = t.strip_prefix("(lldb) ").map(str::trim) {
            close_backtrace(&mut out, &mut frames, &mut have_frames);
            if let Some(rejected) = last_bp_spec.take() {
                pending.push((String::new(), rejected));
            }
            repeats_stop = cmd == "thread list" || cmd.starts_with("process status");
            last_bp_spec = cmd.starts_with("breakpoint set ").then(|| extract_lldb_bp_spec(cmd));
            section = if cmd == "thread backtrace" || cmd.starts_with("thread backtrace -c ") {
                Section::Backtrace
            } else if cmd == "frame variable" && !have_vars && out.stop_reason.is_some() {
                have_vars = true;
                Section::Variables
            } else {
                Section::Other
            };
            continue;
        }
        panic.line(t);
        if let Some((number, rest)) = t.strip_prefix("Breakpoint ").and_then(|r| r.split_once(": ")) {
            let spec = last_bp_spec.take();
            if rest.contains("no locations (pending)") {
                pending.push((number.to_string(), spec.unwrap_or_else(|| t.to_string())));
            }
            continue;
        }
        if let Some((_, number)) = t
            .split_once(" added to breakpoint ")
            .filter(|(n, _)| n.ends_with(" location") || n.ends_with(" locations"))
        {
            pending.retain(|(n, _)| n != number.trim_end_matches('.'));
            continue;
        }
        if t.starts_with("Process ") {
            if t.contains(" launched") {
                out.launched = true;
                continue;
            }
            if t.ends_with(" stopped") {
                if repeats_stop {
                    continue;
                }
                close_backtrace(&mut out, &mut frames, &mut have_frames);
                section = Section::Other;
                wants_reason = true;
                continue;
            }
            if let Some((_, rest)) = t.split_once(" exited with status = ") {
                close_backtrace(&mut out, &mut frames, &mut have_frames);
                section = Section::Other;
                out.exited(rest.split_whitespace().next().and_then(|n| n.parse().ok()));
                continue;
            }
        }
        if wants_reason {
            if let Some((_, reason)) = t.split_once("stop reason = ") {
                out.stopped(reason.trim().to_string());
                (wants_reason, wants_frame) = (false, true);
                (have_frames, have_vars) = (false, false);
                continue;
            }
        }
        if section == Section::Backtrace || wants_frame {
            if let Some(frame) = parse_frame(line) {
                if section == Section::Backtrace {
                    frames.push(frame);
                } else {
                    // Printed with the stop; the backtrace replaces it.
                    out.backtrace = vec![frame];
                    wants_frame = false;
                }
                continue;
            }
        }
        if section == Section::Variables && !t.is_empty() {
            out.variables.push(clip_variable(line));
        }
    }
    close_backtrace(&mut out, &mut frames, &mut have_frames);
    for (_, spec) in pending {
        if !out.unresolved_breakpoints.contains(&spec) {
            out.unresolved_breakpoints.push(spec);
        }
    }
    out.panic = panic.message;
    out
}

/// GDB does not echo commands, so `debug_run` prints these lines around what it runs by itself.
pub const GDB_BREAK: &str = "---ANVIL-BREAK---";
pub const GDB_BT_BEGIN: &str = "---ANVIL-BT---";
pub const GDB_PANIC_BEGIN: &str = "---ANVIL-PANIC---";
pub const GDB_BT_END: &str = "---ANVIL-END-BT---";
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
        function: clip(function, 200),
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

/// Extract the final state of the program from a `gdb --batch` transcript.
pub fn parse_gdb(transcript: &str) -> LldbOutcome {
    #[derive(PartialEq)]
    enum Section {
        Other,
        Backtrace,
        Panic,
        Variables,
    }
    let mut out = LldbOutcome::default();
    let mut panic = PanicWatch::default();
    let mut section = Section::Other;
    let mut frames: Vec<Frame> = Vec::new();
    let mut inspections = 0;
    let mut stop_seen = false;
    // Breakpoint being set, until GDB confirms it.
    let mut setting: Option<String> = None;
    let mut marked = false;
    let unresolved = |out: &mut LldbOutcome, spec: String| {
        if !spec.is_empty() && !out.unresolved_breakpoints.contains(&spec) {
            out.unresolved_breakpoints.push(spec);
        }
    };
    for line in transcript.lines().map(|l| l.trim_end_matches('\r')) {
        let t = line.trim();
        if let Some(spec) = t.strip_prefix(GDB_BREAK) {
            marked = true;
            if let Some(failed) = setting.replace(spec.trim().to_string()) {
                unresolved(&mut out, failed);
            }
            continue;
        }
        match t {
            GDB_BT_BEGIN => {
                section = Section::Backtrace;
                continue;
            }
            GDB_PANIC_BEGIN => {
                section = Section::Panic;
                continue;
            }
            GDB_BT_END => {
                let frames = std::mem::take(&mut frames);
                if section == Section::Panic {
                    out.set_panic_backtrace(frames);
                } else if !frames.is_empty() {
                    inspections += 1;
                    if inspections > 1 && !stop_seen {
                        // `next` and `step` end without a message of their own.
                        out.stop_reason = Some("step".into());
                    }
                    stop_seen = false;
                    out.launched = true;
                    out.backtrace = frames;
                }
                section = Section::Other;
                continue;
            }
            GDB_VARS_BEGIN => {
                section = Section::Variables;
                out.variables.clear();
                continue;
            }
            GDB_VARS_END => {
                section = Section::Other;
                continue;
            }
            _ => {}
        }
        if section == Section::Variables {
            if !t.is_empty()
                && t != "No arguments."
                && t != "No locals."
                && t != "No symbol table info available."
                && !t.starts_with("No frame selected")
            {
                out.variables.push(clip_variable(line));
            }
            continue;
        }
        if matches!(section, Section::Backtrace | Section::Panic) {
            frames.extend(parse_gdb_frame(line));
            continue;
        }
        panic.line(t);
        if t.starts_with("Starting program:") || t.starts_with("[Thread debugging using ") {
            out.launched = true;
            continue;
        }
        if t.starts_with("[Inferior ") {
            if t.contains("exited normally") {
                out.exited(Some(0));
            } else if let Some((_, code)) = t.split_once("exited with code ") {
                out.exited(parse_gdb_exit_code(code));
            }
            continue;
        }
        if t.starts_with("Program ") || t.starts_with("Thread ") {
            if let Some((_, signal)) = t.split_once(" received signal ") {
                out.stopped(format!("signal {}", signal.trim_end_matches('.')));
                stop_seen = true;
                continue;
            }
        }
        if let Some(rest) = t.strip_prefix("Breakpoint ").or_else(|| {
            t.split_once(" hit Breakpoint ")
                .filter(|(who, _)| who.starts_with("Thread "))
                .map(|(_, rest)| rest)
        }) {
            let number_len = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(0);
            let (number, after) = rest.split_at(number_len);
            if after.starts_with(" at ") || after.starts_with(": ") {
                setting = None;
            } else if let Some(place) = after.strip_prefix(", ") {
                out.stopped(format!("breakpoint {number}"));
                out.backtrace.extend(parse_gdb_frame(&format!("#0  {place}")));
                stop_seen = true;
            }
            continue;
        }
        // GDB explains refusals on stderr; the marks on stdout already told which ones.
        if !marked
            && ((t.starts_with("Function \"") && t.ends_with("not defined."))
                || t.starts_with("No source file named ")
                || t.starts_with("No compiled code for line ")
                || (t.starts_with("No line ") && t.contains(" in file ")))
        {
            unresolved(&mut out, t.to_string());
        }
    }
    if let Some(failed) = setting {
        unresolved(&mut out, failed);
    }
    out.panic = panic.message;
    out
}

// ---------------------------------------------------------------------------
// Valgrind & strace structured parsers
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unit {
    use super::*;

    const STOP: &str = "Process 7 launched: '/w/a' (x86_64)\nProcess 7 stopped\n* thread #1, name = 'a', stop reason = breakpoint 1.1\n    frame #0: 0x01 a`f(n=1) at /w/a.c:3:1\n";
    const BT: &str =
        "* thread #1, name = 'a', stop reason = breakpoint 1.1\n  * frame #0: 0x01 a`f(n=1) at /w/a.c:3:1\n    frame #1: 0x02 a`main at /w/a.c:9:1\n";

    #[test]
    fn frames_printed_by_other_commands_are_not_part_of_the_stack() {
        let o = parse_lldb(&format!(
            "(lldb) process launch\n{STOP}(lldb) thread backtrace -c 100\n{BT}(lldb) frame variable\n(int) n = 1\n\
             (lldb) frame select 1\nframe #1: 0x02 a`main at /w/a.c:9:1\n(lldb) frame variable\n(int) other = 2\n"
        ));
        let indexes: Vec<u32> = o.backtrace.iter().map(|f| f.index).collect();
        assert_eq!(indexes, [0, 1]);
        assert_eq!(o.variables, ["(int) n = 1"]);
    }

    #[test]
    fn listing_threads_keeps_the_stack_and_variables() {
        for command in ["thread list", "process status"] {
            let o = parse_lldb(&format!(
                "(lldb) process launch\n{STOP}(lldb) thread backtrace -c 100\n{BT}(lldb) frame variable\n(int) n = 1\n\
                 (lldb) {command}\nProcess 7 stopped\n* thread #1: tid = 7, 0x01 a`f(n=1) at /w/a.c:3:1, name = 'a', stop reason = breakpoint 1.1\n"
            ));
            assert_eq!(o.stop_reason.as_deref(), Some("breakpoint 1.1"), "{command}");
            assert_eq!((o.backtrace.len(), o.variables.len()), (2, 1), "{command}");
        }
    }

    #[test]
    fn the_last_state_wins() {
        // Resumed until the end: the breakpoint is history.
        let o = parse_lldb(&format!(
            "{STOP}(lldb) thread backtrace -c 100\n{BT}(lldb) continue\nProcess 7 resuming\n\
             Process 7 exited with status = 0 (0x00000000)\n"
        ));
        assert_eq!((o.stop_reason, o.exit_status, o.backtrace.len()), (None, Some(0), 0));
        assert!(o.ever_stopped);

        // Stepped into a crash, then resumed: "status 11" is the signal, not an exit code.
        let crash = "(lldb) n\nProcess 7 stopped\n* thread #1, name = 'a', stop reason = signal SIGSEGV: address not mapped\n    frame #0: 0x03 a`g at /w/a.c:5:2\n";
        let o = parse_lldb(&format!(
            "{STOP}(lldb) thread backtrace -c 100\n{BT}{crash}(lldb) n\nProcess 7 exited with status = 11 (0x0000000b)\n"
        ));
        assert!(o.stop_reason.unwrap().starts_with("signal SIGSEGV"));
        assert_eq!((o.exit_status, o.backtrace[0].function.as_str()), (None, "g"));

        let gdb = format!(
            "Breakpoint 1, f (n=4) at /w/a.c:3\n{GDB_BT_BEGIN}\n#0  f (n=4) at /w/a.c:3\n#1  main () at /w/a.c:9\n{GDB_BT_END}\n\
             (gdb) continue\n\nBreakpoint 1, f (n=3) at /w/a.c:3\n"
        );
        let o = parse_gdb(&gdb);
        assert_eq!((o.backtrace.len(), o.backtrace[0].function.as_str()), (1, "f (n=3)"));
        let o = parse_gdb(&format!("{gdb}[Inferior 1 (process 7) exited normally]\n"));
        assert_eq!((o.stop_reason, o.exit_status), (None, Some(0)));
    }

    #[test]
    fn gdb_breakpoints_are_unresolved_whatever_the_wording() {
        let o = parse_gdb(&format!(
            "{GDB_BREAK}main\nBreakpoint 1 at 0x1: file /w/a.c, line 2.\n{GDB_BREAK}a.c:900\n{GDB_BREAK}\n\
             [Inferior 1 (process 7) exited normally]\nNo compiled code for line 900 in file \"a.c\".\n"
        ));
        assert_eq!(o.unresolved_breakpoints, ["a.c:900"]);
    }

    #[test]
    fn a_library_loaded_later_resolves_an_lldb_breakpoint() {
        let set = "(lldb) breakpoint set --name late\nBreakpoint 1: no locations (pending).\n(lldb) process launch\n";
        assert_eq!(parse_lldb(set).unresolved_breakpoints, ["late"]);
        let o = parse_lldb(&format!("{set}1 location added to breakpoint 1\n{STOP}"));
        assert!(o.unresolved_breakpoints.is_empty(), "{o:?}");
    }

    #[test]
    fn long_backtraces_are_cut_and_say_so() {
        let stack = |n: usize| -> Vec<Frame> {
            (0..n)
                .filter_map(|i| parse_frame(&format!("frame #{i}: 0x1 a`f at /w/a.c:1:1")))
                .collect()
        };
        let mut short = stack(40);
        assert_eq!((limit_backtrace(&mut short), short.len()), ((0, false), 40));
        let mut known = stack(90);
        assert_eq!(limit_backtrace(&mut known), (50, false));
        assert_eq!((known[29].index, known[30].index, known[39].index), (29, 80, 89));
        let mut runaway = stack(BACKTRACE_REQUEST);
        assert_eq!((limit_backtrace(&mut runaway), runaway.len()), ((80, true), 20));
    }

    #[test]
    fn a_panic_is_reported_from_the_code_that_panicked() {
        let o = parse_lldb(
            "(lldb) process launch\n\nthread 'main' (77) panicked at src/main.rs:3:5:\nindex out of bounds\nnote: run with\n\
             (lldb)  thread backtrace -c 100\n* thread #1, stop reason = breakpoint 1.1\n\
             \x20 * frame #0: 0x1 r`__rustc::rust_panic at /rustc/x/panicking.rs:883:16\n\
             \x20   frame #1: 0x2 r`core::panicking::panic_fmt at /rustc/x/panicking.rs:80:14\n\
             \x20   frame #2: 0x3 r`r::load(n=4) at /w/src/main.rs:3:5\n\
             \x20   frame #3: 0x4 r`r::main at /w/src/main.rs:9:5\n\
             \x20   frame #4: 0x5 r`<fn() as core::ops::function::FnOnce<()>>::call_once at /rustc/x/function.rs:250:5\n\
             \x20   frame #5: 0x6 r`std::sys::backtrace::__rust_begin_short_backtrace::<fn(), ()> at /rustc/x/backtrace.rs:1:1\n\
             \x20   frame #6: 0x7 r`std::panicking::catch_unwind at /rustc/x/panicking.rs:1:1\n\
             Process 7 launched: '/w/r' (x86_64)\nProcess 7 exited with status = 101 (0x00000065)\n",
        );
        assert_eq!(o.panic.as_deref(), Some("src/main.rs:3:5: index out of bounds"));
        let names: Vec<&str> = o.panic_backtrace.iter().map(|f| f.function.as_str()).collect();
        assert_eq!((names, o.panic_frames_cut), (vec!["r::load(n=4)", "r::main"], 5));
        assert_eq!((o.exit_status, o.stop_reason), (Some(101), None));
    }
}
