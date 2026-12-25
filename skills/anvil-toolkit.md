---
name: anvil-toolkit
title: Anvil Unix Toolkit
description: Use `anvil-unix` on Linux/Unix (system Clang/LLVM, GCC, Rust, CMake, CTest, Ninja, NASM, clangd, rust-analyzer, lldb) - rules, MCP workflow, verification and agent setup.
---

`anvil-unix mcp` exposes the compilers, debuggers and language servers already
installed on this machine. It adds structure (diagnostics, test failures, crash
causes, semantic queries); it does not replace the shell.

## Which one to use

| Task | Use |
|---|---|
| Types, definitions, references, callers, rename | `lsp_*` |
| Build or test and get errors, fixes and failures as data | `rust_cargo`, `cc_build`, `cc_test` |
| Sanitizers, memory errors, failed syscalls | `cc_build(sanitizers: [...])`, `run_program(runner: "valgrind" \| "strace")` |
| Crash, hang or wrong value | `debug_run` |
| Text search | shell: `rg` |
| Run a program and look at, filter or save its output | shell: `./prog \| tail -20`, `> out.txt` |
| `cargo add`, `cargo bench`, `git`, installers | shell |

## Reading answers

- `summary` first, then `diagnostics` (errors first) or `tests.failures`.
- Nothing is cut silently: look for `*_omitted`, `truncated` and
  `response_truncated`. `verbose: true` returns more, still up to a limit.
- Unknown or mistyped parameters are errors and nothing runs.
- Zero tests run is a failure: check the filter or the test registration.
- Lines and columns are 1-based. LSP columns count UTF-16 units; compiler
  columns count bytes or characters. They differ on lines with accents or
  emoji, so pass `symbol` (plus `line`) to `lsp_*` instead of copying a `col`.
- `indexing` or `complete: false`: call again in a few seconds.
- `stale_risk`: the read was answered while an earlier build or run was still
  going. Repeat it if that run changes sources or build files.

## Editing through the server

- `lsp_rename` writes by default; `apply: false` (or `dry_run: true`) previews.
  It refuses when the result could be incomplete. Build afterwards: names inside
  macros, strings and comments are not renamed.
- A clean `lsp_diagnostics` does not prove that the project compiles; a build does.

## Untrusted code

Building, testing and running execute project code. So does rust-analyzer: it
runs build scripts and proc-macros even for `lsp_hover`. Start the server with
`ANVIL_UNTRUSTED=1` in its environment to turn that off (macro-generated items
and compiler errors are then missing). It is not a sandbox: use a container.

## CLI

```bash
anvil-unix doctor --smoke-test --json        # installed tools + C/C++/Rust/NASM samples
anvil-unix agents detect --json              # detected and configured agents
anvil-unix agents setup --yes --json         # register MCP + skills (changed files are backed up)
anvil-unix agents print-config --format json # snippet for other MCP clients
anvil-unix agents remove --yes --json        # remove only Anvil's entries and skills
anvil-unix skills sync --json                # refresh managed skills
```

`setup` and `remove` leave an `anvil` entry that belongs to another program
alone unless `--force` is given.

More: `rust-systems`, `c-modern`, `cpp-modern`, `cmake-ninja-debug`.
