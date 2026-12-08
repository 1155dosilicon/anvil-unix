---
name: cpp-modern
title: Modern C++ (C++20/23) with Clang/GCC on Linux/Unix
description: Build, lint, sanitize and debug C++20/23 on Linux/Unix with `anvil-unix` (Clang++, libstdc++, sanitizers, clang-tidy, clangd and LLDB).
---

## MCP workflow (prefer over shell)

1. **Single file(s) / Projects**: `cc_build(files: ["main.cpp"], extra_args: ["-std=c++20"])`
   (or `-std=c++23`, `compiler: "clang" | "gcc"`, `sanitizers: ["address", "undefined"]`).
   Injects `-Wall -Wextra -g` and fix-its automatically and returns `output`.
   Omit `files` for CMake, Meson, or Makefile projects (`cmake-ninja-debug` skill).
2. **Lint / format**: `cc_lint_format(tool: "clang-format" | "clang-tidy", mode: "check" | "fix", files: [...])`.
   `clang-tidy` auto-finds `compile_commands.json` (`build/`, `build-san/`, `builddir/`)
   and uses Anvil default checks when `.clang-tidy` is absent.
3. **Test / run / debug**: `cc_test`, `run_program` (supports `env`, `stdin`,
   `runner: "direct" | "valgrind" | "strace"`), `debug_run` (LLDB/GDB backtrace,
   `variables`, `stdin`, `env`, `breakpoints`, `unresolved_breakpoints`).
4. **LSP navigation**: use `symbol` on `line` instead of counting `col`;
   `lsp_implementation` finds virtual overrides, `lsp_type_definition` resolves
   `auto` types, and `lsp_call_hierarchy` traces callers/callees.

## Linux/Unix C++ practices & gotchas

- **Dynamic linking is standard on Linux**: executables dynamically link
  `libstdc++` and `glibc` by default (unlike Windows standalone `.exe`
  packaging). Only pass `static_link: true` (`-static`) when explicitly
  building a static binary and never combine `-static` with sanitizers.
- **Explicit standard headers**: include every header you directly use
  (`<string>`, `<vector>`, `<algorithm>`, `<memory>`, `<cstdint>`, `<format>`)
  instead of relying on transitive includes between GCC/Clang releases.
- **Sanitizers**: pass `sanitizers: ["address", "undefined"]` to `cc_build` /
  `cc_test` (routes CMake/Meson builds to `build-san/` automatically), then run
  via `run_program` (ASan/UBSan summaries are extracted even on exit 0; pass
  `env: {"ASAN_OPTIONS": "..."}` as needed).
- **clangd**: `cc_build` generates `compile_commands.json` and refreshes
  `clangd` automatically when configured/reconfigured. Missing header errors in
  `clangd` usually mean an include directory is missing from `CMakeLists.txt`
  or `meson.build`.
- **Template errors**: fix the first error first; inspect `in instantiation of`
  / `note: candidate` (pass `-ftemplate-backtrace-limit=0` if truncated).
