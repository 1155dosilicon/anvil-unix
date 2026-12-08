---
name: c-modern
title: Modern C (C11/C17/C23) & Assembly on Linux/Unix
description: Build, lint, sanitize and debug C11/C17/C23 and x86_64 Assembly (NASM/GAS) on Linux/Unix with `anvil-unix` (Clang/GCC, sanitizers, clang-tidy, valgrind, LLDB).
---

## MCP workflow (prefer over shell)

1. **Single file(s) & NASM**: `cc_build(files: ["main.c"], extra_args: ["-std=c17"])`
   (or `-std=c23`, `compiler: "clang" | "gcc"`, `sanitizers: ["address", "undefined"]`,
   or `.asm` NASM files). Adds `-Wall -Wextra -g` and fix-its automatically, writes
   `<stem>` alongside the source, and returns `output`. For multi-file projects,
   omit `files` to auto-detect CMake, Meson, or Makefile (`cmake-ninja-debug` skill).
2. **Lint / format**: `cc_lint_format(tool: "clang-format" | "clang-tidy", mode: "check" | "fix", files: [...])`.
   `clang-tidy` auto-detects `compile_commands.json` (`build/`, `build-san/`, `builddir/`)
   and uses Anvil's default checks when `.clang-tidy` is absent.
3. **Run / analyze / debug**: `run_program` supports `env`, `stdin`, and
   `runner: "direct" | "valgrind" | "strace"` (decoding POSIX crash signals,
   ASan/UBSan findings, Valgrind leaks/invalid accesses, and failed syscalls);
   `debug_run` supports `stdin`, `env`, `breakpoints`, `variables`, and reports
   `unresolved_breakpoints`.
4. **CLI fallback**: `clang -std=c17 -Wall -Wextra -Wpedantic -g main.c -o main`.

## Linux/Unix C conventions & linking

- **LP64 on x86_64 Linux**: `long` and pointers are 64-bit; `int` is 32-bit.
  Still prefer fixed-width `<stdint.h>` (`int64_t`, `size_t`, `uintptr_t`) for
  binary formats and FFI.
- **Standard libraries**: link math with `-lm`, threads with `-pthread`, and
  dynamic loader with `-ldl` when needed. Use `pkg-config` for third-party
  system libraries.
- **Fast linking**: pass `-fuse-ld=lld` or `-fuse-ld=mold` for large projects.

## Sanitizers & memory analysis

- Pass `sanitizers: ["address", "undefined"]` directly to `cc_build` / `cc_test`
  (CMake/Meson builds automatically use `build-san/` when `build_dir` is omitted).
- **Never** combine `-static` with `-fsanitize=address` (ASan requires dynamic
  linking on Linux; `cc_build` handles this automatically).
- For leak checking and uninitialized reads without recompiling:
  `run_program(program: "./main", runner: "valgrind")`.
- For failed syscalls (missing files, permissions, sockets):
  `run_program(program: "./main", runner: "strace")`.

## Assembly (NASM & GNU `as`)

- **NASM via MCP**: `cc_build(files: ["prog.asm"])` assembles ELF64 with DWARF
  debug info (`nasm -f elf64 -g -F dwarf`) and links standalone (`_start` via
  `ld`) or with C/libc (`main` via `clang -no-pie`).
- **GNU Assembler (`as` / Clang integrated assembler):**
  `clang -g -x assembler prog.s -o prog` (or `as -g prog.s -o prog.o`).
- **Inspection**: `objdump -d -M intel prog`, `readelf -a prog`, `nm prog`.
- **clangd**: `cc_build` emits `compile_commands.json` and refreshes `clangd`
  automatically on configure/reconfigure. For Makefile projects, use `bear -- make`
  or `compile_flags.txt` to feed flags to `clangd`.
