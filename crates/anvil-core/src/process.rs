//! Running child processes on Unix with bounded capture, timeouts, progress ticks,
//! cancellation and POSIX process-group cleanup.

use std::io::{self, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Captured {
    /// `None` if the process was killed after a timeout or cancellation.
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    /// `true` when killed because [`RunOptions::cancel`] was set.
    pub cancelled: bool,
}

impl Captured {
    pub fn success(&self) -> bool {
        self.status.is_some_and(|s| s.success())
    }

    pub fn timed_out(&self) -> bool {
        self.status.is_none() && !self.cancelled
    }

    /// Exit code (positive) or `None` if terminated by signal / timeout / cancel.
    pub fn code(&self) -> Option<i32> {
        self.status.and_then(|s| s.code())
    }

    /// Signal number if the child was terminated by a Unix signal.
    pub fn signal(&self) -> Option<i32> {
        self.status.and_then(|s| s.signal())
    }

    /// First non-empty line of stdout, falling back to stderr.
    pub fn first_line(&self) -> Option<String> {
        self.stdout
            .lines()
            .chain(self.stderr.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    }

    /// Short human-readable failure description.
    pub fn describe_failure(&self) -> String {
        let status = match self.status {
            None if self.cancelled => "cancelled".to_string(),
            None => format!("timed out after {:.0}s", self.elapsed.as_secs_f64()),
            Some(s) => match (s.code(), s.signal()) {
                (Some(c), _) => format!("exit code {c}"),
                (None, Some(sig)) => {
                    let (name, desc) = describe_signal(sig);
                    format!("terminated by {name} ({sig}: {desc})")
                }
                (None, None) => "terminated abnormally".to_string(),
            },
        };
        let tail = tail_lines(
            if self.stderr.trim().is_empty() {
                &self.stdout
            } else {
                &self.stderr
            },
            8,
        );
        if tail.is_empty() {
            status
        } else {
            format!("{status}: {tail}")
        }
    }
}

/// Human-readable name and explanation for a POSIX termination signal.
pub fn describe_signal(sig: i32) -> (&'static str, &'static str) {
    match sig {
        libc::SIGHUP => ("SIGHUP", "hangup"),
        libc::SIGINT => ("SIGINT", "interrupted"),
        libc::SIGQUIT => ("SIGQUIT", "quit (core dump)"),
        libc::SIGILL => ("SIGILL", "illegal instruction"),
        libc::SIGTRAP => ("SIGTRAP", "trace/breakpoint trap"),
        libc::SIGABRT => ("SIGABRT", "aborted (assertion failure, panic, or heap corruption)"),
        libc::SIGBUS => ("SIGBUS", "bus error (invalid or misaligned memory access)"),
        libc::SIGFPE => ("SIGFPE", "arithmetic exception (e.g. integer division by zero)"),
        libc::SIGKILL => ("SIGKILL", "killed (SIGKILL, possibly OOM killer)"),
        libc::SIGSEGV => ("SIGSEGV", "segmentation fault (invalid memory access)"),
        libc::SIGPIPE => ("SIGPIPE", "broken pipe"),
        libc::SIGALRM => ("SIGALRM", "alarm clock"),
        libc::SIGTERM => ("SIGTERM", "terminated"),
        libc::SIGSYS => ("SIGSYS", "bad system call"),
        _ => ("SIGNAL", "terminated by signal"),
    }
}

/// Format a crash description for `ExitStatus` when terminated by a signal (or signal-encoded shell exit 128+sig).
pub fn describe_crash_status(status: ExitStatus) -> Option<String> {
    if let Some(sig) = status.signal() {
        let (name, desc) = describe_signal(sig);
        return Some(format!("{name} (signal {sig}): {desc}"));
    }
    if let Some(code) = status.code() {
        if let Some(sig) = code.checked_sub(128) {
            if matches!(
                sig,
                libc::SIGILL
                    | libc::SIGTRAP
                    | libc::SIGABRT
                    | libc::SIGBUS
                    | libc::SIGFPE
                    | libc::SIGKILL
                    | libc::SIGSEGV
                    | libc::SIGSYS
            ) {
                let (name, desc) = describe_signal(sig);
                return Some(format!("{name} (exit {code} = 128+{sig}): {desc}"));
            }
        }
    }
    None
}

/// Last `n` non-empty lines of `text`, joined with ` | `.
pub fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

/// Kill `child` and its entire POSIX process group (best effort).
pub fn kill_tree(child: &mut Child) -> io::Result<()> {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: Sending SIGKILL to the child's process group (created via setpgid(0, 0) in pre_exec).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    match child.kill() {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

/// Configure `cmd` so the spawned child leads its own process group (`pgid == pid`).
pub fn isolate_process_group(cmd: &mut Command) {
    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

const READER_GRACE: Duration = Duration::from_secs(5);
pub const CAPTURE_HEAD_BYTES: usize = 16 << 20;
pub const CAPTURE_TAIL_BYTES: usize = 16 << 20;

#[derive(Debug, Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    omitted: u64,
    head_limit: usize,
    tail_limit: usize,
}

impl Capture {
    fn new(head_limit: usize, tail_limit: usize) -> Self {
        Self {
            head_limit,
            tail_limit,
            ..Self::default()
        }
    }

    fn push(&mut self, mut data: &[u8]) {
        if self.head.len() < self.head_limit {
            let take = data.len().min(self.head_limit - self.head.len());
            self.head.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        if data.is_empty() {
            return;
        }
        self.tail.extend_from_slice(data);
        if self.tail.len() > self.tail_limit.saturating_mul(2).max(1) {
            let cut = self.tail.len() - self.tail_limit;
            self.tail.drain(..cut);
            self.omitted += cut as u64;
        }
    }

    fn text(&self) -> String {
        let mut bytes = Vec::with_capacity(self.head.len() + self.tail.len() + 64);
        bytes.extend_from_slice(&self.head);
        let mut tail = self.tail.as_slice();
        let omitted = self.omitted + tail.len().saturating_sub(self.tail_limit) as u64;
        if omitted > 0 {
            tail = &tail[tail.len().saturating_sub(self.tail_limit)..];
            bytes.extend_from_slice(format!("\n...[anvil: {omitted} bytes of output omitted]...\n").as_bytes());
        }
        bytes.extend_from_slice(tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn last_bytes(&self, max: usize) -> String {
        let src = if self.tail.is_empty() { &self.head } else { &self.tail };
        String::from_utf8_lossy(&src[src.len().saturating_sub(max)..]).into_owned()
    }
}

type SharedBuf = Arc<Mutex<Capture>>;

fn pump(pipe: Option<Box<dyn Read + Send>>, done: mpsc::Sender<()>) -> SharedBuf {
    let buf: SharedBuf = Arc::new(Mutex::new(Capture::new(CAPTURE_HEAD_BYTES, CAPTURE_TAIL_BYTES)));
    let sink = Arc::clone(&buf);
    thread::spawn(move || {
        if let Some(mut p) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let _ = done.send(());
    });
    buf
}

fn snapshot(buf: &SharedBuf) -> String {
    buf.lock().unwrap_or_else(|e| e.into_inner()).text()
}

fn snapshot_tail(buf: &SharedBuf) -> String {
    buf.lock().unwrap_or_else(|e| e.into_inner()).last_bytes(4096)
}

pub fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Captured> {
    run_captured(cmd, &RunOptions::new(timeout))
}

pub type TickFn<'a> = &'a (dyn Fn(Duration, &str) + Sync);

pub struct RunOptions<'a> {
    pub timeout: Duration,
    pub cancel: Option<&'a AtomicBool>,
    pub stdin: Option<&'a [u8]>,
    pub on_tick: Option<TickFn<'a>>,
    pub tick_every: Duration,
}

impl<'a> RunOptions<'a> {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            cancel: None,
            stdin: None,
            on_tick: None,
            tick_every: Duration::from_secs(2),
        }
    }
}

pub fn last_line(text: &str) -> &str {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("")
}

pub fn run_captured(cmd: &mut Command, opts: &RunOptions<'_>) -> io::Result<Captured> {
    let started = Instant::now();
    let timeout = opts.timeout;
    cmd.stdin(if opts.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    isolate_process_group(cmd);

    let mut child = cmd.spawn()?;

    if let (Some(input), Some(mut pipe)) = (opts.stdin, child.stdin.take()) {
        let input = input.to_vec();
        thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(&input);
        });
    }

    let (done_tx, done_rx) = mpsc::channel();
    let out = pump(
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        done_tx.clone(),
    );
    let err = pump(
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        done_tx,
    );

    let deadline = started.checked_add(timeout);
    let mut next_tick = started.checked_add(opts.tick_every);
    let mut cancelled = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if opts.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            cancelled = true;
            let _ = kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        let now = Instant::now();
        if deadline.is_some_and(|d| now >= d) {
            let _ = kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        if let Some(tick) = opts.on_tick {
            if next_tick.is_some_and(|nt| now >= nt) {
                next_tick = now.checked_add(opts.tick_every);
                let err_text = snapshot_tail(&err);
                let line = match last_line(&err_text) {
                    "" => snapshot_tail(&out),
                    l => l.to_string(),
                };
                tick(now - started, last_line(&line));
            }
        }
        thread::sleep(Duration::from_millis(10));
    };

    let readers_deadline = Instant::now() + READER_GRACE;
    for _ in 0..2 {
        let left = readers_deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }

    Ok(Captured {
        status,
        stdout: snapshot(&out),
        stderr: snapshot(&err),
        elapsed: started.elapsed(),
        cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_is_bounded() {
        let mut c = Capture::new(8, 8);
        c.push(b"01234567");
        for _ in 0..100 {
            c.push(b"xxxxxxxx");
        }
        c.push(b"THE-END!");
        let text = c.text();
        assert!(text.starts_with("01234567\n...[anvil: "), "{text}");
        assert!(text.ends_with("]...\nTHE-END!"), "{text}");
    }

    #[test]
    fn timeout_kills_process_group_including_grandchildren() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let started = Instant::now();
        let cap = run_with_timeout(&mut cmd, Duration::from_millis(200)).unwrap();
        assert!(cap.timed_out());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn signal_description_works() {
        assert_eq!(describe_signal(libc::SIGSEGV).0, "SIGSEGV");
        assert_eq!(describe_signal(libc::SIGABRT).0, "SIGABRT");

        // Direct signal termination (wait status low 7 bits = signal).
        let sig_status = ExitStatus::from_raw(libc::SIGSEGV);
        assert!(describe_crash_status(sig_status).unwrap().contains("SIGSEGV"));

        // Shell-encoded 128+sig exit status (wait status shifted left 8 bits).
        let shell_segv = ExitStatus::from_raw((128 + libc::SIGSEGV) << 8);
        assert!(describe_crash_status(shell_segv).unwrap().contains("SIGSEGV"));

        // Ordinary exit codes (0, 1, 130=SIGINT) are not misclassified as crashes.
        assert_eq!(describe_crash_status(ExitStatus::from_raw(0)), None);
        assert_eq!(describe_crash_status(ExitStatus::from_raw(1 << 8)), None);
        assert_eq!(
            describe_crash_status(ExitStatus::from_raw((128 + libc::SIGINT) << 8)),
            None
        );
    }
}
