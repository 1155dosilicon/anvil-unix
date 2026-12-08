---
name: rust-systems
title: Rust Systems Programming on Linux/Unix with Anvil
description: Build, test, lint, sanitize and debug Rust on Linux/Unix with `anvil-unix` (Cargo MCP, rust-analyzer, macro expansion, C FFI, fast linkers and LLDB).
---

## MCP workflow (prefer over shell)

1. `rust_cargo`: `check` -> `clippy` -> `test` -> `fmt_check`/`fmt` -> `doc` -> `build`.
   Supports `env` (e.g. `{"RUST_BACKTRACE": "1", "RUSTFLAGS": "..."}`).
   Read `summary`, then `diagnostics` (`label`, `notes`, `fixes`) or `tests.failures`.
   Fix the first compiler error first; errors are prioritized ahead of warnings.
2. `build` returns built binary paths in `output` (or `executables`); pass them
   directly to `run_program` (with `env`, `stdin`, POSIX signal decoding, or
   `runner: "valgrind" | "strace"`) or `debug_run` (auto-selects `rust-lldb`
   pretty-printers for Rust binaries; supports `stdin`, `env`, `breakpoints`).
3. LSP tools accept `symbol` on `line` instead of counting `col`: use
   `lsp_hover(expand_macro: true)` to expand macros/derives, `lsp_implementation`
   to find trait `impl`s, `lsp_type_definition` to jump to inferred types, and
   `lsp_call_hierarchy` for callers/callees.
4. Shell fallback (for `cargo new`, `cargo add`, `cargo bench`): `rustup` and
   `cargo` live in `~/.cargo/bin`.

## Linux/Unix Rust tips & fast linking

- **Fast linkers (`mold` / `lld`)**: if `mold` or `ld.lld` is installed, you
  can speed up incremental builds in `.cargo/config.toml`:
  ```toml
  [target.x86_64-unknown-linux-gnu]
  linker = "clang"
  rustflags = ["-C", "link-arg=-fuse-ld=mold"]
  ```
- **C / C++ FFI (`cc` / `cxx` / `bindgen`)**: system `clang`/`gcc` and `glibc`
  match the default `x86_64-unknown-linux-gnu` host target directly. Check
  `pkg-config --libs --cflags <lib>` for system C libraries.
- **Offline fallback**: if `crates.io` is unreachable, pass `--offline` in
  `extra_args` (or `rust_cargo` retries/reports network errors clearly).
- **Debugging & profiling**:
  - Use `debug_run` with debug builds (`target/debug/<bin>`); `rust-lldb` is
    selected automatically when installed so `String`/`Vec`/`Option` print cleanly.
  - Pass `env: {"RUST_BACKTRACE": "1"}` to `rust_cargo` / `run_program`, use
    `run_program(runner: "strace")` for failed syscalls, and
    `run_program(runner: "valgrind")` for unsafe/FFI memory checks.
- **Filesystem tests**: always use `tempfile::tempdir()` instead of writing into
  `$HOME` or system paths.
