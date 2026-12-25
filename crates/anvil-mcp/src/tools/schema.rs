//! Tool catalogue: names, schemas and annotations.

use super::*;

/// MCP tool annotations (spec 2025-03-26+): hints for clients deciding what needs confirmation.
pub(super) fn annotations(title: &str, read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "title": title,
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false
    })
}

pub(super) const VERBOSE_PROP: &str = "Full raw stdout/stderr.";

pub(super) fn env_prop() -> Value {
    json!({
        "type": "object",
        "additionalProperties": { "type": "string" },
        "description": "Extra env vars (e.g. RUST_BACKTRACE, ASAN_OPTIONS, LD_LIBRARY_PATH)."
    })
}

pub(super) fn position_props() -> Value {
    json!({
        "file": { "type": "string", "description": "Source file path." },
        "line": { "type": "integer", "minimum": 1, "description": "1-based line." },
        "col": { "type": "integer", "minimum": 1, "description": "1-based col (omit if `symbol` set)." },
        "symbol": { "type": "string", "description": "Identifier on `line` (alternative to `col`)." },
        "occurrence": { "type": "integer", "minimum": 1, "description": "1-based match index for `symbol` (1)." }
    })
}

pub(super) fn with_props(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

impl ToolRegistry {
    /// MCP `tools/list` schema definitions — concise and explicit so even small models pick accurately.
    pub fn list_tools(&self) -> Vec<Value> {
        vec![
            json!({
                "name": "anvil_doctor",
                "description": "Check Linux/Unix system toolchains (Clang, GCC, Rust, CMake, Ninja, Make, Meson, NASM, LLDB/GDB, Valgrind, strace, LSPs) and agents; optional smoke tests.",
                "annotations": annotations("Anvil Unix doctor", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "smoke_test": { "type": "boolean", "description": "Compile+run C/C++/Rust/NASM smoke tests." },
                        "verbose": { "type": "boolean", "description": "Full tool versions/paths and agent configs." }
                    }
                }
            }),
            json!({
                "name": "rust_cargo",
                "description": "Run system Cargo. Returns summary, diagnostics (errors first, notes/fixes), tests, output/executables; auto-retries --offline on network failure.",
                "annotations": annotations("Cargo", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["check", "build", "test", "clippy", "doc", "fmt_check", "fmt"],
                            "description": "Action (`doc` uses --no-deps; `fmt` writes)."
                        },
                        "workspace": { "type": "string", "description": "Dir with Cargo.toml." },
                        "release": { "type": "boolean", "description": "Pass --release." },
                        "package": { "type": "string", "description": "-p <package>." },
                        "test_filter": { "type": "string", "description": "Test filter (alias: `filter`)." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra args." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s (180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["action"]
                }
            }),
            json!({
                "name": "cc_build",
                "description": "Build C/C++/NASM: `files`/`file` for direct Clang/GCC/NASM build, or omit for CMake+Ninja, Meson, or Make (auto-detected; refreshes clangd when compile_commands.json updates).",
                "annotations": annotations("Build C/C++/NASM", false, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "Project root." },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Sources for direct Clang/GCC/NASM build." },
                        "file": { "type": "string", "description": "Single source (alias)." },
                        "output": { "type": "string", "description": "Output path (default `<stem>` alongside source)." },
                        "build_system": { "type": "string", "enum": ["auto", "cmake", "meson", "make"], "description": "Build system ('auto')." },
                        "compiler": { "type": "string", "enum": ["clang", "gcc"], "description": "Compiler preference (auto: clang)." },
                        "sanitizers": { "type": "array", "items": { "type": "string" }, "description": "Sanitizers (address, undefined, leak, thread, memory); defaults to build-san/." },
                        "build_dir": { "type": "string", "description": "Build dir ('build', or 'build-san' with sanitizers)." },
                        "build_type": { "type": "string", "description": "Build type (current one, else 'Debug')." },
                        "target": { "type": "string", "description": "Build target." },
                        "static_link": { "type": "boolean", "description": "Pass -static (ignored with sanitizers)." },
                        "reconfigure": { "type": "boolean", "description": "Force CMake/Meson reconfigure (false)." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra flags." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s (180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    }
                }
            }),
            json!({
                "name": "cc_test",
                "description": "Build and test C/C++ project (CMake/CTest, Meson test, or Make test/check). Returns tests and diagnostics.",
                "annotations": annotations("Test C/C++", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "Project root." },
                        "build_system": { "type": "string", "enum": ["auto", "cmake", "meson", "make"], "description": "Build system ('auto')." },
                        "compiler": { "type": "string", "enum": ["clang", "gcc"], "description": "Compiler preference." },
                        "sanitizers": { "type": "array", "items": { "type": "string" }, "description": "Sanitizers (address, undefined, leak, thread, memory)." },
                        "build_dir": { "type": "string", "description": "Build dir ('build', or 'build-san' with sanitizers)." },
                        "build_type": { "type": "string", "description": "Build type (current one, else 'Debug')." },
                        "filter": { "type": "string", "description": "Test filter regex/name (alias: `test_filter`)." },
                        "build": { "type": "boolean", "description": "Build first (true)." },
                        "static_link": { "type": "boolean", "description": "Same as cc_build." },
                        "reconfigure": { "type": "boolean", "description": "Force reconfigure (false)." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra flags." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s/step (180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    }
                }
            }),
            json!({
                "name": "cc_lint_format",
                "description": "Run clang-format or clang-tidy (check/fix). clang-tidy uses default checks without .clang-tidy and auto-finds compile_commands.json.",
                "annotations": annotations("clang-format / clang-tidy", false, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tool": { "type": "string", "enum": ["clang-format", "clang-tidy"], "description": "Tool." },
                        "mode": { "type": "string", "enum": ["check", "fix"], "description": "Mode ('check')." },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Source files." },
                        "file": { "type": "string", "description": "Single source (alias)." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "build_dir": { "type": "string", "description": "Dir with compile_commands.json." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra flags (e.g. -checks=..., -style=...)." },
                        "timeout_secs": { "type": "integer", "description": "Timeout s (120)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["tool"]
                }
            }),
            json!({
                "name": "run_program",
                "description": "Run a binary directly or under `valgrind` / `strace` with args/stdin/env/timeout. Decodes POSIX crash signals, ASan/UBSan, Valgrind leaks/errors, and failed syscalls.",
                "annotations": annotations("Run program", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Executable path." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "stdin": { "type": "string", "description": "Stdin text." },
                        "env": env_prop(),
                        "runner": { "type": "string", "enum": ["direct", "valgrind", "strace"], "description": "Runner ('direct')." },
                        "timeout_secs": { "type": "integer", "description": "Timeout s (30)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["program"]
                }
            }),
            json!({
                "name": "debug_run",
                "description": "Batch debug under LLDB/GDB (auto-prefers rust-lldb for Rust binaries). Supports stdin/env/breakpoints; returns stop_reason, backtrace, variables, and unresolved_breakpoints.",
                "annotations": annotations("Debug (LLDB/GDB)", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Executable path." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "stdin": { "type": "string", "description": "Stdin text redirected to target." },
                        "env": env_prop(),
                        "breakpoints": { "type": "array", "items": { "type": "string" }, "description": "`file:line` or function names." },
                        "commands": { "type": "array", "items": { "type": "string" }, "description": "Extra commands at stop." },
                        "debugger": { "type": "string", "enum": ["lldb", "gdb", "rust-lldb", "rust-gdb"], "description": "Auto: rust-lldb for Rust, else lldb/gdb." },
                        "timeout_secs": { "type": "integer", "description": "Timeout s (60)." },
                        "verbose": { "type": "boolean", "description": "Full transcript." }
                    },
                    "required": ["program"]
                }
            }),
            json!({
                "name": "lsp_diagnostics",
                "description": "1-based LSP diagnostics for a Rust/C/C++ file. Call again if `complete: false`.",
                "annotations": annotations("LSP diagnostics", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Source/header path." },
                        "wait_ms": { "type": "integer", "description": "Wait budget ms (15000 Rust, 8000 C/C++)." },
                        "limit": { "type": "integer", "minimum": 1, "description": "Max results, errors first (30, max 200)." },
                        "verbose": { "type": "boolean", "description": "Uncut messages, larger size cap." }
                    },
                    "required": ["file"]
                }
            }),
            json!({
                "name": "lsp_hover",
                "description": "Type signature/docs at 1-based (line, col or symbol); set `expand_macro: true` on a Rust macro call (not built-in derives) to expand it.",
                "annotations": annotations("LSP hover", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "expand_macro": { "type": "boolean", "description": "Expand Rust macro instead of hover (false)." },
                        "verbose": { "type": "boolean", "description": "Longer docs/expansion." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_definition",
                "description": "Go to definition at 1-based (line, col or symbol) with source snippets.",
                "annotations": annotations("LSP go to definition", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line"] }
            }),
            json!({
                "name": "lsp_implementation",
                "description": "Find concrete trait/virtual implementations at 1-based (line, col or symbol) with snippets.",
                "annotations": annotations("LSP implementations", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "limit": { "type": "integer", "minimum": 1, "description": "Max results (50, max 200)." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_type_definition",
                "description": "Go to the type definition of a variable/expression at 1-based (line, col or symbol) with snippets.",
                "annotations": annotations("LSP type definition", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line"] }
            }),
            json!({
                "name": "lsp_references",
                "description": "Find all references at 1-based (line, col or symbol) with source snippets.",
                "annotations": annotations("LSP references", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "include_declaration": { "type": "boolean", "description": "Include declaration (true)." },
                        "limit": { "type": "integer", "minimum": 1, "description": "Max results (50, max 200)." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_call_hierarchy",
                "description": "Incoming callers and/or outgoing callees at 1-based (line, col or symbol) with snippets (externals omitted unless `include_external: true`).",
                "annotations": annotations("LSP call hierarchy", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "direction": { "type": "string", "enum": ["incoming", "outgoing", "both"], "description": "Direction ('incoming')." },
                        "include_external": { "type": "boolean", "description": "Include stdlib/dep calls (false)." },
                        "verbose": { "type": "boolean", "description": "More callers and call sites." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_symbols",
                "description": "Document symbols (`file`, optionally filtered by `query`) or workspace search (`query`; project ranked first, externals omitted unless `include_external: true`).",
                "annotations": annotations("LSP symbols", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "File for document symbols." },
                        "query": { "type": "string", "description": "Workspace query, or filter when `file` is set." },
                        "workspace": { "type": "string", "description": "Workspace dir." },
                        "language": { "type": "string", "enum": ["rust", "c", "cpp"], "description": "Language hint." },
                        "include_external": { "type": "boolean", "description": "Include external headers/deps (false)." },
                        "limit": { "type": "integer", "minimum": 1, "description": "Max results (50, max 200)." }
                    }
                }
            }),
            json!({
                "name": "lsp_rename",
                "description": "Semantic rename at 1-based (line, col or symbol) across project (apply=false previews). Refuses edits outside project or while indexing.",
                "annotations": annotations("LSP rename", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "new_name": { "type": "string", "description": "New identifier." },
                        "apply": { "type": "boolean", "description": "Write edits (true); false previews." },
                        "verbose": { "type": "boolean", "description": "Include individual edits after apply (false)." }
                    })),
                    "required": ["file", "line", "new_name"]
                }
            }),
            json!({
                "name": "lsp_code_actions",
                "description": "List quick fixes/refactorings at 1-based (line, col or symbol) / range; pass `action_index` or `title` to apply.",
                "annotations": annotations("LSP code actions", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "end_line": { "type": "integer", "minimum": 1, "description": "1-based end line." },
                        "end_col": { "type": "integer", "minimum": 1, "description": "1-based end col (exclusive)." },
                        "action_index": { "type": "integer", "minimum": 0, "description": "0-based action index to apply (alias: `apply`)." },
                        "title": { "type": "string", "description": "Action title (exact or substring)." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "skill_list",
                "description": "List built-in Anvil coding guides.",
                "annotations": annotations("List skills", true, false, true),
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "skill_read",
                "description": "Read a built-in Anvil coding guide by name.",
                "annotations": annotations("Read skill", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Guide name (e.g. 'rust-systems', 'c-modern')." }
                    },
                    "required": ["name"]
                }
            }),
        ]
    }
}
