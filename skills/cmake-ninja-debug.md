---
name: cmake-ninja-debug
title: CMake + Ninja Builds and LLDB/GDB Debugging on Linux/Unix
description: CMakeLists.txt setup for Linux/Unix with `anvil-unix` (Ninja, compile_commands.json, CTest, sanitizers) and batch LLDB debugging via MCP or CLI.
---

## Workflow

1. **Build**: `cc_build()` detects CMake (with Ninja), Meson or Make in the
   workspace and returns errors and the built `executables`. An existing build
   directory keeps its compiler, options and build type unless you ask for others.
2. **Test**: `cc_test()` builds, then runs `ctest`, `meson test` or `make test`/`check`;
   `filter` selects tests by name. No tests run is a failure: check `add_test`
   and `enable_testing()`.
3. **Sanitize**: add `sanitizers: ["address", "undefined"]` to either. The project
   builds in `build-san/` and `CMakeLists.txt` stays as it is.
4. **Debug**: see below.

`cc_build` configures old projects with `CMAKE_POLICY_VERSION_MINIMUM=3.5` so that
CMake 4 accepts them. A plain `cmake` in your terminal may still refuse them: raise
`cmake_minimum_required` to fix it for good.

## Minimal CMakeLists.txt

```cmake
cmake_minimum_required(VERSION 3.20)
project(myapp VERSION 0.1.0 LANGUAGES CXX)   # or C / C CXX
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

# Before the first target: add_compile_options only affects targets created after it.
option(ENABLE_SANITIZERS "Build with ASan + UBSan" OFF)
if(ENABLE_SANITIZERS)
  add_compile_options(-fsanitize=address,undefined -fno-omit-frame-pointer)
  add_link_options(-fsanitize=address,undefined)
endif()

add_library(core src/core.cpp)
target_include_directories(core PUBLIC include)
target_compile_options(core PRIVATE -Wall -Wextra -Wpedantic)

add_executable(myapp src/main.cpp)
target_link_libraries(myapp PRIVATE core)

include(CTest)
if(BUILD_TESTING)
  add_executable(core_tests tests/core_tests.cpp)
  target_link_libraries(core_tests PRIVATE core)
  add_test(NAME core_tests COMMAND core_tests)
endif()
```

- `ENABLE_SANITIZERS` is for builds outside Anvil (CI, terminal); `cc_build` needs
  only `sanitizers`.
- Use `target_*` commands instead of global ones and list sources explicitly
  (no `file(GLOB)`).
- To switch compilers pass `compiler: "gcc"` or `"clang"`. You do not need to delete
  `build/`.

## clangd

CMake writes `build/compile_commands.json`, which clangd finds by itself. For another
directory add `.clangd` at the root:

```yaml
CompileFlags:
  CompilationDatabase: out/debug
```

## Debugging

- `debug_run(program: "build/myapp", args: ["x"], breakpoints: ["core.cpp:42"], commands: ["p total"])`
  returns the stop reason, a bounded backtrace and the variables. `commands` run at
  the stop. A breakpoint that never resolved is in `unresolved_breakpoints`.
- On a hang, `debug_run` with a short `timeout_secs` shows where the program was.
- No source lines in the backtrace: build with `build_type: "Debug"` or
  `"RelWithDebInfo"`.
- `error while loading shared libraries`: `ldd build/myapp` shows which one is missing.

By hand:

```bash
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug -DCMAKE_EXPORT_COMPILE_COMMANDS=ON
cmake --build build
ctest --test-dir build --output-on-failure
lldb -b -o run -k bt -k "frame variable" -k quit -- build/myapp arg1
gdb -batch -ex run -ex bt -ex "info locals" --args build/myapp arg1
```
