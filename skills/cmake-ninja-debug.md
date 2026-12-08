---
name: cmake-ninja-debug
title: CMake + Ninja Builds and LLDB/GDB Debugging on Linux/Unix
description: CMakeLists.txt setup for Linux/Unix with `anvil-unix` (Ninja, compile_commands.json, CTest, sanitizers) and batch LLDB debugging via MCP or CLI.
---

## MCP workflow (prefer over shell)

1. **Build**: `cc_build(workspace: ".")` auto-detects **CMake+Ninja**, **Meson**,
   or **Makefile** (override via `build_system`). Supports `compiler: "clang" | "gcc"`,
   `sanitizers: ["address", "undefined"]` (auto-routes CMake/Meson to `build-san/`),
   and `env`. Emits `compile_commands.json`, refreshes `clangd` automatically on
   configure, skips unchanged configures, and returns `output`/`executables`.
2. **Test**: `cc_test(workspace: ".")` builds then runs `ctest --output-on-failure`,
   `meson test --print-errorlogs`, or `make test`/`check`.
3. **Debug & analyze**:
   - `debug_run(program: "...", stdin: "...", env: {...}, breakpoints: ["file.cpp:42"], commands: ["frame select 1", "p expr"])`
     returns structured `stop_reason`, `backtrace`, `variables`, and `unresolved_breakpoints`.
   - `run_program(program: "...", runner: "valgrind" | "strace")` summarizes memory
     errors/leaks or failed syscalls without flooding context.

## Minimal CMakeLists.txt template

`anvil-unix` sets `CMAKE_POLICY_VERSION_MINIMUM=3.5` for legacy projects under
CMake 4, but new projects should declare `3.20+`:

```cmake
cmake_minimum_required(VERSION 3.20)
project(myapp VERSION 0.1.0 LANGUAGES CXX)   # or C / C CXX
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

option(ENABLE_SANITIZERS "Build with ASan + UBSan" OFF)
add_library(core src/core.cpp)
target_include_directories(core PUBLIC include)
target_compile_options(core PRIVATE -Wall -Wextra -Wpedantic)

add_executable(myapp src/main.cpp)
target_link_libraries(myapp PRIVATE core)

if(ENABLE_SANITIZERS)
  add_compile_options(-fsanitize=address,undefined -fno-omit-frame-pointer)
  add_link_options(-fsanitize=address,undefined)
endif()

include(CTest)
if(BUILD_TESTING)
  add_executable(core_tests tests/core_tests.cpp)
  target_link_libraries(core_tests PRIVATE core)
  add_test(NAME core_tests COMMAND core_tests)
endif()
```

- Use `target_*` commands (never global `include_directories`), list sources
  explicitly (no `file(GLOB)`).
- Delete `build/` if you switch compilers (`-DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++`) or need a clean cache.

## `clangd` setup

`cc_build` writes `build/compile_commands.json`. Copy or symlink it to the repo
root, or add `.clangd`:

```yaml
CompileFlags:
  CompilationDatabase: build
```

## CLI fallbacks

```bash
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug -DCMAKE_EXPORT_COMPILE_COMMANDS=ON
cmake --build build
ctest --test-dir build --output-on-failure
lldb -b -o run -k bt -k "fr v" -k quit -- build/myapp arg1
gdb -batch -ex run -ex bt -ex "info locals" --args build/myapp arg1
```

## Common Linux/Unix debugging tips

- **Signal crashes (`SIGSEGV`, `SIGABRT`, `SIGFPE`, `SIGBUS`)**: `run_program`
  reports the decoded signal in `crash`; follow up with `debug_run` on a
  `Debug` or `RelWithDebInfo` build to inspect the backtrace and local variables.
- **Missing shared libraries (`error while loading shared libraries`)**: inspect
  dependencies with `ldd build/myapp` or set `RPATH` in CMake.
- **No source lines in crash/backtrace**: ensure `-g` (`Debug` or
  `RelWithDebInfo` build type) is enabled.
