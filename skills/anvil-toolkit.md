---
name: anvil-toolkit
title: Anvil Unix Toolkit
description: Use `anvil-unix` on Linux/Unix (system Clang/LLVM, GCC, Rust, CMake, CTest, Ninja, NASM, clangd, rust-analyzer, lldb) - rules, MCP workflow, verification and agent setup.
---

`anvil-unix` provides a unified MCP server (`anvil-unix mcp`) and LSP bridge
over your native Linux/Unix system toolchains (`clang`, `clang++`, `gcc`,
`g++`, `cargo`, `rustc`, `cmake`, `ctest`, `ninja`, `make`, `meson`, `nasm`,
`as`, `ld.lld`, `mold`, `lldb`, `rust-lldb`, `gdb`, `rust-gdb`, `clang-format`,
`clang-tidy`, `clangd`, `rust-analyzer`, `valgrind`, `strace`).

## Rules (read before coding)

- **Prefer MCP tools over raw shell commands** for building, testing, linting,
  running and debugging (`rust_cargo`, `cc_build`, `cc_test`, `cc_lint_format`,
  `run_program`, `debug_run`, `lsp_*`): they return compact `summary`,
  structured 1-based `diagnostics` (with `fixes`), POSIX signal crash decoding,
  Valgrind/strace summaries (`run_program(runner: "valgrind" | "strace")`),
  custom `env` vars, and built executable paths (`output`/`executables`),
  omitting raw stdout/stderr unless needed (`verbose: true` restores raw output,
  `command` and full transcripts). Check `tools/list` for exact parameters.
- **LSP vs text search**: use fast local `grep`/`rg` for plain text lookups;
  use `lsp_*` for types, `expand_macro`, semantic definitions, implementations
  (`lsp_implementation`), type definitions (`lsp_type_definition`), references
  (with source `snippet`s), call hierarchy (`lsp_call_hierarchy`), code actions
  and `lsp_rename`. Pass `symbol` on `line` instead of counting `col`. Read-only
  LSP calls execute concurrently. If an LSP call returns `indexing` or
  `complete: false`, call it again.
- **System toolchains**: `anvil-unix` uses the host system compilers and
  `rustup`/Cargo installation directly (automatically ensuring `~/.cargo/bin`
  and `~/.local/bin` are on `PATH`, setting `CMAKE_POLICY_VERSION_MINIMUM=3.5`
  for legacy CMake projects under CMake 4, and refreshing `clangd` automatically
  when `cc_build` generates or updates `compile_commands.json`).
- **Task guides**: read `rust-systems`, `c-modern`, `cpp-modern`, or
  `cmake-ninja-debug` for language and Linux/Unix debugging workflows.

## CLI health & agent setup

Always pass `--json` (single JSON document on stdout, warnings on stderr) when
invoked by an agent:

```bash
anvil-unix doctor --smoke-test --json        # check system compilers + run C/C++/Rust/NASM smoke tests
anvil-unix agents detect --json              # detected/configured agents (antigravity, claude, codex, siliconflower)
anvil-unix agents setup --yes --json         # configure MCP + skills (backs up modified files first)
anvil-unix agents print-config --format json # MCP snippet for other clients
anvil-unix agents remove --yes --json        # remove only Anvil entries/skills
anvil-unix skills sync --json                # refresh managed skills across detected agents
```
