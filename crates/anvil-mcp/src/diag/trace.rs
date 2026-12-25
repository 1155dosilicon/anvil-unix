//! Valgrind and strace logs.

use super::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValgrindOutcome {
    pub error_count: u32,
    pub summary: Option<String>,
    pub leak_summary: Vec<String>,
    pub diagnostics: Vec<CompilerDiagnostic>,
}

pub(super) fn strip_valgrind_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("==")?;
    let (pid, after) = rest.split_once("==")?;
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(after.strip_prefix(' ').unwrap_or(after))
}

pub(super) fn parse_valgrind_frame_loc(frame_line: &str) -> Option<(String, u32)> {
    let trimmed = frame_line.trim();
    if !trimmed.starts_with("at 0x") && !trimmed.starts_with("by 0x") {
        return None;
    }
    let open = trimmed.rfind('(')?;
    let close = trimmed.rfind(')')?;
    if close <= open + 1 {
        return None;
    }
    let inner = &trimmed[open + 1..close];
    if inner.starts_with("in ") || inner.contains("vg_replace_") || inner.contains("vg_preload_") {
        return None;
    }
    let (file, line_str) = inner.rsplit_once(':')?;
    let line_no: u32 = line_str.trim().parse().ok()?;
    if file.is_empty() {
        return None;
    }
    Some((file.trim().to_string(), line_no))
}

/// Parse Valgrind Memcheck log output into structured diagnostics, error count and leak summary.
pub fn parse_valgrind(log: &str) -> ValgrindOutcome {
    let mut out = ValgrindOutcome::default();
    let stripped: Vec<&str> = log
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(strip_valgrind_prefix)
        .collect();

    let mut i = 0;
    while i < stripped.len() {
        let line = stripped[i];
        i += 1;
        let t = line.trim();
        if t.is_empty()
            || t.starts_with("Memcheck,")
            || t.starts_with("Copyright ")
            || t.starts_with("Using Valgrind")
            || t.starts_with("Command:")
            || t.starts_with("Parent PID:")
            || t.starts_with("For lists of detected")
            || t.starts_with("Rerun with ")
            || t.starts_with("More than ")
            || t.starts_with("All heap blocks were freed")
        {
            continue;
        }
        if let Some(rest) = t.strip_prefix("ERROR SUMMARY: ") {
            out.summary = Some(rest.to_string());
            if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse::<u32>().ok()) {
                out.error_count = n;
            }
            continue;
        }
        if t == "HEAP SUMMARY:" {
            while i < stripped.len() && stripped[i].starts_with(' ') && !stripped[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        if t == "LEAK SUMMARY:" {
            while i < stripped.len() && stripped[i].starts_with(' ') && !stripped[i].trim().is_empty() {
                let lt = stripped[i].trim();
                if !lt.starts_with("suppressed:") && !lt.contains(": 0 bytes in 0 blocks") {
                    out.leak_summary.push(lt.to_string());
                }
                i += 1;
            }
            continue;
        }
        // Individual finding block starts at column 0 after `==PID== `.
        if !line.starts_with(' ') {
            let mut diag = CompilerDiagnostic::new("error", t);
            diag.code = Some("valgrind".into());
            while i < stripped.len() {
                let next = stripped[i];
                let nt = next.trim();
                if nt.is_empty() || !next.starts_with(' ') {
                    break;
                }
                if diag.file.is_none() {
                    if let Some((f, l)) = parse_valgrind_frame_loc(nt) {
                        diag.file = Some(f);
                        diag.line = Some(l);
                    }
                }
                diag.push_note(nt.to_string());
                i += 1;
            }
            if !diag.notes.is_empty() || t.starts_with("Process terminating") {
                push_diagnostic(&mut out.diagnostics, diag);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StraceReport {
    pub total_syscalls: usize,
    pub failed_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_syscalls: Vec<String>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub loader_probes_omitted: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub noise_omitted: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

pub(super) fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

pub(super) const MAX_STRACE_FAILURES: usize = 25;

pub(super) fn strip_strace_pid(line: &str) -> &str {
    let t = line.trim_start();
    if let Some(pos) = t.find(|c: char| !c.is_ascii_digit()) {
        if pos > 0 && t[pos..].starts_with(' ') {
            return t[pos..].trim_start();
        }
    }
    t
}

pub(super) fn is_loader_noise_syscall(call: &str) -> bool {
    let is_probe_call = call.starts_with("openat(")
        || call.starts_with("statx(")
        || call.starts_with("newfstatat(")
        || call.starts_with("access(");
    call.contains("/etc/ld.so.preload")
        || call.contains("/etc/ld.so.nohwcap")
        || call.contains("glibc-hwcaps/")
        || (is_probe_call
            && call.contains("= -1 ENOENT")
            && (call.contains("/tls/") || call.contains(".so\"") || call.contains(".so.")))
}

/// Routine non-error Linux runtime probes and context-free `strace -f` resumed fragments.
pub(super) fn is_benign_runtime_noise(call: &str) -> bool {
    call.starts_with("<... ")
        || (call.starts_with("ioctl(")
            && (call.contains("TCGETS") || call.contains("TIOCGWINSZ"))
            && call.contains("ENOTTY"))
        || (call.starts_with("lseek(") && call.contains("ESPIPE"))
        || (call.starts_with("readlink(") && call.contains("EINVAL"))
}

/// Parse `strace -f` log output into syscall counts, crash/notable signals, and failed syscalls.
pub fn parse_strace(log: &str) -> StraceReport {
    let mut rep = StraceReport::default();
    for raw in log.lines().map(|l| l.trim_end_matches('\r')) {
        let body = strip_strace_pid(raw).trim();
        if body.is_empty() || body.starts_with("+++ ") {
            continue;
        }
        if body.starts_with("--- ") && body.ends_with(" ---") {
            let inner = body.trim_start_matches("--- ").trim_end_matches(" ---").trim();
            let sig_name = inner.split_whitespace().next().unwrap_or("");
            if !matches!(sig_name, "SIGCHLD" | "SIGWINCH" | "SIGCONT") {
                let clipped = clip(inner, 180);
                if rep.signals.len() < 16 && !rep.signals.contains(&clipped) {
                    rep.signals.push(clipped);
                }
            }
            continue;
        }
        let is_syscall = (body.contains('(') || body.starts_with("<... ")) && body.contains(" = ");
        if is_syscall {
            rep.total_syscalls += 1;
            if let Some((_, rhs)) = body.rsplit_once(" = ") {
                let rhs = rhs.trim();
                if rhs.starts_with("-1 ") {
                    if is_loader_noise_syscall(body) {
                        rep.loader_probes_omitted += 1;
                        continue;
                    }
                    if is_benign_runtime_noise(body) {
                        rep.noise_omitted += 1;
                        continue;
                    }
                    rep.failed_count += 1;
                    if rep.failed_syscalls.len() < MAX_STRACE_FAILURES {
                        rep.failed_syscalls.push(clip(body, 220));
                    } else {
                        rep.truncated = true;
                    }
                }
            }
        }
    }
    rep
}
