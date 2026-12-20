# Anvil Unix (`anvil-unix`)

Native Linux/Unix MCP server, LSP bridge, system toolchain doctor, and AI agent configurator — derived from [`anvil-win`](https://github.com/1155dosilicon/anvil-win) with zero Windows/USB baggage, running directly on top of your host Unix compilers and tools.

## What It Provides for AI Agents

- **Unified MCP stdio server (`anvil-unix mcp`)** with 19 structured tools (JSON-RPC 2.0, concurrent read-only calls, cancellation, progress notifications, prompts & resources):
  - `anvil_doctor`: inspects system compilers/tools (`clang`, `clang++`, `gcc`, `g++`, `rustc`, `cargo`, `cmake`, `ctest`, `ninja`, `make`, `meson`, `nasm`, `as`, `ld.lld`, `mold`, `lldb`, `rust-lldb`, `gdb`, `rust-gdb`, `valgrind`, `strace`, `clangd`, `rust-analyzer`) and runs optional compile+execute smoke tests (C, C++, Rust, Rust+C interop, x86_64 NASM).
  - `rust_cargo`: `check`, `build`, `test`, `clippy`, `doc`, `fmt_check`, `fmt` with `env`, structured 1-based diagnostics, prioritized errors, fix suggestions, and built executable paths.
  - `cc_build` / `cc_test` / `cc_lint_format`: single-file Clang/GCC/NASM builds, auto-detected CMake+Ninja / Meson / Makefile builds, first-class `compiler`, `sanitizers` (auto-routing to `build-san/`), `env`, automatic `clangd` refresh when `compile_commands.json` updates, CTest/Meson/Make tests, `clang-format`, and `clang-tidy`.
  - `run_program`: runs binaries directly or under `valgrind` / `strace` with args/stdin/env/timeout, POSIX process-group cleanup (`setpgid`/`killpg`), ASan/UBSan/Valgrind structured error extraction, filtered failed syscalls, and POSIX crash signal decoding (`SIGSEGV`, `SIGABRT`, `SIGBUS`, `SIGFPE`, `SIGILL`, etc.).
  - `debug_run`: batch LLDB/GDB debugging (auto-selecting `rust-lldb` for Rust binaries) with `stdin`/`env`/`breakpoints`, returning structured `stop_reason`, `backtrace`, frame variables, and `unresolved_breakpoints`.
  - **LSP bridge (`anvil-lsp`)**: `lsp_diagnostics`, `lsp_hover` (including Rust `expand_macro`), `lsp_definition`, `lsp_implementation`, `lsp_type_definition`, `lsp_references`, `lsp_call_hierarchy`, `lsp_symbols`, `lsp_rename`, and `lsp_code_actions` via system `rust-analyzer` and `clangd` — accepting `symbol` on `line` as an alternative to `col` and returning source line `snippet`s.
  - **Skills**: `skill_list`, `skill_read` (5 Unix/Linux engineering guides embedded in the binary).
- **Safe Agent Auto-Configuration (`anvil-unix agents`)**: detects and configures MCP + managed skills for **Antigravity**, **Claude Code / Desktop**, **Codex**, and **SiliconFlower** on Linux/Unix, with automatic backups before editing.

## Quick Start

```bash
# Build release binary and install to ~/.local/bin
cargo build --release --bin anvil-unix
install -Dm755 target/release/anvil-unix ~/.local/bin/anvil-unix

# Verify system toolchains + run C/C++/Rust/NASM smoke tests
anvil-unix doctor --smoke-test

# Auto-configure detected AI agents (MCP + skills)
anvil-unix agents detect
anvil-unix agents setup --yes
```

## Workspace Layout

```text
crates/
├── anvil-core/    # System tool discovery, POSIX process groups, signal decoding, doctor + smoke tests
├── anvil-agents/  # Unix/Linux agent adapters (Antigravity, Claude, Codex, SiliconFlower) + embedded skills
├── anvil-lsp/     # Lazy LSP client pool (rust-analyzer + clangd), POSIX file:// URIs, UTF-16 WorkspaceEdit
├── anvil-mcp/     # Unified MCP stdio server (19 tools, structured diagnostics, progress & cancellation)
└── anvil-cli/     # Single binary `anvil-unix`
skills/            # 5 Linux/Unix-adapted Markdown skills embedded in the binary
```
