# Changelog

## 0.2.0

### Changed behaviour

- **Arguments are validated.** An unknown parameter, a wrong type or a value out of range is now an error that names the right parameter, and nothing runs. They used to be ignored: `lsp_rename` with `apply: "false"` wrote the files, and `run_program` with `cwd` ran somewhere else.
- `lsp_rename` accepts `dry_run: true` as another way to ask for a preview.
- **Long runs no longer block the server.** `tools/list`, guides and the doctor are answered at once. Read-only `lsp_*` calls wait at most one second for a build or run that was sent before them, and then say so in `stale_risk`. They still wait for renames, fixes and formatting.
- **Every response is limited** to 48 KB (192 KB with `verbose`). What was cut is listed in `response_truncated`.
- `anvil-unix agents setup` and `remove` leave an `anvil` MCP entry that belongs to another program alone; `--force` replaces or removes it.
- Managed skills with local edits are backed up before being replaced or removed, and the paths of all backups are printed.
- Tools that run project code or rewrite files are now annotated as destructive. Clients that approve tools by annotation may ask for confirmation more often.

### Added

- `ANVIL_UNTRUSTED=1` in the server's environment keeps rust-analyzer from running build scripts, proc-macros and `cargo check`.
- JSON-RPC batches, for clients that use protocol 2025-03-26.
- CI on Ubuntu 22.04 and 24.04. Release binaries are built there and need glibc 2.35 or newer (0.1.2 needed 2.39).

### Improved

- The tool list and the instructions sent to every agent session are about 30% smaller.
- Skills say when the shell is the better choice, no longer tell agents to delete `build/`, and explain the column units. The CMake template now applies its sanitizer option to every target.
