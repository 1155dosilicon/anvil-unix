# Anvil Unix (`anvil-unix`)

Native Linux/Unix MCP server, LSP bridge, system toolchain doctor, and AI agent configurator — derived from [`anvil-ai`](https://github.com/1155dosilicon/anvil-ai) with zero Windows/USB baggage, running directly on top of your host Unix compilers and tools.

## What It Provides for AI Agents

- **Unified MCP stdio server (`anvil-unix mcp`)** with 16 structured tools (JSON-RPC 2.0, cancellation, progress notifications, prompts & resources):
  - `anvil_doctor`: inspects system compilers/tools (`clang`, `clang++`, `gcc`, `g++`, `rustc`, `cargo`, `cmake`, `ctest`, `ninja`, `make`, `nasm`, `as`, `ld.lld`, `mold`, `lldb`, `gdb`, `valgrind`, `strace`, `clangd`, `rust-analyzer`) and runs optional compile+execute smoke tests (C, C++, Rust, Rust+C interop, x86_64 NASM).
  - `rust_cargo`: `check`, `build`, `test`, `clippy`, `doc`, `fmt_check`, `fmt` with structured 1-based diagnostics, prioritized errors, fix suggestions, and built executable paths.
  - `cc_build` / `cc_test` / `cc_lint_format`: single-file Clang/GCC builds, CMake + Ninja builds (emitting `compile_commands.json` and skipping redundant configures), CTest runs, `clang-format`, and `clang-tidy`.
  - `run_program`: runs binaries with stdin/args/timeout, POSIX process-group cleanup (`setpgid`/`killpg`), ASan/UBSan summary extraction, and POSIX crash signal decoding (`SIGSEGV`, `SIGABRT`, `SIGBUS`, `SIGFPE`, `SIGILL`, etc.).
  - `debug_run`: batch LLDB debugging returning structured `stop_reason`, `backtrace`, and frame variables.
  - **LSP bridge (`anvil-lsp`)**: `lsp_diagnostics`, `lsp_hover` (including Rust `expand_macro`), `lsp_definition`, `lsp_references`, `lsp_symbols`, `lsp_rename`, and `lsp_code_actions` via system `rust-analyzer` and `clangd`.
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
├── anvil-mcp/     # Unified MCP stdio server (16 tools, structured diagnostics, progress & cancellation)
└── anvil-cli/     # Single binary `anvil-unix`
skills/            # 5 Linux/Unix-adapted Markdown skills embedded in the binary
```
