# Changelog

## 0.2.1

### C++ rename

- Renaming a class or function behind `using ns::Name;` is complete in projects of any size. When a call runs out of time nothing is written; call again and it continues.
- A rename that cannot be done by changing names alone, such as one overload behind a shared `using`, is refused with the place that prevents it.
- Uses that clangd cannot resolve, in code that does not compile, are reported with `complete: false`.
- clangd uses less memory after a large rename and leaves no `preamble-*.pch` files behind.

### Tests

- `cargo test` with `-v` names the test binaries that crash or exit early. Targets with `harness = false` that fail, and crashes before a hang, are always named.
- `meson test` with `-q` reports the real totals.
- `make test` says so when no sub-make had anything to do, also with `-s`, `.SILENT:` and wrapped calls.

### Debugging

- GDB passes `env` values with leading or trailing blanks unchanged. LLDB accepts `stdin` with any temporary directory.

## 0.2.0

This release fixes the findings of a full functional audit. The main theme: an answer never claims success, completeness or a total that is not true.

### Changed behaviour

- **Arguments are validated.** An unknown parameter, a wrong type or a value out of range is an error that names the right parameter, and nothing runs. They used to be ignored: `lsp_rename` with `apply: "false"` wrote the files.
- **A test run in which no test ran is a failure**, with the reason and the tests available. A crate without tests still succeeds, with a warning.
- **`cc_build` on a project builds what the project defines.** It no longer adds `-Wall -Wextra` or `CMAKE_POLICY_VERSION_MINIMUM`. Old projects may need `-DCMAKE_POLICY_VERSION_MINIMUM=3.5` in `extra_args`.
- Direct builds refuse to overwrite a file that is not a compiled binary, such as a `run` script next to `run.c`.
- `rust_cargo test` runs every target (`--no-fail-fast`), so the counts cover the whole run.
- `cc_test` passes `extra_args` to the test runner; `-D...` and `--preset` still go to the configure step.
- Without `build_type`, a new Meson build uses the project's own default. In direct builds `build_type` sets the optimization level.
- `run_program` and `debug_run` look up a bare program name on `PATH` before the working directory; use `./name` for a local file.
- Processes a command leaves in the background are killed and listed in `warnings`. A shared `sccache` server is left running.
- `agents setup` and `remove` leave an `anvil` MCP entry of another program alone (`--force` overrides), and back up managed skills that were edited.
- Tools that run project code are annotated as destructive, so some clients may ask for confirmation more often.

### Fixed: rename and navigation

- `lsp_rename` wrote to wrong positions when a file had changed on disk since it was last read. All queries now follow edits made by other tools, and a rename is refused unless every edited range still holds the old name.
- `lsp_rename` writes all files or none, and edits a file reached through symbolic links only once.
- Without `compile_commands.json`, a C/C++ rename that may miss other files is not written. Remaining uses, such as macro bodies, are listed in `leftovers`.
- C++ uses behind a `using ns::Name;` declaration are renamed too (up to 40 files; past that, `complete: false` lists the rest), and Rust modules with a `#[path]` attribute keep their file.
- `lsp_diagnostics` says `complete: false`, with the reason, when `cargo check` could not run, the file is outside any package, or Clang stopped at its error limit. C/C++ results are refreshed when only a header changed.
- Parallel calls start one language server per project, and at most three idle servers are kept.

### Fixed: builds and tests

- Error, warning and failure counts are the real totals; `errors_omitted`, `warnings_omitted` and `failures_omitted` say what was left out.
- Tests that crash or hang are named. UBSan findings fail the test in `cc_test`.
- `cc_build` keeps the flags, generator and sanitizers configured in an existing CMake build directory. Meson directories are reconfigured when `sanitizers`, `build_type` or `compiler` change, also with older Meson versions.
- Template errors carry `user_location`, the project line that caused them. C and C++ files in one call are each handled as their own language.
- Long test logs keep the lines that show the cause, and `RUST_BACKTRACE=1` returns a short `backtrace`.

### Fixed: running and debugging

- Nothing started by a call outlives it: not after a timeout, a cancellation or the end of the server, SIGKILL included.
- `debug_run` limits the backtrace (a runaway recursion returned over 6 MB), returns the stack of a program that hangs, and reports Rust panics.
- `debug_run` passes `args` unchanged: GDB dropped them when `stdin` was set, and LLDB evaluated backticks.
- Long output keeps its beginning and its end; binary output is described instead of dumped.
- strace reports keep the last failed calls, where the cause usually is, and skip the library probes of older glibc.
- Valgrind runs keep the program's exit code, follow forked children and leave no core dump.

### Fixed: server

- Long runs no longer block `tools/list`, guides, the doctor or read-only `lsp_*` calls (`stale_risk` marks an answer given before an earlier build ended).
- Every response is limited to 48 KB (192 KB with `verbose`); cuts are listed in `response_truncated`.
- The tool list and the instructions sent to every agent session are about 30% smaller.

### Added

- `lsp_rename` accepts `dry_run: true`. `lsp_diagnostics` has `limit` and `verbose`; `lsp_call_hierarchy` has `verbose`.
- `ANVIL_UNTRUSTED=1` keeps rust-analyzer from running build scripts, proc-macros and `cargo check`.
- JSON-RPC batches, for clients that use protocol 2025-03-26.
- CI on Ubuntu 22.04 and 24.04. Release binaries need glibc 2.35 or newer (0.1.2 needed 2.39).
