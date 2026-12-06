---
name: cpp-modern
title: Modern C++ (C++20/23) with Clang/GCC on Linux/Unix
description: Build, lint, sanitize and debug C++20/23 on Linux/Unix with `anvil-unix` (Clang++, libstdc++, sanitizers, clang-tidy, clangd and LLDB).
---

## MCP workflow (prefer over shell)

1. **Single file(s)**: `cc_build(files: ["main.cpp"], extra_args: ["-std=c++20"])`
   (or `-std=c++23`). Injects `-Wall -Wextra -g` and fix-its automatically and
   returns `output`. For multiple files use CMake (`cmake-ninja-debug` skill).
2. **Lint / format**: `cc_lint_format(tool: "clang-format" | "clang-tidy", mode: "check" | "fix", files: [...])`.
   `clang-tidy` auto-finds `build/compile_commands.json` and uses Anvil default
   checks when `.clang-tidy` is absent.
3. **Test / run / debug**: `cc_test`, `run_program`, `debug_run` (LLDB
   backtrace, `variables`, `breakpoints`).
4. **CLI fallback**: `clang++ -std=c++20 -Wall -Wextra -Wpedantic -g main.cpp -o main`.

## Linux/Unix C++ practices & gotchas

- **Dynamic linking is standard on Linux**: executables dynamically link
  `libstdc++` and `glibc` by default (unlike Windows standalone `.exe`
  packaging). Only pass `static_link: true` (`-static`) when explicitly
  building a static binary and never combine `-static` with sanitizers.
- **Explicit standard headers**: include every header you directly use
  (`<string>`, `<vector>`, `<algorithm>`, `<memory>`, `<cstdint>`, `<format>`)
  instead of relying on transitive includes between GCC/Clang releases.
- **Sanitizers**:
  ```bash
  clang++ -std=c++20 -g -O1 -fno-omit-frame-pointer -fsanitize=address,undefined main.cpp -o main
  ```
  Run directly with `run_program` (ASan/UBSan summaries are extracted even on
  exit 0) or under `debug_run`.
- **clangd**: requires `compile_commands.json` (`cc_build` CMake generates
  `build/compile_commands.json`; copy to root or add
  `CompileFlags: { CompilationDatabase: build }` in `.clangd`, or use
  `compile_flags.txt` without CMake). Missing header errors in `clangd` usually
  mean an include directory is missing from `CMakeLists.txt`.
- **Template errors**: fix the first error first; inspect `in instantiation of`
  / `note: candidate` (pass `-ftemplate-backtrace-limit=0` if truncated).
