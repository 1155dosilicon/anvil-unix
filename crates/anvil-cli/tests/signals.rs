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
    wait_for("the program to start", || running("4005.5") >= 1 && left() > 0);
    end_with(server, libc::SIGTERM);
    assert_eq!(left(), 0);
    wait_for("everything to be killed", || running("4005.5") == 0);
}

#[test]
fn a_client_that_ignores_sigchld_gets_the_real_exit_status() {
    use std::os::unix::process::CommandExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anvil-unix"));
    cmd.arg("mcp")
        .current_dir(tmp.path())
        .env("ANVIL_HOME", tmp.path().join("home"))
        .env("TMPDIR", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut server = cmd.spawn().unwrap();
    let calls = [
        json!({"program": "sh", "args": ["-c", "echo hi; exit 3"]}),
        // A program that cannot start: the standard library waits for the failed child.
        json!({"program": "./broken"}),
    ];
    std::fs::write(tmp.path().join("broken"), "#!/nonexistent/interpreter\n").unwrap();
    std::fs::set_permissions(
        tmp.path().join("broken"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    for (id, args) in calls.iter().enumerate() {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "run_program", "arguments": args}});
        writeln!(server.stdin.as_mut().unwrap(), "{call}").unwrap();
    }
    // Closes stdin; the server answers what it was asked and ends.
    let out = server.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let answer = |id: usize| -> Value {
        let line = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap());
        let found = line
            .into_iter()
            .find(|v| v["id"] == id)
            .unwrap_or_else(|| panic!("{text}"));
        serde_json::from_str(found["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let ran = answer(0);
    assert_eq!(ran["exit_code"], 3, "{text}");
    assert!(ran.get("timed_out").is_none(), "{text}");
    assert!(answer(1)["error"].as_str().unwrap().contains("No such file"), "{text}");
}

/// clangd writes a precompiled header per open file to its temporary directory, and only deletes
/// them when it ends by itself.
#[test]
fn clangd_leaves_no_temporary_files_behind() {
    if anvil_core::tools::find_tool("clangd").is_none() {
        eprintln!("skipping: clangd is not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("a.cpp"),
        "#include <string>\nint main() { return 0; }\n",
    )
    .unwrap();
    let left = || -> Vec<std::path::PathBuf> {
        let entries = std::fs::read_dir(tmp.path()).unwrap();
        entries
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                name.starts_with("anvil-clangd-") || name.ends_with(".pch")
            })
            .collect()
    };
    let start = || {
        let server = start_call(tmp.path(), "lsp_diagnostics", json!({"file": "a.cpp"}));
        let mine = format!("anvil-clangd-{}-", server.id());
        wait_for("the precompiled header", || {
            left().iter().any(|dir| {
                dir.file_name().unwrap().to_string_lossy().starts_with(&mine)
                    && std::fs::read_dir(dir).is_ok_and(|mut files| files.next().is_some())
            })
        });
        server
    };
    end_with(start(), libc::SIGTERM);
    assert_eq!(left(), Vec::<std::path::PathBuf>::new());

    // Nothing can clean up after SIGKILL: the next server does.
    end_with(start(), libc::SIGKILL);
    let abandoned = left();
    assert_eq!(abandoned.len(), 1);
    let next = start();
    assert!(!abandoned[0].exists());
    end_with(next, libc::SIGTERM);
    assert_eq!(left(), Vec::<std::path::PathBuf>::new());
}
