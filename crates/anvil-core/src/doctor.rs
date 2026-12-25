//! System toolchain health checks and compile/run smoke tests for Unix/Linux.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::Serialize;

use crate::process::{active_call, run_captured, Captured, RunOptions};
use crate::tools::{find_tool, tool_env_vars};

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const SMOKE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
pub struct ToolCheck {
    pub name: String,
    pub category: &'static str,
    pub required: bool,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Populated when the executable exists on disk (e.g. a rustup proxy) but failed its version probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SmokeStatus {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct SmokeCheck {
    pub name: String,
    pub status: SmokeStatus,
    pub detail: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemDoctorReport {
    pub ok: bool,
    pub platform: String,
    pub tools: Vec<ToolCheck>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_required: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_optional: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub smoke_tests: Vec<SmokeCheck>,
}

/// Tracked system tools: `(name, category, version_args)`.
///
/// Requirements are evaluated dynamically so Rust-only, C/C++-only, and GCC/Make
/// Linux/Unix setups all report `ok: true` as long as at least one working compiler
/// toolchain is installed and no installed toolchain is half-broken.
const TRACKED_TOOLS: &[(&str, &str, &[&str])] = &[
    ("clang", "c/c++", &["--version"]),
    ("clang++", "c/c++", &["--version"]),
    ("clangd", "lsp", &["--version"]),
    ("clang-format", "c/c++", &["--version"]),
    ("clang-tidy", "c/c++", &["--version"]),
    ("gcc", "c/c++", &["--version"]),
    ("g++", "c/c++", &["--version"]),
    ("cmake", "build", &["--version"]),
    ("ctest", "build", &["--version"]),
    ("ninja", "build", &["--version"]),
    ("make", "build", &["--version"]),
    ("meson", "build", &["--version"]),
    ("pkg-config", "build", &["--version"]),
    ("as", "asm", &["--version"]),
    ("nasm", "asm", &["--version"]),
    ("ld.lld", "linker", &["--version"]),
    ("mold", "linker", &["--version"]),
    ("rustc", "rust", &["--version"]),
    ("cargo", "rust", &["--version"]),
    ("rust-analyzer", "lsp", &["--version"]),
    ("rustfmt", "rust", &["--version"]),
    ("clippy-driver", "rust", &["--version"]),
    ("lldb", "debug", &["--version"]),
    ("rust-lldb", "debug", &["--version"]),
    ("gdb", "debug", &["--version"]),
    ("rust-gdb", "debug", &["--version"]),
    ("valgrind", "debug", &["--version"]),
    ("strace", "debug", &["--version"]),
];

/// Pick the most informative version line from `--version` output.
///
/// Tools like `clang-tidy --version` emit `"LLVM (http://llvm.org/):"` on line 1
/// and the actual `"LLVM version 21.1.8"` on line 2.
fn extract_version_line(stdout: &str, stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let first = *lines.first()?;
    if first.starts_with("LLVM (") && first.ends_with(':') {
        if let Some(second) = lines.get(1) {
            return Some((*second).to_string());
        }
    }
    Some(first.to_string())
}

enum ProbeResult {
    Ok(Option<String>),
    Failed(String),
}

fn run_limited(cmd: &mut Command, timeout: Duration, cancel: &AtomicBool) -> std::io::Result<Captured> {
    let mut opts = RunOptions::new(timeout);
    opts.cancel = Some(cancel);
    run_captured(cmd, &opts)
}

fn probe_version(path: &Path, args: &[&str], cancel: &AtomicBool) -> ProbeResult {
    let mut cmd = Command::new(path);
    cmd.args(args);
    for (k, v) in tool_env_vars() {
        cmd.env(k, v);
    }
    let cap: Captured = match run_limited(&mut cmd, VERSION_TIMEOUT, cancel) {
        Ok(c) => c,
        Err(e) => return ProbeResult::Failed(format!("failed to execute: {e}")),
    };
    if !cap.success() {
        let detail = cap.first_line().unwrap_or_else(|| cap.describe_failure());
        return ProbeResult::Failed(detail);
    }
    ProbeResult::Ok(extract_version_line(&cap.stdout, &cap.stderr))
}

fn evaluate_requirements(tools: &mut [ToolCheck]) -> (Vec<String>, Vec<String>) {
    let has = |name: &str, tools: &[ToolCheck]| tools.iter().any(|t| t.name == name && t.found);

    let has_c = has("clang", tools) || has("gcc", tools);
    let has_cxx = has("clang++", tools) || has("g++", tools);
    let has_rustc = has("rustc", tools);
    let has_cargo = has("cargo", tools);

    let mut missing_required = Vec::new();
    let mut missing_optional = Vec::new();

    // Mark tools required dynamically based on which ecosystems are present.
    let need_any_compiler = !has_c && !has_cxx && !has_rustc && !has_cargo;
    for t in tools.iter_mut() {
        t.required = match t.name.as_str() {
            "rustc" => has_cargo && !has_rustc,
            "cargo" => has_rustc && !has_cargo,
            _ => false,
        };
        if !t.found {
            if t.required {
                missing_required.push(t.name.clone());
            } else {
                missing_optional.push(t.name.clone());
            }
        }
    }
    if need_any_compiler {
        missing_required.push("compiler (clang/gcc or rustc+cargo)".into());
    }

    (missing_required, missing_optional)
}

/// Inspect installed system tools and optionally run compile+execute smoke tests.
pub fn run_system_doctor(smoke_test: bool) -> SystemDoctorReport {
    run_system_doctor_cancellable(smoke_test, &AtomicBool::new(false))
}

/// [`run_system_doctor`] that stops early, with `ok: false`, once `cancel` is set.
pub fn run_system_doctor_cancellable(smoke_test: bool, cancel: &AtomicBool) -> SystemDoctorReport {
    let _active = active_call();
    let mut tools = Vec::with_capacity(TRACKED_TOOLS.len());

    for &(name, category, ver_args) in TRACKED_TOOLS {
        let path = find_tool(name);
        let (found, version, error) = match path.as_deref() {
            Some(p) => match probe_version(p, ver_args, cancel) {
                ProbeResult::Ok(v) => (true, v, None),
                ProbeResult::Failed(err) => (false, None, Some(err)),
            },
            None => (false, None, None),
        };
        tools.push(ToolCheck {
            name: name.to_string(),
            category,
            required: false,
            found,
            path,
            version,
            error,
        });
    }

    let (missing_required, missing_optional) = evaluate_requirements(&mut tools);
    let smoke_tests = if smoke_test {
        run_smoke_tests(cancel)
    } else {
        Vec::new()
    };
    let smoke_ok = smoke_tests.iter().all(|s| s.status != SmokeStatus::Failed);
    let ok = missing_required.is_empty() && smoke_ok;

    SystemDoctorReport {
        ok,
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        tools,
        missing_required,
        missing_optional,
        smoke_tests,
    }
}

fn run_smoke_tests(cancel: &AtomicBool) -> Vec<SmokeCheck> {
    let Ok(tmp) = tempfile::tempdir() else {
        return vec![SmokeCheck {
            name: "setup".into(),
            status: SmokeStatus::Failed,
            detail: "failed to create temp directory".into(),
            elapsed_ms: 0,
        }];
    };
    let dir = tmp.path();
    vec![
        smoke_c(dir, cancel),
        smoke_cpp(dir, cancel),
        smoke_rust(dir, cancel),
        smoke_rust_c_interop(dir, cancel),
        smoke_asm_nasm(dir, cancel),
    ]
}

fn exec_checked<I, S>(program: &Path, args: I, cwd: &Path, cancel: &AtomicBool) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    for (k, v) in tool_env_vars() {
        cmd.env(k, v);
    }
    let cap = run_limited(&mut cmd, SMOKE_TIMEOUT, cancel).map_err(|e| format!("spawn failed: {e}"))?;
    if !cap.success() {
        return Err(cap.describe_failure());
    }
    Ok(cap.stdout.trim().to_string())
}

fn write_smoke(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn smoke_c(dir: &Path, cancel: &AtomicBool) -> SmokeCheck {
    let started = std::time::Instant::now();
    let Some(cc) = find_tool("clang").or_else(|| find_tool("gcc")) else {
        return SmokeCheck {
            name: "c".into(),
            status: SmokeStatus::Skipped,
            detail: "neither clang nor gcc found".into(),
            elapsed_ms: 0,
        };
    };
    let src = dir.join("smoke.c");
    let bin = dir.join("smoke_c");
    let res = write_smoke(
        &src,
        "#include <stdio.h>\nint main(void){puts(\"anvil-c-ok\");return 0;}\n",
    )
    .and_then(|_| {
        exec_checked(
            &cc,
            [
                OsStr::new("-std=c17"),
                OsStr::new("-Wall"),
                OsStr::new("-Wextra"),
                src.as_os_str(),
                OsStr::new("-o"),
                bin.as_os_str(),
            ],
            dir,
            cancel,
        )
    })
    .and_then(|_| exec_checked(&bin, std::iter::empty::<&OsStr>(), dir, cancel));
    match res {
        Ok(out) if out == "anvil-c-ok" => SmokeCheck {
            name: "c".into(),
            status: SmokeStatus::Passed,
            detail: format!(
                "compiled and ran with {}",
                cc.file_name().unwrap_or_default().to_string_lossy()
            ),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Ok(out) => SmokeCheck {
            name: "c".into(),
            status: SmokeStatus::Failed,
            detail: format!("unexpected output: {out}"),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Err(e) => SmokeCheck {
            name: "c".into(),
            status: SmokeStatus::Failed,
            detail: e,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn smoke_cpp(dir: &Path, cancel: &AtomicBool) -> SmokeCheck {
    let started = std::time::Instant::now();
    let Some(cxx) = find_tool("clang++").or_else(|| find_tool("g++")) else {
        return SmokeCheck {
            name: "cpp".into(),
            status: SmokeStatus::Skipped,
            detail: "neither clang++ nor g++ found".into(),
            elapsed_ms: 0,
        };
    };
    let src = dir.join("smoke.cpp");
    let bin = dir.join("smoke_cpp");
    let res = write_smoke(
        &src,
        "#include <iostream>\n#include <vector>\nint main(){std::vector<int> v{1,2,3};std::cout<<\"anvil-cpp-\"<<v.size()<<'\\n';}\n",
    )
    .and_then(|_| {
        exec_checked(
            &cxx,
            [
                OsStr::new("-std=c++20"),
                OsStr::new("-Wall"),
                OsStr::new("-Wextra"),
                src.as_os_str(),
                OsStr::new("-o"),
                bin.as_os_str(),
            ],
            dir,
        cancel,
        )
    })
    .and_then(|_| exec_checked(&bin, std::iter::empty::<&OsStr>(), dir, cancel));
    match res {
        Ok(out) if out == "anvil-cpp-3" => SmokeCheck {
            name: "cpp".into(),
            status: SmokeStatus::Passed,
            detail: format!(
                "compiled and ran with {}",
                cxx.file_name().unwrap_or_default().to_string_lossy()
            ),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Ok(out) => SmokeCheck {
            name: "cpp".into(),
            status: SmokeStatus::Failed,
            detail: format!("unexpected output: {out}"),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Err(e) => SmokeCheck {
            name: "cpp".into(),
            status: SmokeStatus::Failed,
            detail: e,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn smoke_rust(dir: &Path, cancel: &AtomicBool) -> SmokeCheck {
    let started = std::time::Instant::now();
    let Some(rustc) = find_tool("rustc") else {
        return SmokeCheck {
            name: "rust".into(),
            status: SmokeStatus::Skipped,
            detail: "rustc not found".into(),
            elapsed_ms: 0,
        };
    };
    let src = dir.join("smoke.rs");
    let bin = dir.join("smoke_rs");
    let res = write_smoke(&src, "fn main(){println!(\"anvil-rust-ok\");}\n")
        .and_then(|_| {
            exec_checked(
                &rustc,
                [src.as_os_str(), OsStr::new("-o"), bin.as_os_str()],
                dir,
                cancel,
            )
        })
        .and_then(|_| exec_checked(&bin, std::iter::empty::<&OsStr>(), dir, cancel));
    match res {
        Ok(out) if out == "anvil-rust-ok" => SmokeCheck {
            name: "rust".into(),
            status: SmokeStatus::Passed,
            detail: "compiled and ran with rustc".into(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Ok(out) => SmokeCheck {
            name: "rust".into(),
            status: SmokeStatus::Failed,
            detail: format!("unexpected output: {out}"),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Err(e) => SmokeCheck {
            name: "rust".into(),
            status: SmokeStatus::Failed,
            detail: e,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn smoke_rust_c_interop(dir: &Path, cancel: &AtomicBool) -> SmokeCheck {
    let started = std::time::Instant::now();
    let (Some(cc), Some(ar), Some(rustc)) = (
        find_tool("clang").or_else(|| find_tool("gcc")),
        find_tool("ar").or_else(|| find_tool("llvm-ar")),
        find_tool("rustc"),
    ) else {
        return SmokeCheck {
            name: "rust_c_interop".into(),
            status: SmokeStatus::Skipped,
            detail: "requires clang/gcc, ar, and rustc".into(),
            elapsed_ms: 0,
        };
    };
    let c_src = dir.join("add.c");
    let obj = dir.join("add.o");
    let lib = dir.join("libadd.a");
    let rs_src = dir.join("interop.rs");
    let bin = dir.join("smoke_interop");
    let res = write_smoke(&c_src, "int anvil_add(int a, int b) { return a + b; }\n")
        .and_then(|_| {
            write_smoke(
                &rs_src,
                "extern \"C\" { fn anvil_add(a: i32, b: i32) -> i32; }\nfn main() { println!(\"{}\", unsafe { anvil_add(20, 22) }); }\n",
            )
        })
        .and_then(|_| exec_checked(&cc, [OsStr::new("-c"), c_src.as_os_str(), OsStr::new("-o"), obj.as_os_str()], dir, cancel))
        .and_then(|_| exec_checked(&ar, [OsStr::new("rcs"), lib.as_os_str(), obj.as_os_str()], dir, cancel))
        .and_then(|_| {
            exec_checked(
                &rustc,
                [
                    rs_src.as_os_str(),
                    OsStr::new("-L"),
                    dir.as_os_str(),
                    OsStr::new("-l"),
                    OsStr::new("static=add"),
                    OsStr::new("-o"),
                    bin.as_os_str(),
                ],
                dir,
            cancel,
            )
        })
        .and_then(|_| exec_checked(&bin, std::iter::empty::<&OsStr>(), dir, cancel));
    match res {
        Ok(out) if out == "42" => SmokeCheck {
            name: "rust_c_interop".into(),
            status: SmokeStatus::Passed,
            detail: "C static library linked and called from Rust".into(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Ok(out) => SmokeCheck {
            name: "rust_c_interop".into(),
            status: SmokeStatus::Failed,
            detail: format!("unexpected output: {out}"),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Err(e) => SmokeCheck {
            name: "rust_c_interop".into(),
            status: SmokeStatus::Failed,
            detail: e,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn smoke_asm_nasm(dir: &Path, cancel: &AtomicBool) -> SmokeCheck {
    let started = std::time::Instant::now();
    if std::env::consts::OS != "linux" || std::env::consts::ARCH != "x86_64" {
        return SmokeCheck {
            name: "asm_nasm".into(),
            status: SmokeStatus::Skipped,
            detail: "only runs on linux-x86_64".into(),
            elapsed_ms: 0,
        };
    }
    let (Some(nasm), Some(ld)) = (find_tool("nasm"), find_tool("ld").or_else(|| find_tool("ld.lld"))) else {
        return SmokeCheck {
            name: "asm_nasm".into(),
            status: SmokeStatus::Skipped,
            detail: "nasm or ld not found".into(),
            elapsed_ms: 0,
        };
    };
    let asm = dir.join("smoke.asm");
    let obj = dir.join("smoke_asm.o");
    let bin = dir.join("smoke_asm");
    let res = write_smoke(
        &asm,
        "section .data\nmsg db \"anvil-asm-ok\", 10\nlen equ $ - msg\nsection .text\nglobal _start\n_start:\n  mov rax, 1\n  mov rdi, 1\n  mov rsi, msg\n  mov rdx, len\n  syscall\n  mov rax, 60\n  xor rdi, rdi\n  syscall\n",
    )
    .and_then(|_| {
        exec_checked(
            &nasm,
            [
                OsStr::new("-f"),
                OsStr::new("elf64"),
                asm.as_os_str(),
                OsStr::new("-o"),
                obj.as_os_str(),
            ],
            dir,
        cancel,
        )
    })
    .and_then(|_| exec_checked(&ld, [obj.as_os_str(), OsStr::new("-o"), bin.as_os_str()], dir, cancel))
    .and_then(|_| exec_checked(&bin, std::iter::empty::<&OsStr>(), dir, cancel));
    let ld_name = ld.file_name().unwrap_or_default().to_string_lossy();
    match res {
        Ok(out) if out == "anvil-asm-ok" => SmokeCheck {
            name: "asm_nasm".into(),
            status: SmokeStatus::Passed,
            detail: format!("assembled ELF64 with nasm and linked with {ld_name}"),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Ok(out) => SmokeCheck {
            name: "asm_nasm".into(),
            status: SmokeStatus::Failed,
            detail: format!("unexpected output: {out}"),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Err(e) => SmokeCheck {
            name: "asm_nasm".into(),
            status: SmokeStatus::Failed,
            detail: e,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mk_check(name: &str, found: bool) -> ToolCheck {
        ToolCheck {
            name: name.into(),
            category: "test",
            required: false,
            found,
            path: None,
            version: None,
            error: None,
        }
    }

    #[test]
    fn broken_proxy_fails_version_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let proxy = tmp.path().join("rust-analyzer");
        fs::write(
            &proxy,
            "#!/bin/sh\necho \"error: 'rust-analyzer' is not installed\" >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).unwrap();
        match probe_version(&proxy, &["--version"], &AtomicBool::new(false)) {
            ProbeResult::Failed(msg) => assert!(msg.contains("not installed"), "{msg}"),
            ProbeResult::Ok(v) => panic!("broken proxy must not succeed: {v:?}"),
        }
    }

    #[test]
    fn cancelling_stops_the_doctor_at_once() {
        let started = std::time::Instant::now();
        let report = run_system_doctor_cancellable(true, &AtomicBool::new(true));
        assert!(!report.ok);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    }

    #[test]
    fn extracts_second_line_for_clang_tidy_version() {
        let out = "LLVM (http://llvm.org/):\n  LLVM version 21.1.8\n  Optimized build.\n";
        assert_eq!(extract_version_line(out, "").as_deref(), Some("LLVM version 21.1.8"));
        assert_eq!(
            extract_version_line("clang version 21.1.8\nTarget: x86_64\n", "").as_deref(),
            Some("clang version 21.1.8")
        );
    }

    #[test]
    fn dynamic_requirements_support_gcc_only_or_rust_only_setups() {
        // GCC-only setup (no clang, no rust) is healthy.
        let mut gcc_only = vec![mk_check("gcc", true), mk_check("g++", true), mk_check("clang", false)];
        let (req, opt) = evaluate_requirements(&mut gcc_only);
        assert!(req.is_empty(), "gcc-only should be ok: {req:?}");
        assert!(opt.contains(&"clang".to_string()));

        // Rust-only setup (rustc + cargo) is healthy.
        let mut rust_only = vec![
            mk_check("rustc", true),
            mk_check("cargo", true),
            mk_check("clang", false),
        ];
        let (req, _) = evaluate_requirements(&mut rust_only);
        assert!(req.is_empty(), "rust-only should be ok: {req:?}");

        // Half-broken Rust setup (rustc without cargo) flags cargo as missing_required.
        let mut half_rust = vec![mk_check("rustc", true), mk_check("cargo", false)];
        let (req, _) = evaluate_requirements(&mut half_rust);
        assert_eq!(req, vec!["cargo".to_string()]);

        // Zero compilers at all fails doctor.
        let mut empty = vec![
            mk_check("clang", false),
            mk_check("gcc", false),
            mk_check("rustc", false),
        ];
        let (req, _) = evaluate_requirements(&mut empty);
        assert!(!req.is_empty());
    }
}
