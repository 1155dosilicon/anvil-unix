---
name: c-modern
title: Modern C (C11/C17/C23) & Assembly on Linux/Unix
description: Build, lint, sanitize and debug C11/C17/C23 and x86_64 Assembly (NASM/GAS) on Linux/Unix with `anvil-unix` (Clang/GCC, sanitizers, clang-tidy, valgrind, LLDB).
---

## Workflow

1. **Build files directly**: `cc_build(files: ["main.c"], extra_args: ["-std=c17"])`.
   Adds `-Wall -Wextra -g`, writes the program next to the source (`main`) and
   returns its path in `output`. It refuses to replace an existing file that is
   not an ELF binary; pass `output` to choose another path. For a CMake, Meson or
   Make project, omit `files` (see `cmake-ninja-debug`).
2. **Check memory and undefined behaviour**: build with
   `sanitizers: ["address", "undefined"]` and run the result with `run_program`,
   which reports the first finding and its source line.
3. **Lint / format**: `cc_lint_format(tool: "clang-tidy", files: ["main.c"])` or
   `tool: "clang-format"`; `mode: "fix"` rewrites the files. clang-tidy finds
   `compile_commands.json` in `build/`, `build-san/` or `builddir/`, and uses a
   default set of checks when there is no `.clang-tidy`.
4. **Crash or hang**: `debug_run(program: "./main")` returns the stop reason, the
   backtrace and the variables.

By hand: `clang -std=c17 -Wall -Wextra -Wpedantic -g main.c -o main`.

## Conventions & linking

- On x86_64 Linux `long` and pointers are 64-bit and `int` is 32-bit. Use
  `<stdint.h>` types for binary formats and FFI, `size_t` for sizes.
- Link math with `-lm` and threads with `-pthread`. Get flags of third-party
  libraries from `pkg-config --cflags --libs <lib>`.
- `-fuse-ld=mold` or `-fuse-ld=lld` speeds up linking large projects.

## Memory analysis

- AddressSanitizer needs a dynamic executable: do not combine it with `-static`.
  `address` cannot be combined with `thread` or `memory` either.
- Without recompiling: `run_program(program: "./main", runner: "valgrind")`
  finds leaks, invalid accesses and uninitialised reads. Do not run a sanitized
  binary under valgrind.
- `run_program(program: "./main", runner: "strace")` lists failed syscalls
  (missing files, permissions, sockets).

## Assembly (NASM & GNU `as`)

- `cc_build(files: ["prog.asm"])` assembles with `nasm -f elf64 -g -F dwarf` and
  links with `ld` when the program defines `_start`, or with libc when it
  defines `main`.
- GNU syntax: `clang -g prog.s -o prog` (add `-nostdlib` when it defines `_start`).
- Inspect: `objdump -d -M intel prog`, `readelf -a prog`, `nm prog`.

## clangd

clangd needs the compile flags of the project: CMake and Meson builds through
`cc_build` write `compile_commands.json`. For a Makefile project run
`bear -- make`, or list the flags in `compile_flags.txt`, one per line.
