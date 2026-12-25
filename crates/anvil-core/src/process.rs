//! Running child processes on Linux with bounded capture, timeouts, progress ticks,
//! cancellation and cleanup of everything they start (see [`crate::supervisor`]).

use std::io::{self, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub use crate::supervisor::{spawn_supervised, Ended, Supervision};

#[derive(Debug, Clone, Default)]
pub struct Captured {
    /// `None` if the process was killed after a timeout or cancellation.
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    /// `true` when killed because [`RunOptions::cancel`] was set or anvil-unix is shutting down.
    pub cancelled: bool,
    /// The time limit was reached and [`RunOptions::interrupt_traced`] stopped the debugged
    /// program, so the debugger could still report where it was.
    pub interrupted: bool,
    /// Bytes missing from the middle of `stdout` / `stderr` ([`CAPTURE_HEAD_BYTES`]).
    pub stdout_omitted: u64,
    pub stderr_omitted: u64,
    /// `stdout` or `stderr` was binary data and holds a description of it instead.
    pub binary: bool,
    /// `name (pid N)` of processes the command left running in the background (killed since).
    pub leftover: Vec<String>,
    /// Processes that could not be killed and may still run.
    pub survivors: usize,
}

impl Captured {
    pub fn success(&self) -> bool {
        self.status.is_some_and(|s| s.success())
    }

    pub fn timed_out(&self) -> bool {
        !self.cancelled && (self.interrupted || self.status.is_none())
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
        let status = match self.status.filter(|_| !self.interrupted) {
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

/// Everything that could hold the pipes open is dead by then; this only bounds the odd case of a
/// descriptor handed to an unrelated process.
const READER_GRACE: Duration = Duration::from_secs(1);
/// How long a kill may take before the call answers anyway (the supervisor gives up earlier).
const KILL_WAIT: Duration = Duration::from_secs(7);
/// How long a debugger may take to report where the interrupted program was.
const INTERRUPT_GRACE: Duration = Duration::from_secs(10);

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

    fn omitted(&self) -> u64 {
        self.omitted + self.tail.len().saturating_sub(self.tail_limit) as u64
    }

    fn text(&self) -> (String, bool) {
        let tail = &self.tail[self.tail.len().saturating_sub(self.tail_limit)..];
        let omitted = self.omitted();
        if let Some(description) = describe_binary(&self.head, self.head.len() as u64 + omitted + tail.len() as u64) {
            return (description, true);
        }
        let mut bytes = Vec::with_capacity(self.head.len() + tail.len() + 64);
        bytes.extend_from_slice(&self.head);
        if omitted > 0 {
            bytes.extend_from_slice(format!("\n...[anvil: {omitted} bytes of output omitted]...\n").as_bytes());
        }
        bytes.extend_from_slice(tail);
        (String::from_utf8_lossy(&bytes).into_owned(), false)
    }

    fn last_bytes(&self, max: usize) -> String {
        let src = if self.tail.is_empty() { &self.head } else { &self.tail };
        String::from_utf8_lossy(&src[src.len().saturating_sub(max)..]).into_owned()
    }
}

/// Size and a short sample of output that is binary data; `None` for text, including text with a
/// few stray control characters or in a legacy 8-bit encoding.
fn describe_binary(head: &[u8], total: u64) -> Option<String> {
    let sample = &head[..head.len().min(64 << 10)];
    if sample.len() < 64 {
        return None;
    }
    let control = (0..sample.len())
        .filter(|&i| match sample[i] {
            // A NUL that ends an item (`find -print0`) is fine; runs of them and UTF-16 are not.
            0 => i < 3 || sample[i - 3..i].contains(&0),
            b'\t' | b'\n' | b'\r' | 0x08 | 0x0c | 0x1b => false,
            b => b < 0x20 || b == 0x7f,
        })
        .count();
    let invalid: usize = sample.utf8_chunks().map(|c| c.invalid().len()).sum();
    if (control + invalid) * 10 < sample.len() * 3 && control * 10 < sample.len() {
        return None;
    }
    let hex: Vec<String> = sample[..48].iter().map(|b| format!("{b:02x}")).collect();
    let ascii: String = sample[..48]
        .iter()
        .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
        .collect();
    Some(format!(
        "[anvil: binary output, {total} bytes; first 48: {} |{ascii}|]",
        hex.join(" ")
    ))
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

fn snapshot(buf: &SharedBuf) -> (String, u64, bool) {
    let buf = buf.lock().unwrap_or_else(|e| e.into_inner());
    let (text, binary) = buf.text();
    (text, if binary { 0 } else { buf.omitted() }, binary)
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
    /// On timeout, first stop the program being debugged and give the debugger a few seconds to
    /// report where it was.
    pub interrupt_traced: bool,
}

impl<'a> RunOptions<'a> {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            cancel: None,
            stdin: None,
            on_tick: None,
            tick_every: Duration::from_secs(2),
            interrupt_traced: false,
        }
    }
}

pub fn last_line(text: &str) -> &str {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("")
}

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static ACTIVE_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Marks a call whose cleanup (temporary files) [`cancel_active_calls`] waits for.
#[must_use]
pub struct ActiveCall(());

pub fn active_call() -> ActiveCall {
    ACTIVE_CALLS.fetch_add(1, Ordering::SeqCst);
    ActiveCall(())
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        ACTIVE_CALLS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Before exiting because of a signal: cancel every running command, refuse new ones, and wait up
/// to `timeout` for the calls to clean up.
pub fn cancel_active_calls(timeout: Duration) {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + timeout;
    while ACTIVE_CALLS.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

/// Do not write core dumps for `cmd` and what it starts.
pub fn disable_core_dumps(cmd: &mut Command) {
    // SAFETY: `setrlimit` is a plain system call.
    unsafe {
        cmd.pre_exec(|| {
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            Ok(())
        });
    }
}

pub fn run_captured(cmd: &mut Command, opts: &RunOptions<'_>) -> io::Result<Captured> {
    let _active = active_call();
    let is_cancelled =
        || SHUTTING_DOWN.load(Ordering::SeqCst) || opts.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if is_cancelled() {
        return Ok(Captured {
            cancelled: true,
            ..Captured::default()
        });
    }
    let started = Instant::now();
    cmd.stdin(if opts.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let (mut child, supervision) = spawn_supervised(cmd)?;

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

    let mut deadline = started.checked_add(opts.timeout);
    let mut next_tick = started.checked_add(opts.tick_every);
    let mut cancelled = false;
    let mut interrupted = false;
    let mut killed = false;
    let mut ended = loop {
        if let Some(ended) = supervision.wait(Duration::from_millis(15)) {
            break Some(ended);
        }
        let now = Instant::now();
        cancelled = is_cancelled();
        let expired = deadline.is_some_and(|d| now >= d);
        if expired && !cancelled && opts.interrupt_traced && !interrupted {
            interrupted = crate::supervisor::interrupt_traced(child.id()) > 0;
            if interrupted {
                deadline = now.checked_add(INTERRUPT_GRACE);
                continue;
            }
        }
        if cancelled || expired {
            killed = true;
            supervision.kill_all();
            break supervision.wait(KILL_WAIT);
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
    };
    // Something outside sent a signal to the supervisor, which then killed the command: neither a
    // timeout nor a cancellation.
    if let Some(e) = ended.as_mut().filter(|e| !killed && e.status.is_none()) {
        e.status = Some(ExitStatus::from_raw(libc::SIGKILL));
    }
    let (status, leftover, survivors) = match ended {
        Some(e) => {
            // A command that ended just as the limit was reached did end by itself.
            cancelled &= e.status.is_none();
            let mut left = e.leftover_names;
            if e.leftover > left.len() {
                left.push(format!("{} more", e.leftover - left.len()));
            }
            // The supervisor exits right after its report.
            let _ = child.wait();
            (e.status, left, e.survivors)
        }
        None => (None, Vec::new(), 1),
    };

    let readers_deadline = Instant::now() + READER_GRACE;
    for _ in 0..2 {
        let left = readers_deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }

    let (stdout, stdout_omitted, out_binary) = snapshot(&out);
    let (stderr, stderr_omitted, err_binary) = snapshot(&err);
    Ok(Captured {
        status,
        stdout,
        stderr,
        elapsed: started.elapsed(),
        cancelled,
        interrupted,
        stdout_omitted,
        stderr_omitted,
        binary: out_binary || err_binary,
        leftover,
        survivors,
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
        let (text, binary) = c.text();
        assert!(!binary);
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

    /// Processes whose command line contains `marker`. Each test uses its own `sleep` duration.
    fn alive(marker: &str) -> Vec<String> {
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|pid| pid.bytes().all(|b| b.is_ascii_digit()))
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|c| c.split(|&b| b == 0).any(|arg| arg == marker.as_bytes()))
            })
            .collect()
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn timeout_kills_descendants_in_other_sessions() {
        let started = Instant::now();
        let cap = run_with_timeout(
            &mut sh("setsid sleep 3001.5 & (setsid sleep 3001.5 &) ; wait; sleep 3001.5"),
            Duration::from_millis(400),
        )
        .unwrap();
        assert!(cap.timed_out(), "{cap:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(alive("3001.5"), Vec::<String>::new());
    }

    #[test]
    fn background_processes_are_reported_and_do_not_outlive_the_command() {
        let started = Instant::now();
        let cap = run_with_timeout(
            &mut sh("setsid sleep 3002.5 & sleep 3002.5 & echo ready; exit 3"),
            Duration::from_secs(20),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert_eq!((cap.code(), cap.stdout.as_str()), (Some(3), "ready\n"));
        assert_eq!(cap.leftover.len(), 2, "{cap:?}");
        assert!(cap.leftover[0].starts_with("sleep (pid "), "{cap:?}");
        assert_eq!(alive("3002.5"), Vec::<String>::new());

        // One that is just finishing keeps its output and is not reported.
        let cap = run_with_timeout(&mut sh("(sleep 0.1; echo late) & exit 0"), Duration::from_secs(20)).unwrap();
        assert_eq!((cap.stdout.as_str(), cap.leftover.len()), ("late\n", 0));
    }

    #[test]
    fn a_shared_sccache_server_survives_the_build_that_started_it() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("sccache");
        std::fs::copy("/bin/sleep", &fake).unwrap();
        let started = Instant::now();
        let script = format!(
            "setsid -f {0} 3014.5 >/dev/null 2>&1; {0} 3015.5 & sleep 0.2",
            fake.display()
        );
        let cap = run_with_timeout(&mut sh(&script), Duration::from_secs(20)).unwrap();
        let server = alive("3014.5");
        for pid in &server {
            let _ = Command::new("kill")
                .arg(pid.split_whitespace().next().unwrap())
                .status();
        }
        assert_eq!(server.len(), 1, "the detached server keeps running");
        // One in the session of the command is only a compiler wrapper.
        assert_eq!(cap.leftover.len(), 1, "{cap:?}");
        assert_eq!(alive("3015.5"), Vec::<String>::new());
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }

    #[test]
    fn cancelling_one_call_leaves_a_parallel_one_alone() {
        let cancel = AtomicBool::new(false);
        thread::scope(|s| {
            let other =
                s.spawn(|| run_with_timeout(&mut sh("setsid sleep 1.5; echo done"), Duration::from_secs(20)).unwrap());
            let cancelled = s.spawn(|| {
                let mut opts = RunOptions::new(Duration::from_secs(20));
                opts.cancel = Some(&cancel);
                run_captured(&mut sh("setsid sleep 3003.5; true"), &opts).unwrap()
            });
            thread::sleep(Duration::from_millis(400));
            cancel.store(true, Ordering::Relaxed);
            let cap = cancelled.join().unwrap();
            assert!(cap.cancelled && !cap.timed_out(), "{cap:?}");
            assert_eq!(alive("3003.5"), Vec::<String>::new());
            assert_eq!(other.join().unwrap().stdout, "done\n");
        });
    }

    /// Runs the ignored test `name` of this module in a process of its own.
    fn helper(name: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--ignored",
            "--exact",
            "--nocapture",
            &format!("process::tests::{name}"),
        ])
        .env("ANVIL_TEST_HELPER", "1");
        cmd
    }

    fn is_helper() -> bool {
        std::env::var_os("ANVIL_TEST_HELPER").is_some()
    }

    #[test]
    fn a_background_process_whose_main_thread_ended_is_killed() {
        let cap = run_with_timeout(&mut helper("helper_main_thread_ends"), Duration::from_secs(20)).unwrap();
        let pid = cap.stdout.lines().find_map(|l| l.split_once("daemon=")).unwrap().1;
        assert_eq!(cap.code(), Some(0), "{cap:?}");
        assert_eq!(cap.leftover.len(), 1, "{cap:?}");
        assert!(cap.leftover[0].ends_with(&format!("(pid {pid})")), "{cap:?}");
        // At most the zombie is left, until its new parent reaps it.
        let threads = std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, Iterator::count);
        assert!(threads <= 1, "{threads} threads");
    }

    #[test]
    #[ignore = "started by a_background_process_whose_main_thread_ended_is_killed"]
    fn helper_main_thread_ends() {
        if !is_helper() {
            return;
        }
        let mut fds = [0; 2];
        // SAFETY: system calls on memory and descriptors of our own. The forked child has one
        // thread, its main thread, which ends alone.
        unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let pid = libc::fork();
            if pid == 0 {
                libc::setsid();
                thread::spawn(|| loop {
                    libc::pause();
                });
                libc::write(fds[1], [0u8].as_ptr().cast(), 1);
                libc::syscall(libc::SYS_exit, 0);
            }
            assert!(pid > 0);
            assert_eq!(libc::read(fds[0], [0u8].as_mut_ptr().cast(), 1), 1);
            while !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap()
                .contains(") Z ")
            {
                thread::sleep(Duration::from_millis(5));
            }
            println!("\ndaemon={pid}");
        }
    }

    #[test]
    fn commands_work_when_the_client_ignores_sigchld() {
        let mut cmd = helper("helper_sigchld_ignored");
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    #[ignore = "started by commands_work_when_the_client_ignores_sigchld"]
    fn helper_sigchld_ignored() {
        if !is_helper() {
            return;
        }
        // SAFETY: plain system call, in a process that runs only this test.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        // The command must not inherit it either: it would lose the status of its own children.
        let cap = run_with_timeout(
            &mut sh("grep SigIgn /proc/self/status; exit 3"),
            Duration::from_secs(20),
        )
        .unwrap();
        assert_eq!((cap.code(), cap.timed_out()), (Some(3), false), "{cap:?}");
        let ignored = u64::from_str_radix(cap.stdout.split_whitespace().last().unwrap(), 16).unwrap();
        assert_eq!(ignored >> (libc::SIGCHLD - 1) & 1, 0, "{cap:?}");
    }

    #[test]
    fn a_supervisor_stopped_from_outside_is_not_a_timeout() {
        // `$PPID` is the supervisor.
        let cap = run_with_timeout(&mut sh("kill -TERM $PPID; sleep 3016.5"), Duration::from_secs(60)).unwrap();
        assert!(!cap.success() && !cap.timed_out() && !cap.cancelled, "{cap:?}");
        assert_eq!(cap.signal(), Some(libc::SIGKILL));
        assert!(!cap.describe_failure().contains("timed out"), "{cap:?}");
        assert_eq!(alive("3016.5"), Vec::<String>::new());
    }

    #[test]
    fn dropping_the_supervision_kills_everything() {
        // What happens when anvil-unix dies, whatever the signal: the life pipe closes.
        let (mut child, supervision) = spawn_supervised(&mut sh("setsid sleep 3004.5 & sleep 3004.5")).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(alive("3004.5").len(), 2);
        drop(supervision);
        child.wait().unwrap();
        assert_eq!(alive("3004.5"), Vec::<String>::new());
    }

    #[test]
    fn exit_status_and_spawn_errors_are_those_of_the_command() {
        let limit = Duration::from_secs(10);
        let cap = run_with_timeout(&mut sh("kill -SEGV $$"), limit).unwrap();
        assert_eq!((cap.signal(), cap.code()), (Some(libc::SIGSEGV), None));
        let err = run_with_timeout(&mut Command::new("/nonexistent/program"), limit).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        // The same `Command` can run again.
        let mut cmd = sh("exit 4");
        assert_eq!(run_with_timeout(&mut cmd, limit).unwrap().code(), Some(4));
        assert_eq!(run_with_timeout(&mut cmd, limit).unwrap().code(), Some(4));
    }

    #[test]
    fn binary_output_is_described_instead_of_decoded() {
        let zeros = describe_binary(&[0u8; 200], 20_000).unwrap();
        assert!(
            zeros.starts_with("[anvil: binary output, 20000 bytes; first 48: 00 00"),
            "{zeros}"
        );
        assert!(zeros.len() < 300);
        let noise: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        assert!(describe_binary(&noise, 4096).is_some());
        let utf16: Vec<u8> = "text in utf-16 "
            .repeat(10)
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(describe_binary(&utf16, 300).is_some());
        for text in [
            "plain text\n".repeat(20),
            "ação é útil\n".repeat(20),
            "./a\0./b\0./src\0".repeat(20),
            "\u{1b}[1mok\u{1b}[0m\n".repeat(20),
        ] {
            assert_eq!(describe_binary(text.as_bytes(), text.len() as u64), None, "{text:?}");
        }
        let latin1: Vec<u8> = b"a\xe7\xe3o do usu\xe1rio\n".repeat(20);
        assert_eq!(describe_binary(&latin1, 400), None);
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
