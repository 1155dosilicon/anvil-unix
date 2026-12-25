//! The real binary, ended by signals in the middle of a call: nothing it started may survive.

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Number of processes with `marker` as one of their arguments.
fn running(marker: &str) -> usize {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| std::fs::read(e.ok()?.path().join("cmdline")).ok())
        .filter(|c| c.split(|&b| b == 0).any(|arg| arg == marker.as_bytes()))
        .count()
}

fn start_call(tmp: &Path, tool: &str, args: Value) -> Child {
    let mut server = Command::new(env!("CARGO_BIN_EXE_anvil-unix"))
        .arg("mcp")
        .current_dir(tmp)
        .env("ANVIL_HOME", tmp.join("home"))
        .env("TMPDIR", tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    writeln!(server.stdin.as_mut().unwrap(), "{call}").unwrap();
    server
}

fn end_with(mut server: Child, signal: i32) -> ExitStatus {
    // SAFETY: `server` is our child and has not been waited for.
    assert_eq!(unsafe { libc::kill(server.id() as i32, signal) }, 0);
    let started = Instant::now();
    let status = server.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    status
}

#[test]
fn no_signal_leaves_the_running_program_behind() {
    let tmp = tempfile::tempdir().unwrap();
    std::thread::scope(|s| {
        for (signal, marker) in [
            (libc::SIGTERM, "4001.5"),
            (libc::SIGINT, "4002.5"),
            (libc::SIGHUP, "4003.5"),
            (libc::SIGKILL, "4004.5"),
        ] {
            let dir = tmp.path();
            s.spawn(move || {
                let script = format!("setsid sleep {marker} & sleep {marker}");
                let server = start_call(dir, "run_program", json!({"program": "sh", "args": ["-c", script]}));
                wait_for("the program to start", || running(marker) == 2);
                let status = end_with(server, signal);
                if signal == libc::SIGKILL {
                    assert_eq!(status.signal(), Some(signal));
                } else {
                    assert_eq!(status.code(), Some(128 + signal));
                }
                wait_for("everything to be killed", || running(marker) == 0);
            });
        }
    });
}

#[test]
fn a_signal_does_not_leave_the_debugger_input_on_disk() {
    if anvil_core::tools::find_tool("lldb").is_none() && anvil_core::tools::find_tool("gdb").is_none() {
        eprintln!("skipping: no debugger installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let args = json!({"program": "/usr/bin/sleep", "args": ["4005.5"], "stdin": "SECRET"});
    let server = start_call(tmp.path(), "debug_run", args);
    let left = || {
        let entries = std::fs::read_dir(tmp.path()).unwrap();
        entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n != "home")
            .count()
    };
    wait_for("the program to start", || running("4005.5") >= 2 && left() > 0);
    end_with(server, libc::SIGTERM);
    assert_eq!(left(), 0);
    wait_for("everything to be killed", || running("4005.5") == 0);
}
