---
name: c-modern
title: Modern C (C11/C17/C23) & Assembly on Linux/Unix
description: Build, lint, sanitize and debug C11/C17/C23 and x86_64 Assembly (NASM/GAS) on Linux/Unix with `anvil-unix` (Clang/GCC, sanitizers, clang-tidy, valgrind, LLDB).
---

## MCP workflow (prefer over shell)

1. **Single file(s)**: `cc_build(files: ["main.c"], extra_args: ["-std=c17"])`
   (or `-std=c23`). Adds `-Wall -Wextra -g` and fix-its automatically, writes
   `<stem>` alongside the source, and returns `output`. For multi-file
   projects use CMake (`cmake-ninja-debug` skill).
2. **Lint / format**: `cc_lint_format(tool: "clang-format" | "clang-tidy", mode: "check" | "fix", files: [...])`.
   `clang-tidy` auto-detects `build/compile_commands.json` and uses Anvil's
   default checks when `.clang-tidy` is absent.
3. **Run / debug**: `run_program` (decodes POSIX crash signals like `SIGSEGV`,
   `SIGABRT`, `SIGFPE`, `SIGBUS` plus ASan/UBSan findings) and `debug_run`
   (LLDB backtrace, `variables`, `breakpoints`).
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

```bash
# via cc_build extra_args or CLI:
clang -std=c17 -g -O1 -fno-omit-frame-pointer -fsanitize=address,undefined main.c -o main
```

- **Never** combine `-static` with `-fsanitize=address` (ASan requires dynamic
  linking on Linux; `cc_build` handles this automatically).
- For leak checking and uninitialized reads without recompiling:
  `valgrind --leak-check=full --track-origins=yes ./main`.
- For syscall tracing (file opens, sockets, `errno`): `strace -f ./main`.

## Assembly (NASM & GNU `as`)

- **NASM (Intel syntax, ELF64):**
  ```bash
  nasm -f elf64 -g -F dwarf prog.asm -o prog.o
  ld prog.o -o prog          # standalone (_start)
  # or link with libc (main): clang -no-pie prog.o -o prog
  ```
- **GNU Assembler (`as` / Clang integrated assembler):**
  `clang -g -x assembler prog.s -o prog` (or `as -g prog.s -o prog.o`).
- **Inspection**: `objdump -d -M intel prog`, `readelf -a prog`, `nm prog`.
- **clangd**: requires `compile_commands.json` (`cc_build` CMake generates
  `build/compile_commands.json`; copy to root or add
  `CompileFlags: { CompilationDatabase: build }` in `.clangd`, or use
  `compile_flags.txt` for simple projects).
