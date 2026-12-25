---
name: cpp-modern
title: Modern C++ (C++20/23) with Clang/GCC on Linux/Unix
description: Build, lint, sanitize and debug C++20/23 on Linux/Unix with `anvil-unix` (Clang++, libstdc++, sanitizers, clang-tidy, clangd and LLDB).
---

## Workflow

1. **Build**: `cc_build(files: ["main.cpp"], extra_args: ["-std=c++20"])` for loose
   files; omit `files` for a CMake, Meson or Make project (see `cmake-ninja-debug`).
   Loose files get `-Wall -Wextra -g`; the program's path is in `output`.
2. **Test**: `cc_test()` builds and runs CTest, Meson or Make tests.
3. **Sanitize**: `sanitizers: ["address", "undefined"]` on `cc_build` or `cc_test`.
   Projects then build in `build-san/`, apart from the normal build. Run the
   program with `run_program`: findings are reported even when it exits with 0.
4. **Lint / format**: `cc_lint_format(tool: "clang-tidy", files: ["main.cpp"])` or
   `tool: "clang-format"`; `mode: "fix"` rewrites the files.
5. **Debug**: `debug_run(program: "./main", breakpoints: ["main.cpp:42"])`.

## Navigation

Pass `symbol` and `line` rather than `col`. `lsp_implementation` finds overrides of
a virtual method, `lsp_type_definition` the type behind `auto`, and
`lsp_call_hierarchy` the callers.

clangd only knows the whole project once `compile_commands.json` exists: run
`cc_build` first. "File not found" for a header that does compile means that
clangd has no flags for that file.

## Practices & gotchas

- Executables link `libstdc++` and `glibc` dynamically. Use `static_link: true`
  only when you need a static binary, never with sanitizers.
- Include every standard header you use (`<string>`, `<vector>`, `<algorithm>`,
  `<memory>`, `<cstdint>`, `<format>`): transitive includes change between GCC
  and Clang releases.
- `<format>` needs GCC 13 or newer, `<print>` GCC 14 or newer (Clang normally
  uses the installed libstdc++, so the same limits apply).
- Template errors: fix the first one, and look in its `notes` for the line of
  your own code that caused the instantiation. `-ftemplate-backtrace-limit=0`
  shows the whole chain.
