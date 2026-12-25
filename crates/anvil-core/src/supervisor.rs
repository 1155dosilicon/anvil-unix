//! One small supervisor process per spawned command, so nothing the command starts can outlive it.
//!
//! A process group is not enough: LLDB, Meson, shells with job control and daemons put their
//! children in other groups or sessions. The supervisor is a *child subreaper*: when any
//! descendant of the command loses its parent, the kernel hands it to the supervisor. That makes
//! "every process this call started" the same as "every descendant of the supervisor", without
//! ever confusing it with a parallel call or a language server.
//!
//! ```text
//! anvil-unix ── supervisor (session leader, subreaper) ── command (own process group) ── ...
//! ```
//!
//! The supervisor kills everything when the command ends (after a short grace), when
//! [`Supervision::kill_all`] is called, and when anvil-unix itself dies, SIGKILL included: the
//! "life" pipe then reaches end of file.
//!
//! It only signals its own direct children. They stay zombies until the supervisor reaps them, so
//! their PIDs cannot be reused in between; grandchildren become direct children as their parents die.
//!
//! One exception: the `sccache` server. It serves every later build of the user, whoever started
//! it, so it is left running like after a build in a terminal ([`is_shared_daemon`]).

use std::fs::File;
use std::io::{self, Read};
use std::mem::{size_of, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long processes left behind by a finished command may take to end by themselves
/// (a shell's process substitution, for example, often ends just after the shell).
const LEFTOVER_GRACE_MS: i64 = 500;
/// How long the supervisor keeps killing before it reports survivors (setuid or stuck in the kernel).
const KILL_LIMIT_MS: i64 = 5_000;
const MAX_NAMES: usize = 6;
const COMM_LEN: usize = 16;

/// Sent once over the report pipe, in one atomic write (smaller than `PIPE_BUF`).
#[repr(C)]
#[derive(Clone, Copy)]
struct RawReport {
    /// Raw wait status; meaningful when `exited` is 1.
    status: i32,
    /// 1 when the command ended by itself, before any kill request.
    exited: i32,
    /// Processes that were still running after the command ended and were killed.
    leftover: u32,
    /// Processes that could not be killed.
    survivors: u32,
    pids: [i32; MAX_NAMES],
    names: [[u8; COMM_LEN]; MAX_NAMES],
}

/// How a supervised command ended.
#[derive(Debug, Clone, Default)]
pub struct Ended {
    /// `None` when it was killed on request.
    pub status: Option<ExitStatus>,
    /// Background processes found still running after the command ended (now killed).
    pub leftover: usize,
    /// `name (pid N)` for the first few of them.
    pub leftover_names: Vec<String>,
    /// Processes that could not be killed.
    pub survivors: usize,
}

/// Parent-side handle of a supervisor. Dropping it kills everything the command started.
#[derive(Debug)]
pub struct Supervision {
    life: Mutex<Option<OwnedFd>>,
    report: Mutex<File>,
}

fn pipe_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` is a valid 2-element array; on success both descriptors are new and ours.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// Spawn `cmd` under a supervisor. `Child` is the supervisor: it ends once the command and
/// everything it started are gone. The command leads its own process group.
pub fn spawn_supervised(cmd: &mut Command) -> io::Result<(Child, Supervision)> {
    let (life_r, life_w) = pipe_cloexec()?;
    let (report_r, report_w) = pipe_cloexec()?;
    // `cmd` keeps this closure forever: disarm it, or reusing `cmd` would use closed descriptors.
    let armed = Arc::new(AtomicBool::new(true));
    let in_child = Arc::clone(&armed);
    let (life, report) = (life_r.as_raw_fd(), report_w.as_raw_fd());
    // SAFETY: the closure only makes async-signal-safe system calls and never allocates.
    unsafe {
        cmd.pre_exec(move || {
            if in_child.load(Ordering::Relaxed) {
                split_supervisor(life, report)
            } else {
                Ok(())
            }
        });
    }
    let spawned = cmd.spawn();
    armed.store(false, Ordering::Relaxed);
    Ok((
        spawned?,
        Supervision {
            life: Mutex::new(Some(life_w)),
            report: Mutex::new(File::from(report_r)),
        },
    ))
}

impl Supervision {
    /// Ask the supervisor to kill the command and everything it started.
    pub fn kill_all(&self) {
        self.life.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Wait up to `timeout` for the command and everything it started to be gone.
    pub fn wait(&self, timeout: Duration) -> Option<Ended> {
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        loop {
            let mut pfd = libc::pollfd {
                fd: report.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let left = deadline.saturating_duration_since(Instant::now());
            // Round up, or the last fraction of a millisecond would spin.
            let ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
            // SAFETY: `pfd` is a valid array of one element.
            if unsafe { libc::poll(&mut pfd, 1, ms) } > 0 {
                break;
            }
            if left.is_zero() {
                return None;
            }
        }
        let mut buf = [0u8; size_of::<RawReport>()];
        if report.read_exact(&mut buf).is_err() {
            // Only happens when something killed the supervisor. The command then got SIGKILL too
            // (`PR_SET_PDEATHSIG`).
            return Some(Ended {
                status: Some(ExitStatus::from_raw(libc::SIGKILL)),
                ..Ended::default()
            });
        }
        // SAFETY: `RawReport` is plain integers, valid for any bit pattern; `buf` has its size.
        let raw: RawReport = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
        let names = (0..(raw.leftover as usize).min(MAX_NAMES))
            .filter(|&i| raw.pids[i] > 0)
            .map(|i| {
                let name = raw.names[i].split(|&b| b == 0).next().unwrap_or_default();
                format!("{} (pid {})", String::from_utf8_lossy(name), raw.pids[i])
            })
            .collect();
        Some(Ended {
            status: (raw.exited == 1).then(|| ExitStatus::from_raw(raw.status)),
            leftover: raw.leftover as usize,
            leftover_names: names,
            survivors: raw.survivors as usize,
        })
    }
}

/// Stop, with SIGSTOP, the running processes being traced (debugged) below `root`; returns how many.
/// The debugger sees a signal it cannot miss and takes control back.
pub fn interrupt_traced(root: u32) -> usize {
    let stats = |pid: i32| -> Option<(i32, bool)> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name)?.trim().parse::<i32>().ok())
        };
        // `t`: already stopped, and the debugger is busy with something else.
        let running = !status.lines().any(|l| l.starts_with("State:\tt"));
        Some((field("PPid:")?, field("TracerPid:")? > 0 && running))
    };
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let procs: Vec<(i32, i32, bool)> = dir
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| stats(pid).map(|(ppid, traced)| (pid, ppid, traced)))
        .collect();
    let mut tree = vec![root as i32];
    let mut next = 0;
    while next < tree.len() {
        let parent = tree[next];
        next += 1;
        tree.extend(procs.iter().filter(|p| p.1 == parent).map(|p| p.0));
    }
    let mut stopped = 0;
    for &(pid, ppid, _) in procs.iter().filter(|p| p.2 && tree.contains(&p.0)) {
        // SAFETY: plain system calls. The pidfd pins the process: checking it again after opening
        // proves the signal cannot reach another process that reused the PID.
        unsafe {
            let raw = libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd;
            if raw < 0 {
                continue;
            }
            let fd = OwnedFd::from_raw_fd(raw);
            if stats(pid) == Some((ppid, true))
                && libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGSTOP,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                ) == 0
            {
                stopped += 1;
            }
        }
    }
    stopped
}

// ---------------------------------------------------------------------------
// Child side: runs between fork and exec of a multi-threaded process, so system calls only.
// No allocation, no locks, no panics.
// ---------------------------------------------------------------------------

/// Turn the current (forked) process into the supervisor and return in a new child, which goes
/// on to `exec` the command.
unsafe fn split_supervisor(life: RawFd, report: RawFd) -> io::Result<()> {
    unsafe {
        // Ignoring SIGCHLD is inherited, and discards the exit status of every child.
        let mut default: libc::sigaction = std::mem::zeroed();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(libc::SIGCHLD, &default, std::ptr::null_mut());
        // Own session: terminal signals for anvil-unix do not reach it, and the command cannot
        // stop on a `/dev/tty` password prompt nobody can answer.
        libc::setsid();
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        let supervisor = libc::getpid();
        // A raw `clone` is `fork` without libc's atfork handlers, which may take locks.
        let pid = libc::syscall(libc::SYS_clone, libc::SIGCHLD as libc::c_long, 0, 0, 0, 0) as libc::pid_t;
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Last resort: if something kills the supervisor, the command goes with it.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            if libc::getppid() != supervisor {
                libc::_exit(127);
            }
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        supervise(pid, life, report)
    }
}

unsafe fn close_all_except(a: RawFd, b: RawFd) {
    unsafe {
        let (lo, hi) = (a.min(b) as libc::c_uint, a.max(b) as libc::c_uint);
        let close_range = |first: libc::c_uint, last: libc::c_uint| {
            if first <= last && libc::syscall(libc::SYS_close_range, first, last, 0) != 0 {
                // Before Linux 5.9. Descriptors above this are not expected.
                for fd in first..=last.min(4096) {
                    libc::close(fd as RawFd);
                }
            }
        };
        if lo > 0 {
            close_range(0, lo - 1);
        }
        if hi > lo + 1 {
            close_range(lo + 1, hi - 1);
        }
        close_range(hi + 1, libc::c_uint::MAX);
    }
}

unsafe fn now_ms() -> i64 {
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        (ts.tv_sec as i64)
            .wrapping_mul(1000)
            .wrapping_add(ts.tv_nsec as i64 / 1_000_000)
    }
}

unsafe fn supervise(command: libc::pid_t, life: RawFd, report: RawFd) -> ! {
    unsafe {
        let mut mask = MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigfillset(mask.as_mut_ptr());
        libc::sigprocmask(libc::SIG_SETMASK, mask.as_ptr(), std::ptr::null_mut());
        close_all_except(life, report);
        libc::prctl(libc::PR_SET_NAME, c"anvil-supervise".as_ptr(), 0, 0, 0);
        let _ = libc::chdir(c"/".as_ptr());
        libc::sigemptyset(mask.as_mut_ptr());
        for sig in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(mask.as_mut_ptr(), sig);
        }
        let signals = libc::signalfd(-1, mask.as_ptr(), libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);

        let mut out = RawReport {
            status: 0,
            exited: 0,
            leftover: 0,
            survivors: 0,
            pids: [0; MAX_NAMES],
            names: [[0; COMM_LEN]; MAX_NAMES],
        };
        let mut command_reaped = false;
        let mut kill_since: Option<i64> = None;
        // Set when the kill is about what a finished command left behind, not a request.
        let mut leftover_since: Option<i64> = None;
        loop {
            loop {
                let mut status = 0;
                let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
                if pid == 0 {
                    break;
                }
                if pid < 0 {
                    if *libc::__errno_location() == libc::EINTR {
                        continue;
                    }
                    finish(report, &out); // ECHILD: nobody is left.
                }
                if pid == command {
                    command_reaped = true;
                    if kill_since.is_none() {
                        out.status = status;
                        out.exited = 1;
                        leftover_since = Some(now_ms());
                    }
                }
            }

            // A shared daemon left alone keeps `waitpid` from saying that nobody is left. Look twice:
            // a process whose parent dies during the first look could be missed.
            if command_reaped && !has_children() && !has_children() {
                finish(report, &out);
            }

            let now = now_ms();
            if kill_since.is_none() && leftover_since.is_some_and(|t| now - t >= LEFTOVER_GRACE_MS) {
                each_child(|pid, comm| {
                    if let (Some(p), Some(n)) = (
                        out.pids.get_mut(out.leftover as usize),
                        out.names.get_mut(out.leftover as usize),
                    ) {
                        *p = pid;
                        *n = comm;
                    }
                    out.leftover += 1;
                });
                kill_since = Some(now);
            }
            if let Some(since) = kill_since {
                if now - since > KILL_LIMIT_MS {
                    each_child(|_, _| out.survivors += 1);
                    finish(report, &out);
                }
                if !command_reaped {
                    // Not reaped yet, so the group ID is still the command's.
                    libc::kill(-command, libc::SIGKILL);
                }
                each_child(|pid, _| {
                    libc::kill(pid, libc::SIGKILL);
                });
            }

            let mut fds = [
                libc::pollfd {
                    fd: signals,
                    events: libc::POLLIN,
                    revents: 0,
                },
                // Ignored once closed: it would report end of file forever.
                libc::pollfd {
                    fd: if kill_since.is_some() { -1 } else { life },
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let timeout = match (kill_since, leftover_since) {
                (Some(_), _) => 20,
                (None, Some(t)) => (LEFTOVER_GRACE_MS - (now_ms() - t)).clamp(1, LEFTOVER_GRACE_MS) as i32,
                // Signals wake it up; the timeout only covers a kernel without `signalfd`.
                (None, None) => 1000,
            };
            libc::poll(fds.as_mut_ptr(), 2, timeout);
            let mut info = MaybeUninit::<libc::signalfd_siginfo>::uninit();
            let size = size_of::<libc::signalfd_siginfo>();
            while libc::read(signals, info.as_mut_ptr().cast(), size) == size as isize {
                if (*info.as_ptr()).ssi_signo != libc::SIGCHLD as u32 && kill_since.is_none() {
                    kill_since = Some(now_ms());
                }
            }
            if fds[1].revents != 0 && kill_since.is_none() {
                kill_since = Some(now_ms());
            }
        }
    }
}

unsafe fn finish(report: RawFd, out: &RawReport) -> ! {
    unsafe {
        let _ = libc::write(report, (out as *const RawReport).cast(), size_of::<RawReport>());
        libc::_exit(0)
    }
}

/// Whether a direct child is a daemon that later builds share: the `sccache` server, which moves to
/// a session of its own. The `sccache` compiler wrappers stay in the session of the command.
unsafe fn is_shared_daemon(pid: libc::pid_t, name: &[u8; COMM_LEN]) -> bool {
    unsafe { name.starts_with(b"sccache\0") && libc::getsid(pid) != libc::getsid(0) }
}

unsafe fn has_children() -> bool {
    let mut any = false;
    unsafe { each_child(|_, _| any = true) };
    any
}

/// Call `f(pid, name)` for every live direct child of the current process, shared daemons excepted.
unsafe fn each_child(mut f: impl FnMut(libc::pid_t, [u8; COMM_LEN])) {
    unsafe {
        let me = libc::getpid();
        let proc_fd = libc::open(c"/proc".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
        if proc_fd < 0 {
            return;
        }
        // `u64` for the alignment of `linux_dirent64`.
        let mut buf = [0u64; 1024];
        let base = buf.as_mut_ptr().cast::<u8>();
        loop {
            let n = libc::syscall(libc::SYS_getdents64, proc_fd, base, size_of::<[u64; 1024]>());
            if n <= 0 {
                break;
            }
            let mut at = 0usize;
            while at < n as usize {
                // linux_dirent64: ino u64, off i64, reclen u16, type u8, name (NUL-terminated).
                let entry = base.add(at);
                let reclen = entry.add(16).cast::<u16>().read() as usize;
                if reclen == 0 {
                    break;
                }
                at += reclen;
                if let Some((pid, ppid, comm)) = read_stat(proc_fd, entry.add(19)) {
                    if ppid == me && !is_shared_daemon(pid, &comm) {
                        f(pid, comm);
                    }
                }
            }
        }
        libc::close(proc_fd);
    }
}

/// `(pid, ppid, name)` of the live process in `/proc/<name>`, unless it is not a process.
unsafe fn read_stat(proc_fd: RawFd, name: *const u8) -> Option<(i32, i32, [u8; COMM_LEN])> {
    unsafe {
        let mut path = [0u8; 24];
        let mut pid = 0i32;
        let mut len = 0usize;
        loop {
            let c = *name.add(len);
            if c == 0 {
                break;
            }
            if !c.is_ascii_digit() || len >= 10 {
                return None;
            }
            *path.get_mut(len)? = c;
            pid = pid.wrapping_mul(10).wrapping_add(i32::from(c - b'0'));
            len += 1;
        }
        for (dst, &src) in path.iter_mut().skip(len).zip(b"/stat\0") {
            *dst = src;
        }
        let fd = libc::openat(proc_fd, path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let mut buf = [0u8; 512];
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
        libc::close(fd);
        let stat = buf.get(..usize::try_from(n).ok()?)?;
        // `PID (name) S PPID ...`; the name may itself contain spaces and parentheses.
        let open = stat.iter().position(|&b| b == b'(')?;
        let close = stat.iter().rposition(|&b| b == b')')?;
        let mut comm = [0u8; COMM_LEN];
        for (dst, &src) in comm.iter_mut().zip(stat.get(open + 1..close)?) {
            *dst = src;
        }
        let mut rest = stat.get(close + 2..)?.split(|&b| b == b' ');
        let number = |field: &[u8]| {
            field.iter().fold(0i32, |n, &d| {
                n.wrapping_mul(10).wrapping_add(i32::from(d.wrapping_sub(b'0')))
            })
        };
        let state = rest.next()?;
        let ppid = number(rest.next()?);
        // `Z` is also the state of a process whose main thread ended while others still run.
        // `num_threads` is the 20th field.
        if state == b"X" || (state == b"Z" && rest.nth(15).is_none_or(|threads| number(threads) <= 1)) {
            return None;
        }
        Some((pid, ppid, comm))
    }
}
