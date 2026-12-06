//! System toolchain health checks and compile/run smoke tests for Unix/Linux.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use crate::process::run_with_timeout;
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

const TRACKED_TOOLS: &[(&str, &str, bool, &[&str])] = &[
    ("clang", "c/c++", true, &["--version"]),
    ("clang++", "c/c++", true, &["--version"]),
    ("clangd", "lsp", true, &["--version"]),
    ("clang-format", "c/c++", false, &["--version"]),
    ("clang-tidy", "c/c++", false, &["--version"]),
    ("gcc", "c/c++", false, &["--version"]),
    ("g++", "c/c++", false, &["--version"]),
    ("cmake", "build", true, &["--version"]),
    ("ctest", "build", false, &["--version"]),
    ("ninja", "build", true, &["--version"]),
    ("make", "build", false, &["--version"]),
    ("pkg-config", "build", false, &["--version"]),
    ("as", "asm", false, &["--version"]),
    ("nasm", "asm", false, &["--version"]),
    ("ld.lld", "linker", false, &["--version"]),
    ("mold", "linker", false, &["--version"]),
    ("rustc", "rust", true, &["--version"]),
    ("cargo", "rust", true, &["--version"]),
    ("rust-analyzer", "lsp", true, &["--version"]),
    ("rustfmt", "rust", false, &["--version"]),
    ("clippy-driver", "rust", false, &["--version"]),
    ("lldb", "debug", false, &["--version"]),
    ("gdb", "debug", false, &["--version"]),
    ("valgrind", "debug", false, &["--version"]),
    ("strace", "debug", false, &["--version"]),
];

fn probe_version(path: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.args(args);
    for (k, v) in tool_env_vars() {
        cmd.env(k, v);
    }
    let cap = run_with_timeout(&mut cmd, VERSION_TIMEOUT).ok()?;
    cap.first_line()
}

/// Inspect installed system tools and optionally run compile+execute smoke tests.
pub fn run_system_doctor(smoke_test: bool) -> SystemDoctorReport {
    let mut tools = Vec::with_capacity(TRACKED_TOOLS.len());
    let mut missing_required = Vec::new();
    let mut missing_optional = Vec::new();

    for &(name, category, required, ver_args) in TRACKED_TOOLS {
        let path = find_tool(name);
        let version = path.as_deref().and_then(|p| probe_version(p, ver_args));
        let found = path.is_some();
        if !found {
            if required {
                missing_required.push(name.to_string());
            } else {
                missing_optional.push(name.to_string());
            }
        }
        tools.push(ToolCheck {
            name: name.to_string(),
            category,
            required,
            found,
            path,
            version,
        });
    }

    let smoke_tests = if smoke_test { run_smoke_tests() } else { Vec::new() };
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

fn run_smoke_tests() -> Vec<SmokeCheck> {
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
        smoke_c(dir),
        smoke_cpp(dir),
        smoke_rust(dir),
        smoke_rust_c_interop(dir),
        smoke_asm_nasm(dir),
    ]
}

fn exec_checked(program: &Path, args: &[&str], cwd: &Path) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    for (k, v) in tool_env_vars() {
        cmd.env(k, v);
    }
    let cap = run_with_timeout(&mut cmd, SMOKE_TIMEOUT).map_err(|e| format!("spawn failed: {e}"))?;
    if !cap.success() {
        return Err(cap.describe_failure());
    }
    Ok(cap.stdout.trim().to_string())
}

fn smoke_c(dir: &Path) -> SmokeCheck {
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
    let _ = fs::write(&src, "#include <stdio.h>\nint main(void){puts(\"anvil-c-ok\");return 0;}\n");
    let res = exec_checked(
        &cc,
        &["-std=c17", "-Wall", "-Wextra", src.to_str().unwrap(), "-o", bin.to_str().unwrap()],
        dir,
    )
    .and_then(|_| exec_checked(&bin, &[], dir));
    match res {
        Ok(out) if out == "anvil-c-ok" => SmokeCheck {
            name: "c".into(),
            status: SmokeStatus::Passed,
            detail: format!("compiled and ran with {}", cc.file_name().unwrap().to_string_lossy()),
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

fn smoke_cpp(dir: &Path) -> SmokeCheck {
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
    let _ = fs::write(
        &src,
        "#include <iostream>\n#include <vector>\nint main(){std::vector<int> v{1,2,3};std::cout<<\"anvil-cpp-\"<<v.size()<<'\\n';}\n",
    );
    let res = exec_checked(
        &cxx,
        &["-std=c++20", "-Wall", "-Wextra", src.to_str().unwrap(), "-o", bin.to_str().unwrap()],
        dir,
    )
    .and_then(|_| exec_checked(&bin, &[], dir));
    match res {
        Ok(out) if out == "anvil-cpp-3" => SmokeCheck {
            name: "cpp".into(),
            status: SmokeStatus::Passed,
            detail: format!("compiled and ran with {}", cxx.file_name().unwrap().to_string_lossy()),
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

fn smoke_rust(dir: &Path) -> SmokeCheck {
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
    let _ = fs::write(&src, "fn main(){println!(\"anvil-rust-ok\");}\n");
    let res = exec_checked(&rustc, &[src.to_str().unwrap(), "-o", bin.to_str().unwrap()], dir)
        .and_then(|_| exec_checked(&bin, &[], dir));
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

fn smoke_rust_c_interop(dir: &Path) -> SmokeCheck {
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
    let _ = fs::write(&c_src, "int anvil_add(int a, int b) { return a + b; }\n");
    let _ = fs::write(
        &rs_src,
        "extern \"C\" { fn anvil_add(a: i32, b: i32) -> i32; }\nfn main() { println!(\"{}\", unsafe { anvil_add(20, 22) }); }\n",
    );
    let res = exec_checked(&cc, &["-c", c_src.to_str().unwrap(), "-o", obj.to_str().unwrap()], dir)
        .and_then(|_| exec_checked(&ar, &["rcs", lib.to_str().unwrap(), obj.to_str().unwrap()], dir))
        .and_then(|_| {
            exec_checked(
                &rustc,
                &[
                    rs_src.to_str().unwrap(),
                    "-L",
                    dir.to_str().unwrap(),
                    "-l",
                    "static=add",
                    "-o",
                    bin.to_str().unwrap(),
                ],
                dir,
            )
        })
        .and_then(|_| exec_checked(&bin, &[], dir));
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

fn smoke_asm_nasm(dir: &Path) -> SmokeCheck {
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
    let _ = fs::write(
        &asm,
        "section .data\nmsg db \"anvil-asm-ok\", 10\nlen equ $ - msg\nsection .text\nglobal _start\n_start:\n  mov rax, 1\n  mov rdi, 1\n  mov rsi, msg\n  mov rdx, len\n  syscall\n  mov rax, 60\n  xor rdi, rdi\n  syscall\n",
    );
    let res = exec_checked(
        &nasm,
        &["-f", "elf64", asm.to_str().unwrap(), "-o", obj.to_str().unwrap()],
        dir,
    )
    .and_then(|_| exec_checked(&ld, &[obj.to_str().unwrap(), "-o", bin.to_str().unwrap()], dir))
    .and_then(|_| exec_checked(&bin, &[], dir));
    match res {
        Ok(out) if out == "anvil-asm-ok" => SmokeCheck {
            name: "asm_nasm".into(),
            status: SmokeStatus::Passed,
            detail: "assembled ELF64 with nasm and linked with ld".into(),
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
