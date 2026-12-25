# Anvil Unix (`anvil-unix`)

An MCP server for Linux that gives AI coding agents structured access to the compilers, debuggers and language servers already installed on the machine. It covers C, C++, Rust and x86_64 assembly. It ships with a CLI that checks the toolchain and configures agents. Derived from [`anvil-win`](https://github.com/1155dosilicon/anvil-win).

## Install

Download the binary from the [latest release](https://github.com/1155dosilicon/anvil-unix/releases/latest) (x86_64, glibc 2.35 or newer: Ubuntu 22.04, Debian 12, Fedora 36 and later):

```bash
curl -fsSL https://github.com/1155dosilicon/anvil-unix/releases/latest/download/anvil-unix-linux-x86_64 -o anvil-unix
install -Dm755 anvil-unix ~/.local/bin/anvil-unix
```

Or build it with Rust 1.85 or newer:

```bash
cargo build --release --bin anvil-unix
install -Dm755 target/release/anvil-unix ~/.local/bin/anvil-unix
```

Then check the tools and configure your agents:

```bash
anvil-unix doctor --smoke-test   # which tools are installed, and do they work
anvil-unix agents detect
anvil-unix agents setup --yes    # registers the MCP server and installs the skills
```

`setup` supports Antigravity, Claude Code / Desktop, Codex and SiliconFlower. It backs up every configuration file, and every edited skill, before changing it. An `anvil` entry that belongs to another program is left alone unless you pass `--force`. `anvil-unix agents remove` undoes it. For any other client, use `anvil-unix agents print-config`.

## Tools

| Tool | What it does |
|---|---|
| `rust_cargo` | check, build, test, clippy, doc, fmt; errors with the compiler's fixes, test failures, executables |
| `cc_build`, `cc_test` | single files with Clang, GCC or NASM, or CMake, Meson and Make projects; sanitizers |
| `cc_lint_format` | clang-tidy and clang-format, check or fix |
| `run_program` | runs a program directly or under valgrind or strace; decodes crash signals and sanitizer reports |
| `debug_run` | runs a program under LLDB or GDB: stop reason, backtrace, variables |
| `lsp_*` (10 tools) | diagnostics, hover, definition, implementation, type definition, references, call hierarchy, symbols, rename and code actions through rust-analyzer and clangd |
| `anvil_doctor` | installed tools and agent configuration |
| `skill_list`, `skill_read` | the guides in `skills/` |

What to expect from the answers:

- **Cuts are reported.** Fields such as `*_omitted`, `truncated` and `response_truncated` say what is missing. No response exceeds 48 KB, or 192 KB with `verbose: true`.
- **Arguments are checked.** An unknown or mistyped parameter is an error and nothing runs.
- **Calls run in parallel when that is safe.** Builds, runs and edits go one at a time, in order. Reads run together and wait for earlier edits. They do not wait more than a second for an earlier build or run; the answer then carries `stale_risk`.
- **Columns** are 1-based, but language servers count UTF-16 units and compilers count bytes or characters. Pass `symbol` instead of `col`.

## Security

The server runs with your permissions and is not a sandbox. Building, testing and running execute the project's code. So do the Rust `lsp_*` tools, although they are annotated as read-only: rust-analyzer runs build scripts and proc-macros when it loads a project.

Set `ANVIL_UNTRUSTED=1` in the server's environment to stop rust-analyzer from running build scripts, proc-macros and `cargo check`. Macro-generated items and compiler errors are then missing from its answers. Use a container or a virtual machine for code you do not trust.

## Development

```text
crates/
├── anvil-core/    # tool discovery, process groups, doctor
├── anvil-agents/  # agent configuration and embedded skills
├── anvil-lsp/     # client for rust-analyzer and clangd
├── anvil-mcp/     # MCP server: protocol, tools, output parsers
└── anvil-cli/     # the anvil-unix binary
skills/            # guides embedded in the binary
```

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests that need a missing tool skip themselves; `.github/scripts/setup.sh` installs all of them on Ubuntu.

To release, set the version in `Cargo.toml`, add its section to `CHANGELOG.md` and push the tag `v<version>`. CI tests, builds on Ubuntu 22.04 and publishes the release.
