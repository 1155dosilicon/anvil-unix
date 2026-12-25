---
name: rust-systems
title: Rust Systems Programming on Linux/Unix with Anvil
description: Build, test, lint, sanitize and debug Rust on Linux/Unix with `anvil-unix` (Cargo MCP, rust-analyzer, macro expansion, C FFI, fast linkers and LLDB).
---

## Workflow

1. `rust_cargo(action: "check")` while editing, then `"clippy"`, `"test"` and
   `"fmt_check"` (`"fmt"` rewrites files). Fix the first error first; `fixes` holds
   the compiler's own suggestions. Cargo flags without a parameter of their own go
   in `extra_args`: `["--features", "x"]`, `["--all-targets"]`.
2. One test: `rust_cargo(action: "test", test_filter: "name")`. A filter that
   matches nothing is a failure, not a pass. Add `env: {"RUST_BACKTRACE": "1"}`
   for the backtrace of a panic.
3. `rust_cargo(action: "build")` returns the binaries in `output` or
   `executables`. Run them from the shell, or with `run_program` to decode a crash
   signal.
4. Crash, panic or hang: `debug_run(program: "target/debug/<bin>")`. Rust binaries
   use `rust-lldb`, so `String`, `Vec` and `Option` print readably.
5. Shell for the rest: `cargo new`, `cargo add`, `cargo bench`, `cargo tree`.

## Navigation

Pass `symbol` and `line` rather than `col`. `lsp_implementation` finds the `impl`s
of a trait, `lsp_type_definition` the inferred type, `lsp_call_hierarchy` the
callers. `lsp_hover(file, line, symbol: "my_macro", expand_macro: true)` expands the
call of `my_macro!` on that line; rust-analyzer cannot expand built-in derives
(`Debug`, `Clone`), so use `cargo expand` for those. After `lsp_rename`, run
`check`: uses inside macros may be missed.

rust-analyzer runs the project's build scripts and proc-macros. For code you do not
trust, start the server with `ANVIL_UNTRUSTED=1`.

## Tips

- **Faster linking** with `mold` (or `lld`), in `.cargo/config.toml`:
  ```toml
  [target.x86_64-unknown-linux-gnu]
  linker = "clang"
  rustflags = ["-C", "link-arg=-fuse-ld=mold"]
  ```
- **C/C++ FFI**: `cc`, `cxx` and `bindgen` use the system compilers.
  `pkg-config --libs --cflags <lib>` gives the flags of a C library.
- **Unsafe code**: `run_program(program: "target/debug/<bin>", runner: "valgrind")`,
  or `cargo +nightly miri test` from the shell.
- **Offline**: a build that fails to reach the registry is retried with `--offline`.
- **Tests that write files**: use `tempfile::tempdir()`, never `$HOME`.
