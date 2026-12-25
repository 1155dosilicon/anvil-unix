//! MCP tool catalogue and execution dispatcher.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anvil_agents::{detect_all, skills as agent_skills, AgentContext};
use anvil_core::doctor::run_system_doctor;
use anvil_core::{AnvilLayout, EnvMode};
use anvil_lsp::{
    attach_location_snippets, clean_posix_path, resolve_symbol_column, CallDirection, CallHierarchyEntry, LanguageKind,
    LocationItem, LspPool, SymbolItem,
};
use serde_json::{json, Value};

use crate::toolchain::{
    configured_cmake_build_type, run_cargo, run_cc_build, run_cc_lint_format, run_cc_test, run_debug, run_program,
    CallContext, CargoRequest, CcBuildRequest, CcLintFormatRequest, CcTestRequest, DebugRequest, ProgramRequest,
};

/// Default location results kept for `lsp_references` and `lsp_implementation`.
const DEFAULT_REFS_LIMIT: usize = 50;
/// Default workspace symbol search results kept (ranked best first).
const DEFAULT_WORKSPACE_SYMBOLS_LIMIT: usize = 50;
/// Default document symbol results kept.
const DEFAULT_DOC_SYMBOLS_LIMIT: usize = 50;
/// Hard ceiling for user-supplied `limit` parameters on list-returning LSP tools.
const MAX_LIST_LIMIT: usize = 200;
/// Maximum characters kept for a single symbol's `detail` signature in document symbols.
const MAX_SYMBOL_DETAIL_CHARS: usize = 100;
/// Default byte cap on `rust-analyzer/expandMacro` output (full output with `verbose: true`).
const MAX_MACRO_EXPANSION_BYTES: usize = 16_000;

/// Serialize a [`LocationItem`] compactly: omit `end_line`/`end_col` on single-line spans
/// and optionally omit `file` when it duplicates the enclosing parent's file.
fn compact_location(loc: &LocationItem, omit_file: Option<&Path>) -> Value {
    let mut obj = serde_json::Map::new();
    let same_file = omit_file.is_some_and(|parent| path_key(parent) == path_key(&loc.file));
    if !same_file {
        obj.insert("file".into(), json!(loc.file));
    }
    obj.insert("line".into(), json!(loc.line));
    obj.insert("col".into(), json!(loc.col));
    if loc.end_line != loc.line {
        obj.insert("end_line".into(), json!(loc.end_line));
        obj.insert("end_col".into(), json!(loc.end_col));
    }
    if let Some(snip) = &loc.snippet {
        obj.insert("snippet".into(), json!(snip));
    }
    Value::Object(obj)
}

fn compact_locations(locations: &[LocationItem]) -> Vec<Value> {
    locations.iter().map(|l| compact_location(l, None)).collect()
}

fn compact_call_hierarchy_entry(entry: &CallHierarchyEntry, enclosing_file: &Path) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("item".into(), json!(entry.item));
    if !entry.call_sites.is_empty() {
        let sites: Vec<Value> = entry
            .call_sites
            .iter()
            .map(|s| compact_location(s, Some(enclosing_file)))
            .collect();
        obj.insert("call_sites".into(), Value::Array(sites));
    }
    Value::Object(obj)
}

fn compact_doc_symbol(sym: &mut SymbolItem) {
    // Top-level payload already reports `file` for document symbols.
    sym.file = None;
    if let Some(detail) = &mut sym.detail {
        let collapsed = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.chars().count() <= MAX_SYMBOL_DETAIL_CHARS {
            *detail = collapsed;
        } else {
            let head: String = collapsed.chars().take(MAX_SYMBOL_DETAIL_CHARS - 1).collect();
            *detail = format!("{head}…");
        }
    }
}

/// Filter and rank document symbols against a user `query` (exact > prefix > substring on name/container).
fn filter_doc_symbols(symbols: Vec<SymbolItem>, query: &str) -> Vec<SymbolItem> {
    let q = query.trim().trim_matches(|c| c == '#' || c == '*').to_lowercase();
    if q.is_empty() {
        return symbols;
    }
    let mut matched: Vec<(u8, SymbolItem)> = symbols
        .into_iter()
        .filter_map(|s| {
            let n = s.name.to_lowercase();
            let c = s.container.as_deref().unwrap_or("").to_lowercase();
            let rank = if n == q {
                0
            } else if n.starts_with(&q) {
                1
            } else if n.contains(&q) {
                2
            } else if c.contains(&q) {
                3
            } else {
                return None;
            };
            Some((rank, s))
        })
        .collect();
    matched.sort_by_key(|(rank, _)| *rank);
    matched.into_iter().map(|(_, s)| s).collect()
}

struct RankedSymbols {
    symbols: Vec<anvil_lsp::SymbolItem>,
    /// Matches outside the workspace that were left out.
    external_omitted: usize,
}

/// Normalized POSIX path key for prefix comparisons.
fn path_key(p: &Path) -> String {
    let s = p.display().to_string();
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() && s.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Order workspace symbol matches: symbols defined inside `workspace` first, then by
/// how well the name matches (`exact` > prefix > substring > fuzzy). Matches outside
/// the workspace (system headers, dependencies) are dropped when the workspace has
/// matches of its own, unless `include_external`.
fn rank_workspace_symbols(
    symbols: Vec<anvil_lsp::SymbolItem>,
    query: &str,
    workspace: &Path,
    include_external: bool,
) -> RankedSymbols {
    let mut prefixes = Vec::new();
    let mut push_prefix = |p: &Path| {
        let mut s = path_key(p);
        if !s.ends_with('/') {
            s.push('/');
        }
        if !prefixes.contains(&s) {
            prefixes.push(s);
        }
    };
    push_prefix(&clean_posix_path(workspace));
    if let Ok(canon) = std::fs::canonicalize(workspace) {
        push_prefix(&canon);
    }
    // Strip rust-analyzer workspace-symbol modifiers (`#` for all symbols, `*` for deps)
    // so ranking still prefers exact/prefix/substring matches on the actual identifier.
    let q = query.trim().trim_matches(|c| c == '#' || c == '*').to_lowercase();
    let in_ws = |s: &anvil_lsp::SymbolItem| {
        s.file.as_deref().is_some_and(|f| {
            let fk = path_key(f);
            prefixes.iter().any(|ws| fk.starts_with(ws))
        })
    };
    let name_rank = |s: &anvil_lsp::SymbolItem| {
        let n = s.name.to_lowercase();
        if q.is_empty() || n == q {
            0
        } else if n.starts_with(&q) {
            1
        } else if n.contains(&q) {
            2
        } else {
            3
        }
    };
    let mut keyed: Vec<(bool, u8, anvil_lsp::SymbolItem)> =
        symbols.into_iter().map(|s| (!in_ws(&s), name_rank(&s), s)).collect();
    keyed.sort_by_key(|(external, rank, _)| (*external, *rank));
    let has_internal = keyed.iter().any(|(external, _, _)| !external);
    let mut external_omitted = 0;
    if has_internal && !include_external {
        let before = keyed.len();
        keyed.retain(|(external, _, _)| !external);
        external_omitted = before - keyed.len();
    }
    RankedSymbols {
        symbols: keyed.into_iter().map(|(_, _, s)| s).collect(),
        external_omitted,
    }
}

pub struct ToolCallOutcome {
    pub payload: Value,
    pub is_error: bool,
}

impl ToolCallOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            payload,
            is_error: false,
        }
    }

    pub(crate) fn err(message: impl Into<String>) -> Self {
        Self {
            payload: json!({ "ok": false, "error": message.into() }),
            is_error: true,
        }
    }

    fn report<T: serde::Serialize>(ok: bool, report: &T) -> Self {
        Self {
            is_error: !ok,
            payload: serde_json::to_value(report).expect("report serializes"),
        }
    }
}

/// Holds Anvil Unix layout, workspace default, and the live LSP pool shared across MCP calls.
pub struct ToolRegistry {
    layout: AnvilLayout,
    exe_path: PathBuf,
    default_workspace: PathBuf,
    env_mode: EnvMode,
    lsp: LspPool,
}

/// MCP tool annotations (spec 2025-03-26+): hints for clients deciding what needs confirmation.
fn annotations(title: &str, read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "title": title,
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false
    })
}

const VERBOSE_PROP: &str = "Full raw stdout/stderr.";

fn env_prop() -> Value {
    json!({
        "type": "object",
        "additionalProperties": { "type": "string" },
        "description": "Extra env vars (e.g. RUST_BACKTRACE, ASAN_OPTIONS, LD_LIBRARY_PATH)."
    })
}

fn position_props() -> Value {
    json!({
        "file": { "type": "string", "description": "Source file path." },
        "line": { "type": "integer", "minimum": 1, "description": "1-based line." },
        "col": { "type": "integer", "minimum": 1, "description": "1-based col (omit if `symbol` set)." },
        "symbol": { "type": "string", "description": "Identifier on `line` (alternative to `col`)." },
        "occurrence": { "type": "integer", "minimum": 1, "description": "1-based match index for `symbol` (1)." }
    })
}

fn with_props(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

impl ToolRegistry {
    pub fn new(layout: AnvilLayout, exe_path: PathBuf, default_workspace: PathBuf, env_mode: EnvMode) -> Self {
        let lsp = LspPool::new(Some(default_workspace.clone()));
        Self {
            layout,
            exe_path,
            default_workspace,
            env_mode,
            lsp,
        }
    }

    pub fn shutdown(&self) {
        self.lsp.shutdown_all();
    }

    /// Evict language servers idle past the pool's timeout. Called periodically
    /// by the stdio loop so idle servers exit even when no new LSP request
    /// arrives (the pool's own eviction only runs on the next request).
    pub fn evict_idle_lsp(&self) {
        self.lsp.evict_stale();
    }

    /// True when this tool call is pure read-only and safe to execute concurrently
    /// with other read-only calls on the MCP transport.
    pub fn is_concurrent_read_only(&self, name: &str, args: &Value) -> bool {
        match name {
            "anvil_doctor"
            | "lsp_diagnostics"
            | "lsp_hover"
            | "lsp_definition"
            | "lsp_implementation"
            | "lsp_type_definition"
            | "lsp_references"
            | "lsp_symbols"
            | "lsp_call_hierarchy"
            | "skill_list"
            | "skill_read" => true,
            "lsp_rename" => bool_arg(args, "apply") == Some(false),
            "lsp_code_actions" => {
                args.get("action_index").is_none_or(Value::is_null)
                    && args.get("apply").is_none_or(Value::is_null)
                    && str_arg(args, "title").is_none()
            }
            _ => false,
        }
    }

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
                        "wait_ms": { "type": "integer", "description": "Wait budget ms (15000 Rust, 8000 C/C++)." }
                    },
                    "required": ["file"]
                }
            }),
            json!({
                "name": "lsp_hover",
                "description": "Type signature/docs at 1-based (line, col or symbol); set `expand_macro: true` on a Rust macro/derive to expand via rust-analyzer.",
                "annotations": annotations("LSP hover", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "expand_macro": { "type": "boolean", "description": "Expand Rust macro instead of hover (false)." },
                        "verbose": { "type": "boolean", "description": "Full macro expansion." }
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
                        "include_external": { "type": "boolean", "description": "Include stdlib/dep calls (false)." }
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

    /// Execute a tool without cancellation or progress reporting.
    pub fn call_tool(&self, name: &str, args: &Value) -> ToolCallOutcome {
        self.call_tool_with(name, args, &CallContext::default())
    }

    /// Execute a tool; `ctx` carries cancellation and progress from the MCP request.
    pub fn call_tool_with(&self, name: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let mut ctx = ctx.clone();
        ctx.verbose = bool_arg(args, "verbose").unwrap_or(false);
        let ctx = &ctx;
        match name {
            "anvil_doctor" => self.call_doctor(args, ctx),
            "rust_cargo" => self.call_rust_cargo(args, ctx),
            "cc_build" => self.call_cc_build(args, ctx),
            "cc_test" => self.call_cc_test(args, ctx),
            "cc_lint_format" => self.call_cc_lint_format(args, ctx),
            "run_program" => self.call_run_program(args, ctx),
            "debug_run" => self.call_debug_run(args, ctx),
            "lsp_diagnostics" => self.call_lsp_diagnostics(args, ctx),
            "lsp_hover" => self.call_lsp_hover(args, ctx),
            "lsp_definition" => self.call_lsp_definition(args, ctx),
            "lsp_implementation" => self.call_lsp_implementation(args, ctx),
            "lsp_type_definition" => self.call_lsp_type_definition(args, ctx),
            "lsp_references" => self.call_lsp_references(args, ctx),
            "lsp_call_hierarchy" => self.call_lsp_call_hierarchy(args, ctx),
            "lsp_symbols" => self.call_lsp_symbols(args, ctx),
            "lsp_rename" => self.call_lsp_rename(args, ctx),
            "lsp_code_actions" => self.call_lsp_code_actions(args, ctx),
            "skill_list" => self.call_skill_list(),
            "skill_read" => self.call_skill_read(args),
            other => ToolCallOutcome::err(format!("unknown tool '{other}' (call tools/list to see valid tools)")),
        }
    }

    fn absolute(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        let raw = if p.is_absolute() {
            p
        } else {
            self.default_workspace.join(p)
        };
        clean_posix_path(&raw)
    }

    fn resolve_workspace(&self, args: &Value) -> PathBuf {
        match str_arg(args, "workspace") {
            Some(w) => self.absolute(w),
            None => self.default_workspace.clone(),
        }
    }

    /// Explicit `workspace`, else the directory of an absolute `anchor` path, else the default.
    fn workspace_near(&self, args: &Value, anchor: Option<&Path>) -> PathBuf {
        if str_arg(args, "workspace").is_some() {
            return self.resolve_workspace(args);
        }
        anchor
            .filter(|p| p.is_absolute())
            .and_then(Path::parent)
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.default_workspace.clone())
    }

    fn call_doctor(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let smoke_test = bool_arg(args, "smoke_test").unwrap_or(false);
        let sys = run_system_doctor(smoke_test);
        let agents_list = AgentContext::new(&self.env_mode, self.layout.clone(), self.exe_path.clone())
            .map(|actx| detect_all(&actx))
            .unwrap_or_default();
        let detected: Vec<String> = agents_list
            .iter()
            .filter(|a| a.detected)
            .map(|a| a.id.to_string())
            .collect();
        let configured: Vec<String> = agents_list
            .iter()
            .filter(|a| a.configured)
            .map(|a| a.id.to_string())
            .collect();
        let report = json!({
            "ok": sys.ok,
            "anvil_version": anvil_core::ANVIL_VERSION,
            "platform": sys.platform,
            "tools": sys.tools,
            "missing_required": sys.missing_required,
            "missing_optional": sys.missing_optional,
            "smoke_tests": sys.smoke_tests,
            "agents": {
                "detected": detected,
                "configured": configured,
                "details": agents_list,
            },
        });
        ToolCallOutcome::ok(if ctx.verbose { report } else { compact_doctor(&report) })
    }

    fn call_rust_cargo(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(action) = str_arg(args, "action") else {
            return ToolCallOutcome::err("missing required parameter `action`");
        };
        let extra_args = match string_vec_checked(args, "extra_args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = CargoRequest {
            action: action.to_string(),
            workspace: self.resolve_workspace(args),
            release: bool_arg(args, "release").unwrap_or(false),
            package: str_arg(args, "package").map(str::to_string),
            test_filter: str_arg(args, "test_filter")
                .or_else(|| str_arg(args, "filter"))
                .map(str::to_string),
            extra_args,
            env,
            timeout: timeout_arg(args, 180),
        };
        match run_cargo(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn cc_build_request(&self, args: &Value, files: Vec<PathBuf>) -> Result<CcBuildRequest, String> {
        let explicit_dir = str_arg(args, "build_dir");
        let mut req = CcBuildRequest {
            workspace: self.workspace_near(args, files.first().map(PathBuf::as_path)),
            files,
            output: str_arg(args, "output").map(PathBuf::from),
            build_dir: explicit_dir.unwrap_or("build").to_string(),
            build_dir_explicit: explicit_dir.is_some(),
            build_type: str_arg(args, "build_type").unwrap_or("Debug").to_string(),
            target: str_arg(args, "target").map(str::to_string),
            compiler: str_arg(args, "compiler").map(str::to_string),
            sanitizers: string_vec_checked(args, "sanitizers")?,
            build_system: str_arg(args, "build_system").map(str::to_string),
            static_link: bool_arg(args, "static_link"),
            reconfigure: bool_arg(args, "reconfigure").unwrap_or(false),
            extra_args: string_vec_checked(args, "extra_args")?,
            env: env_map_checked(args, "env")?,
            timeout: timeout_arg(args, 180),
        };
        if str_arg(args, "build_type").is_none() {
            if let Some(current) = configured_cmake_build_type(&req) {
                req.build_type = current;
            }
        }
        Ok(req)
    }

    fn call_cc_build(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let raw_files = match string_vec_checked(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let mut files: Vec<PathBuf> = raw_files.iter().map(|f| self.absolute_if(f, args)).collect();
        if let Some(f) = str_arg(args, "file") {
            let f = self.absolute_if(f, args);
            if !files.contains(&f) {
                files.insert(0, f);
            }
        }
        let req = match self.cc_build_request(args, files) {
            Ok(r) => r,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match run_cc_build(&req, ctx) {
            Ok(report) => {
                if report.refresh_clangd {
                    self.lsp.invalidate(LanguageKind::Cpp, &req.workspace);
                }
                ToolCallOutcome::report(report.ok, &report)
            }
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Relative source paths are relative to `workspace` when given, else to the server workspace.
    fn absolute_if(&self, f: &str, args: &Value) -> PathBuf {
        let p = PathBuf::from(f);
        let raw = if p.is_absolute() {
            p
        } else {
            self.resolve_workspace(args).join(p)
        };
        clean_posix_path(&raw)
    }

    fn call_cc_test(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let build = match self.cc_build_request(args, Vec::new()) {
            Ok(b) => b,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let ws = build.workspace.clone();
        let req = CcTestRequest {
            build,
            build_first: bool_arg(args, "build").unwrap_or(true),
            filter: str_arg(args, "filter")
                .or_else(|| str_arg(args, "test_filter"))
                .map(str::to_string),
        };
        match run_cc_test(&req, ctx) {
            Ok(report) => {
                if report.refresh_clangd {
                    self.lsp.invalidate(LanguageKind::Cpp, &ws);
                }
                ToolCallOutcome::report(report.ok, &report)
            }
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_cc_lint_format(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(tool) = str_arg(args, "tool") else {
            return ToolCallOutcome::err("missing required parameter `tool`");
        };
        let mut files = match string_vec_checked(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        if let Some(f) = str_arg(args, "file") {
            let f = f.to_string();
            if !files.contains(&f) {
                files.insert(0, f);
            }
        }
        if files.is_empty() {
            return ToolCallOutcome::err("missing required parameter `files` (or `file`)");
        }
        let extra_args = match string_vec_checked(args, "extra_args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let anchor = files.first().map(PathBuf::from);
        let req = CcLintFormatRequest {
            workspace: self.workspace_near(args, anchor.as_deref()),
            tool: tool.to_string(),
            mode: str_arg(args, "mode").unwrap_or("check").to_string(),
            files,
            build_dir: str_arg(args, "build_dir").map(str::to_string),
            extra_args,
            timeout: timeout_arg(args, 120),
        };
        match run_cc_lint_format(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn program_and_cwd(&self, args: &Value) -> Result<(PathBuf, PathBuf), String> {
        let program = str_arg(args, "program").ok_or("missing required parameter `program`")?;
        let program = PathBuf::from(program);
        let cwd = self.workspace_near(args, Some(&program));
        Ok((program, cwd))
    }

    fn call_run_program(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let prog_args = match string_vec_checked(args, "args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let runner = str_arg(args, "runner").unwrap_or("direct").to_string();
        let req = ProgramRequest {
            program,
            args: prog_args,
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            env,
            runner,
            timeout: timeout_arg(args, 30),
        };
        match run_program(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(!report.timed_out && report.crash.is_none(), &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_debug_run(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let prog_args = match string_vec_checked(args, "args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let breakpoints = match string_vec_checked(args, "breakpoints") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let commands = match string_vec_checked(args, "commands") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = DebugRequest {
            program,
            args: prog_args,
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            env,
            breakpoints,
            commands,
            debugger: str_arg(args, "debugger").map(str::to_string),
            timeout: timeout_arg(args, 60),
        };
        match run_debug(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Add `indexing` + `note` to an LSP payload while the server is still loading.
    fn annotate_busy(&self, mut payload: Value, busy: Option<String>, empty: bool) -> Value {
        if let Some(reason) = busy {
            payload["indexing"] = json!(reason);
            if empty {
                payload["note"] = json!("the language server has not finished loading; this empty result may be wrong, call again in a few seconds");
            }
        }
        payload
    }

    fn resolve_position(&self, args: &Value) -> Result<(PathBuf, u32, u32), String> {
        let file = str_arg(args, "file").ok_or_else(|| "missing required parameter `file`".to_string())?;
        let line = u32_arg(args, "line").ok_or_else(|| "missing or invalid 1-based parameter `line`".to_string())?;
        let path = self.absolute(file);
        let col_opt = match args.get("col") {
            None | Some(Value::Null) => None,
            Some(_) => Some(
                u32_arg(args, "col")
                    .ok_or_else(|| "invalid 1-based parameter `col` (expected integer >= 1)".to_string())?,
            ),
        };
        let occ_opt = match args.get("occurrence") {
            None | Some(Value::Null) => None,
            Some(_) => Some(
                u32_arg(args, "occurrence")
                    .ok_or_else(|| "invalid 1-based parameter `occurrence` (expected integer >= 1)".to_string())?,
            ),
        };
        let col = if let Some(sym) = str_arg(args, "symbol") {
            resolve_symbol_column(&path, line, sym, occ_opt, col_opt)?
        } else if let Some(c) = col_opt {
            c
        } else {
            return Err("missing position: pass 1-based `col` or `symbol` on `line`".into());
        };
        Ok((path, line, col))
    }

    fn call_lsp_diagnostics(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(file) = str_arg(args, "file") else {
            return ToolCallOutcome::err("missing required parameter `file`");
        };
        let path = self.absolute(file);
        let wait = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .map(|ms| Duration::from_millis(ms.clamp(50, 120_000)));
        match self.lsp.diagnostics_with_cancel(&path, wait, Some(&ctx.cancel)) {
            Ok(res) => {
                let errors = res.items.iter().filter(|d| d.severity == "error").count();
                let warnings = res.items.iter().filter(|d| d.severity == "warning").count();
                let mut payload = json!({
                    "ok": true,
                    "file": path,
                    "complete": res.complete,
                    "count": res.items.len(),
                    "error_count": errors,
                    "warning_count": warnings,
                    "diagnostics": res.items
                });
                if !res.complete {
                    payload["note"] = json!("the language server was still analysing when the wait ended; the list may be incomplete, call again (or pass a larger wait_ms)");
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), false))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_hover(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        if bool_arg(args, "expand_macro").unwrap_or(false) {
            return match self.lsp.expand_macro_with_cancel(&path, line, col, Some(&ctx.cancel)) {
                Ok(expanded) => {
                    let empty = expanded.is_none();
                    let mut truncated = false;
                    let expanded_val = expanded.map(|mut m| {
                        if !ctx.verbose && truncate_expansion(&mut m.expansion, MAX_MACRO_EXPANSION_BYTES) {
                            truncated = true;
                        }
                        json!(m)
                    });
                    let mut payload = json!({
                        "ok": true,
                        "file": path,
                        "line": line,
                        "col": col,
                        "macro": expanded_val
                    });
                    if truncated {
                        payload["truncated"] = json!(true);
                    }
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        match self.lsp.hover_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(hover) => {
                let empty = hover.is_none();
                let payload = json!({ "ok": true, "file": path, "line": line, "col": col, "hover": hover });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), empty))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_definition(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self.lsp.definition_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(mut locations) => {
                attach_location_snippets(&mut locations);
                let total = locations.len();
                let payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "total": total,
                    "locations": compact_locations(&locations)
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_implementation(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let limit = limit_arg(args, DEFAULT_REFS_LIMIT);
        match self.lsp.implementation_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(mut locations) => {
                let total = locations.len();
                let truncated = total > limit;
                locations.truncate(limit);
                attach_location_snippets(&mut locations);
                let payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "total": total,
                    "truncated": truncated,
                    "locations": compact_locations(&locations)
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_type_definition(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self
            .lsp
            .type_definition_with_cancel(&path, line, col, Some(&ctx.cancel))
        {
            Ok(mut locations) => {
                attach_location_snippets(&mut locations);
                let total = locations.len();
                let payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "total": total,
                    "locations": compact_locations(&locations)
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_references(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let include_decl = bool_arg(args, "include_declaration").unwrap_or(true);
        let limit = limit_arg(args, DEFAULT_REFS_LIMIT);
        match self
            .lsp
            .references_with_cancel(&path, line, col, include_decl, Some(&ctx.cancel))
        {
            Ok(mut locations) => {
                let total = locations.len();
                let truncated = total > limit;
                locations.truncate(limit);
                attach_location_snippets(&mut locations);
                let payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "total": total,
                    "truncated": truncated,
                    "locations": compact_locations(&locations)
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_call_hierarchy(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let dir_str = str_arg(args, "direction").unwrap_or("incoming");
        let Some(direction) = CallDirection::parse(dir_str) else {
            return ToolCallOutcome::err(format!(
                "invalid parameter `direction`: `{dir_str}` (use `incoming`, `outgoing`, or `both`)"
            ));
        };
        let include_external = bool_arg(args, "include_external").unwrap_or(false);
        match self
            .lsp
            .call_hierarchy_with_cancel(&path, line, col, direction, include_external, Some(&ctx.cancel))
        {
            Ok(Some(res)) => {
                let empty = res.incoming.is_empty() && res.outgoing.is_empty() && res.external_omitted == 0;
                let mut payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "target": res.target,
                });
                if !res.incoming.is_empty() {
                    let incoming: Vec<Value> = res
                        .incoming
                        .iter()
                        .map(|e| compact_call_hierarchy_entry(e, &e.item.file))
                        .collect();
                    payload["incoming"] = Value::Array(incoming);
                }
                if !res.outgoing.is_empty() {
                    let outgoing: Vec<Value> = res
                        .outgoing
                        .iter()
                        .map(|e| compact_call_hierarchy_entry(e, &res.target.file))
                        .collect();
                    payload["outgoing"] = Value::Array(outgoing);
                }
                if res.truncated {
                    payload["truncated"] = json!(true);
                }
                let mut notes: Vec<String> = Vec::new();
                if let Some(n) = res.note {
                    notes.push(n);
                }
                if res.external_omitted > 0 {
                    payload["external_omitted"] = json!(res.external_omitted);
                    notes.push(format!(
                        "{} external call(s) (stdlib/deps) omitted; pass include_external: true to list them",
                        res.external_omitted
                    ));
                }
                if !notes.is_empty() {
                    payload["note"] = json!(notes.join("; "));
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), empty))
            }
            Ok(None) => {
                let payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "target": Value::Null,
                    "incoming": [],
                    "outgoing": []
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), true))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_symbols(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        if let Some(file) = str_arg(args, "file") {
            let path = self.absolute(file);
            let query = str_arg(args, "query");
            let limit = limit_arg(args, DEFAULT_DOC_SYMBOLS_LIMIT);
            return match self.lsp.document_symbols_with_cancel(&path, Some(&ctx.cancel)) {
                Ok(mut symbols) => {
                    if let Some(q) = query {
                        symbols = filter_doc_symbols(symbols, q);
                    }
                    let total = symbols.len();
                    let truncated = total > limit;
                    symbols.truncate(limit);
                    for sym in &mut symbols {
                        compact_doc_symbol(sym);
                    }
                    let mut payload = json!({
                        "ok": true,
                        "scope": "document",
                        "file": path,
                        "total": total,
                        "truncated": truncated,
                        "symbols": symbols
                    });
                    if let Some(q) = query {
                        payload["query"] = json!(q);
                    }
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        let Some(query) = args.get("query").and_then(Value::as_str) else {
            return ToolCallOutcome::err(
                "pass `file` to list document symbols, or `query` to search across the workspace",
            );
        };
        let ws = self.resolve_workspace(args);
        let hint = str_arg(args, "language").and_then(LanguageKind::parse_hint);
        let include_external = bool_arg(args, "include_external").unwrap_or(false);
        let limit = limit_arg(args, DEFAULT_WORKSPACE_SYMBOLS_LIMIT);
        match self
            .lsp
            .workspace_symbols_with_cancel(query, Some(&ws), hint, Some(&ctx.cancel))
        {
            Ok(symbols) => {
                let ranked = rank_workspace_symbols(symbols, query, &ws, include_external);
                let total = ranked.symbols.len();
                let mut symbols = ranked.symbols;
                let truncated = total > limit;
                symbols.truncate(limit);
                let mut payload = json!({
                    "ok": true,
                    "scope": "workspace",
                    "query": query,
                    "total": total,
                    "truncated": truncated,
                    "symbols": symbols
                });
                if ranked.external_omitted > 0 {
                    payload["external_omitted"] = json!(ranked.external_omitted);
                    payload["note"] = json!(format!(
                        "{} match(es) outside the workspace (system/library headers, dependencies) left out; pass include_external: true to list them",
                        ranked.external_omitted
                    ));
                } else if total == 0 && self.lsp.missing_compile_db_workspace(Some(&ws), hint) {
                    payload["note"] = json!(
                        "no compile_commands.json found in workspace: clangd cannot index project symbols without a compilation database (pass `file` for document symbols, or build with CMake/Meson/bear)"
                    );
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy_workspace(Some(&ws), hint), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_rename(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let Some(new_name) = str_arg(args, "new_name") else {
            return ToolCallOutcome::err("missing required parameter `new_name`");
        };
        let apply = bool_arg(args, "apply").unwrap_or(true);
        match self
            .lsp
            .rename_with_cancel(&path, line, col, new_name, apply, Some(&ctx.cancel))
        {
            Ok(mut outcome) => {
                if outcome.applied && !ctx.verbose {
                    outcome.edits.clear();
                }
                let files = outcome.changes.len();
                let mut payload = serde_json::to_value(&outcome).expect("rename outcome serializes");
                payload["ok"] = json!(true);
                payload["summary"] = json!(format!(
                    "{} {} edit(s) in {files} file(s){}",
                    if outcome.applied { "applied" } else { "planned" },
                    outcome.total_edits,
                    if outcome.complete {
                        ""
                    } else {
                        " (incomplete: the language server is still indexing, not written)"
                    }
                ));
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_code_actions(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let end_line = u32_arg(args, "end_line").unwrap_or(line).max(line);
        let default_end_col = if end_line == line {
            str_arg(args, "symbol")
                .map(|s| col.saturating_add(s.encode_utf16().count() as u32))
                .unwrap_or(col)
        } else {
            col
        };
        let raw_end_col = u32_arg(args, "end_col").unwrap_or(default_end_col);
        let end_col = if end_line == line {
            raw_end_col.max(col)
        } else {
            raw_end_col
        };
        let raw_index = match (
            args.get("action_index").filter(|v| !v.is_null()),
            args.get("apply").filter(|v| !v.is_null()),
        ) {
            (Some(_), Some(_)) => {
                return ToolCallOutcome::err("pass either `action_index` or its alias `apply`, not both");
            }
            (Some(v), None) => Some(("action_index", v)),
            (None, Some(v)) => Some(("apply", v)),
            (None, None) => None,
        };
        let index = match raw_index {
            None => None,
            Some((key, v)) => match v.as_u64() {
                Some(i) => Some(i as usize),
                None => {
                    return ToolCallOutcome::err(format!(
                        "invalid parameter `{key}`: expected a 0-based action index integer (omit to list actions)"
                    ));
                }
            },
        };
        let title = str_arg(args, "title");
        if index.is_none() && title.is_none() {
            return match self
                .lsp
                .code_actions_with_cancel(&path, (line, col), (end_line, end_col), Some(&ctx.cancel))
            {
                Ok(actions) => {
                    let empty = actions.is_empty();
                    let mut payload = json!({
                        "ok": true,
                        "count": actions.len(),
                        "actions": actions
                    });
                    if !empty {
                        payload["hint"] = json!("call again with `action_index: <index>` (or `title`) to apply one");
                    }
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        match self.lsp.apply_code_action_with_cancel(
            &path,
            (line, col),
            (end_line, end_col),
            index,
            title,
            Some(&ctx.cancel),
        ) {
            Ok(outcome) => {
                let mut payload = serde_json::to_value(&outcome).expect("code action outcome serializes");
                payload["ok"] = json!(true);
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_skill_list(&self) -> ToolCallOutcome {
        let items: Vec<Value> = agent_skills::embedded()
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "title": s.title,
                    "description": s.description,
                })
            })
            .collect();
        ToolCallOutcome::ok(json!({
            "ok": true,
            "count": items.len(),
            "skills": items
        }))
    }

    fn call_skill_read(&self, args: &Value) -> ToolCallOutcome {
        let Some(name) = str_arg(args, "name") else {
            return ToolCallOutcome::err("missing required parameter `name`");
        };
        match self.read_skill(name) {
            Some((title, description, content)) => ToolCallOutcome::ok(json!({
                "ok": true,
                "name": name,
                "title": title,
                "description": description,
                "content": content,
            })),
            None => ToolCallOutcome::err(format!(
                "unknown skill '{name}' (available: {})",
                agent_skills::managed_names().join(", ")
            )),
        }
    }

    /// Embedded skill: `(title, description, body)`.
    pub fn read_skill(&self, name: &str) -> Option<(String, String, String)> {
        agent_skills::embedded_skill(name).map(|skill| {
            (
                skill.title.to_string(),
                skill.description.to_string(),
                skill.body.to_string(),
            )
        })
    }

    /// `(name, title, description)` of the embedded skills (MCP resources/prompts).
    pub fn skill_catalog(&self) -> Vec<(String, String, String)> {
        agent_skills::embedded()
            .iter()
            .map(|s| (s.name.to_string(), s.title.to_string(), s.description.to_string()))
            .collect()
    }
}

/// Doctor report reduced to what an agent acts on: missing/broken tools, smoke tests and agent status.
fn compact_doctor(r: &Value) -> Value {
    let tools = r["tools"].as_array().cloned().unwrap_or_default();
    let found = tools.iter().filter(|t| t["found"].as_bool() == Some(true)).count();
    let broken: Vec<Value> = tools
        .iter()
        .filter(|t| t.get("error").and_then(Value::as_str).is_some())
        .map(|t| json!({ "name": t["name"], "error": t["error"] }))
        .collect();
    let mut tools_summary = json!({
        "found": found,
        "total": tools.len(),
        "missing_required": r["missing_required"],
        "missing_optional": r["missing_optional"],
    });
    if !broken.is_empty() {
        tools_summary["broken"] = json!(broken);
    }
    let mut out = json!({
        "ok": r["ok"],
        "anvil_version": r["anvil_version"],
        "platform": r["platform"],
        "tools": tools_summary,
        "agents": {
            "detected": r["agents"]["detected"],
            "configured": r["agents"]["configured"]
        },
        "hint": "pass verbose: true for every tool version/path and each agent's config files"
    });
    if let Some(smoke) = r["smoke_tests"].as_array().filter(|s| !s.is_empty()) {
        out["smoke_tests"] = json!(smoke);
    }
    out
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn u32_arg(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .filter(|&n| n >= 1)
        .and_then(|n| u32::try_from(n).ok())
}

fn limit_arg(args: &Value, default: usize) -> usize {
    args.get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_LIST_LIMIT))
        .unwrap_or(default)
}

fn timeout_arg(args: &Value, default_secs: u64) -> Duration {
    Duration::from_secs(
        args.get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(default_secs)
            .clamp(1, 1800),
    )
}

fn env_map_checked(args: &Value, key: &str) -> Result<BTreeMap<String, String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                if k.trim().is_empty() || k.contains('=') || k.contains('\0') {
                    return Err(format!("invalid environment variable name in `{key}`: `{k}`"));
                }
                match v.as_str() {
                    Some(s) => {
                        out.insert(k.clone(), s.to_string());
                    }
                    None => {
                        return Err(format!(
                            "invalid parameter `{key}`: every value must be a string (key `{k}`)"
                        ))
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!(
            "invalid parameter `{key}`: expected an object mapping strings to strings"
        )),
    }
}

fn string_vec_checked(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(format!("invalid parameter `{key}`: every element must be a string")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("invalid parameter `{key}`: expected an array of strings")),
    }
}

/// Truncate an oversized macro expansion at a UTF-8 newline boundary; returns `true` if cut.
fn truncate_expansion(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    // Only snap back to a newline when it keeps at least half the byte budget
    // (a single leading `\n` before a long line must not truncate to 0 bytes).
    let cut = text[..cut]
        .rfind('\n')
        .filter(|&nl| nl >= cut / 2 && nl > 0)
        .unwrap_or(cut);
    let omitted = text.len() - cut;
    text.truncate(cut);
    text.push_str(&format!(
        "\n/* ... {omitted} bytes truncated; pass verbose: true for full expansion */"
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_lsp::SymbolItem;

    fn sym(name: &str, file: &str) -> SymbolItem {
        SymbolItem {
            name: name.into(),
            kind: "function".into(),
            detail: None,
            container: None,
            file: Some(PathBuf::from(file)),
            line: 1,
            col: 1,
        }
    }

    #[test]
    fn workspace_symbols_rank_project_matches_first() {
        let ws = Path::new("/work/proj");
        let symbols = vec![
            sym("multimap", "/usr/include/c++/14/map"),
            sym("multiply_all", "/work/proj/src/b.cpp"),
            sym("mul", "/work/proj/src/a.cpp"),
            sym("mul", "/work/project2/x.cpp"),
        ];
        let r = rank_workspace_symbols(symbols.clone(), "mul", ws, false);
        let names: Vec<&str> = r.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["mul", "multiply_all"], "sibling dir `project2` is external");
        assert_eq!(r.external_omitted, 2);

        let all = rank_workspace_symbols(symbols.clone(), "mul", ws, true);
        assert_eq!(all.symbols.len(), 4);
        assert_eq!(all.symbols[2].name, "mul", "exact external match before fuzzy ones");
        assert_eq!(all.external_omitted, 0);

        let libs = rank_workspace_symbols(symbols[..1].to_vec(), "mul", ws, false);
        assert_eq!((libs.symbols.len(), libs.external_omitted), (1, 0));

        // rust-analyzer query modifiers (`#`, `*`) must not break exact/prefix ranking.
        let mod_rank = rank_workspace_symbols(symbols, "mul#", ws, false);
        let mod_names: Vec<&str> = mod_rank.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(mod_names, ["mul", "multiply_all"]);
    }

    #[test]
    fn compact_lsp_helpers_filter_strip_and_shrink_payloads() {
        let mut docs = vec![
            SymbolItem {
                name: "helper_alpha".into(),
                kind: "function".into(),
                detail: Some("fn(\n    a: usize,\n    b: usize,\n) -> usize".into()),
                container: Some("impl Widget".into()),
                file: Some(PathBuf::from("/work/src/a.rs")),
                line: 10,
                col: 4,
            },
            SymbolItem {
                name: "alpha".into(),
                kind: "function".into(),
                detail: Some(format!("fn({})", "x: i32, ".repeat(30))),
                container: None,
                file: Some(PathBuf::from("/work/src/a.rs")),
                line: 1,
                col: 4,
            },
            SymbolItem {
                name: "unrelated".into(),
                kind: "field".into(),
                detail: None,
                container: Some("AlphaBox".into()),
                file: Some(PathBuf::from("/work/src/a.rs")),
                line: 20,
                col: 5,
            },
        ];
        let filtered = filter_doc_symbols(docs.clone(), "alpha");
        let names: Vec<&str> = filtered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["alpha", "helper_alpha", "unrelated"]);

        for sym in &mut docs {
            compact_doc_symbol(sym);
            assert!(sym.file.is_none(), "document symbols must omit redundant file");
        }
        assert_eq!(docs[0].detail.as_deref(), Some("fn( a: usize, b: usize, ) -> usize"));
        let clipped = docs[1].detail.as_deref().unwrap();
        assert!(clipped.ends_with('…') && clipped.chars().count() == MAX_SYMBOL_DETAIL_CHARS);

        // Single-line locations omit end_line/end_col; matching parent file omits `file`.
        let single = LocationItem {
            file: PathBuf::from("/work/src/a.rs"),
            line: 5,
            col: 2,
            end_line: 5,
            end_col: 9,
            snippet: Some("foo();".into()),
        };
        let v_same = compact_location(&single, Some(Path::new("/work/src/a.rs")));
        assert!(v_same.get("file").is_none());
        assert!(v_same.get("end_line").is_none());
        assert!(v_same.get("end_col").is_none());
        assert_eq!(v_same["line"], 5);

        let multi = LocationItem {
            end_line: 8,
            end_col: 1,
            ..single
        };
        let v_multi = compact_location(&multi, None);
        assert_eq!(v_multi["file"], "/work/src/a.rs");
        assert_eq!(v_multi["end_line"], 8);
        assert_eq!(v_multi["end_col"], 1);
    }

    #[test]
    fn lsp_relative_paths_cc_lint_singular_file_and_compact_tool_schemas() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        let registry = ToolRegistry::new(
            AnvilLayout::new(tmp.path().join("anvil")),
            tmp.path().join("anvil-unix"),
            ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        // Relative LSP position resolves against default_workspace and normalizes `./` and `..`.
        let (resolved, line, col) = registry
            .resolve_position(&json!({ "file": "./src/../src/main.rs", "line": 3, "col": 5 }))
            .unwrap();
        assert_eq!(resolved, ws.join("src/main.rs"));
        assert_eq!((line, col), (3, 5));

        // Wrong parameter types return explicit validation errors instead of silent fallbacks.
        let bad_apply = registry.call_tool(
            "lsp_code_actions",
            &json!({ "file": "main.rs", "line": 1, "col": 1, "apply": true }),
        );
        assert!(bad_apply.is_error);
        assert!(bad_apply.payload["error"].as_str().unwrap().contains("index integer"));

        let both_idx = registry.call_tool(
            "lsp_code_actions",
            &json!({ "file": "main.rs", "line": 1, "col": 1, "action_index": 0, "apply": 0 }),
        );
        assert!(both_idx.is_error);
        assert!(both_idx.payload["error"].as_str().unwrap().contains("not both"));

        let bad_extra = registry.call_tool("rust_cargo", &json!({ "action": "check", "extra_args": "--all" }));
        assert!(bad_extra.is_error);
        assert!(bad_extra.payload["error"]
            .as_str()
            .unwrap()
            .contains("array of strings"));

        // lsp_symbols({}) without `file` or `query` returns a clear usage error.
        let sym = registry.call_tool("lsp_symbols", &json!({}));
        assert!(sym.is_error);
        assert!(sym.payload["error"].as_str().unwrap().contains("file"));

        // cc_lint_format with neither `files` nor `file` returns a clear usage error.
        let lint = registry.call_tool("cc_lint_format", &json!({ "tool": "clang-format" }));
        assert!(lint.is_error);
        assert!(lint.payload["error"].as_str().unwrap().contains("files"));

        // expand_macro on a C++ file fails fast without spawning clangd.
        let cpp = ws.join("main.cpp");
        std::fs::write(&cpp, "int main() { return 0; }\n").unwrap();
        let expand_cpp = registry.call_tool(
            "lsp_hover",
            &json!({ "file": "main.cpp", "line": 1, "col": 1, "expand_macro": true }),
        );
        assert!(expand_cpp.is_error);
        assert!(
            expand_cpp.payload["error"].as_str().unwrap().contains("Rust"),
            "{}",
            expand_cpp.payload
        );

        // Oversized macro expansions truncate cleanly on UTF-8 boundaries.
        let mut big = "let x = \"é\";\n".repeat(2000);
        assert!(truncate_expansion(&mut big, 100));
        assert!(big.contains("truncated; pass verbose: true"));
        let mut leading_nl = format!("\n{}", "x".repeat(500));
        assert!(truncate_expansion(&mut leading_nl, 100));
        assert!(
            leading_nl.starts_with(&format!("\n{}", "x".repeat(99))),
            "leading newline must not collapse output to 0 bytes: {leading_nl}"
        );
        let mut small = "fn ok() {}".to_string();
        assert!(!truncate_expansion(&mut small, 100));

        // Out-of-range u32 coordinates (e.g. u32::MAX + 1) are rejected rather than wrapping to 0.
        assert_eq!(u32_arg(&json!({ "line": (u32::MAX as u64) + 1 }), "line"), None);
        assert_eq!(u32_arg(&json!({ "line": 0 }), "line"), None);
        assert_eq!(u32_arg(&json!({ "line": 1 }), "line"), Some(1));

        // Schemas expose all new tools and parameters.
        let tools = registry.list_tools();
        let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
        for name in ["lsp_implementation", "lsp_type_definition", "lsp_call_hierarchy"] {
            assert!(tools.iter().any(|t| t["name"] == name), "missing tool {name}");
            assert!(
                tool(name)["inputSchema"]["properties"]["symbol"].is_object(),
                "{name} must declare symbol"
            );
        }
        for name in ["lsp_hover", "run_program", "lsp_rename"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["verbose"].is_object(),
                "{name} must declare verbose in schema"
            );
        }
        for name in ["rust_cargo", "cc_build", "cc_test", "run_program", "debug_run"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["env"].is_object(),
                "{name} must declare env"
            );
        }
        assert!(tool("debug_run")["inputSchema"]["properties"]["stdin"].is_object());
        assert!(tool("run_program")["inputSchema"]["properties"]["runner"].is_object());
        assert!(tool("cc_build")["inputSchema"]["properties"]["sanitizers"].is_object());
        assert!(tool("cc_build")["inputSchema"]["properties"]["compiler"].is_object());
        assert!(tool("cc_build")["inputSchema"]["properties"]["build_system"].is_object());
        assert!(tool("cc_lint_format")["inputSchema"]["properties"]["extra_args"].is_object());
        assert!(tool("lsp_code_actions")["inputSchema"]["properties"]["action_index"].is_object());
        for name in ["lsp_references", "lsp_implementation", "lsp_symbols"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["limit"].is_object(),
                "{name} must declare limit"
            );
        }
        assert!(
            tool("rust_cargo")["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "doc"),
            "rust_cargo must declare `doc` action"
        );
        for name in ["cc_build", "cc_test"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["reconfigure"].is_object(),
                "{name} must declare reconfigure"
            );
        }

        // `resolve_position` resolves `symbol` without needing `col`, and rejects bad `env`.
        let rs_file = ws.join("sym.rs");
        std::fs::write(&rs_file, "fn alpha() { let x = beta() + beta(); }\n").unwrap();
        let (_, l, c1) = registry
            .resolve_position(&json!({ "file": "sym.rs", "line": 1, "symbol": "beta" }))
            .unwrap();
        assert_eq!((l, c1), (1, 22));
        let (_, _, c2) = registry
            .resolve_position(&json!({ "file": "sym.rs", "line": 1, "symbol": "beta", "occurrence": 2 }))
            .unwrap();
        assert_eq!(c2, 31);
        let bad_env = registry.call_tool("run_program", &json!({ "program": "sh", "env": { "A": 123 } }));
        assert!(bad_env.is_error);
        assert!(bad_env.payload["error"].as_str().unwrap().contains("string"));

        // Concurrency classification separates read-only tools from mutating tools.
        assert!(registry.is_concurrent_read_only("lsp_hover", &json!({})));
        assert!(registry.is_concurrent_read_only("lsp_implementation", &json!({})));
        assert!(registry.is_concurrent_read_only("lsp_call_hierarchy", &json!({})));
        assert!(registry.is_concurrent_read_only("lsp_rename", &json!({ "apply": false })));
        assert!(!registry.is_concurrent_read_only("lsp_rename", &json!({ "apply": true })));
        assert!(registry.is_concurrent_read_only("lsp_code_actions", &json!({})));
        assert!(!registry.is_concurrent_read_only("lsp_code_actions", &json!({ "apply": 0 })));
        assert!(!registry.is_concurrent_read_only("lsp_code_actions", &json!({ "action_index": 0 })));
        assert!(!registry.is_concurrent_read_only("cc_build", &json!({})));

        // Keep `tools/list` lean so every agent turn spends fewer prompt tokens.
        let list_json = serde_json::to_string(&tools).unwrap();
        assert!(
            list_json.len() < 18_000,
            "tools/list grew too large: {} bytes",
            list_json.len()
        );
    }

    #[test]
    fn live_clangd_symbol_lookup_snippets_and_cc_build_refresh() {
        if anvil_core::tools::find_tool("clangd").is_none()
            || anvil_core::tools::find_tool("cmake").is_none()
            || anvil_core::tools::find_tool("clang++").is_none()
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("cpp_proj");
        std::fs::create_dir_all(ws.join("inc")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.16)\nproject(demo LANGUAGES CXX)\nset(CMAKE_CXX_STANDARD 17)\nadd_executable(demo src/main.cpp)\ntarget_include_directories(demo PRIVATE inc)\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("inc/greeter.hpp"),
            "struct Greeter { virtual int greet() const = 0; virtual ~Greeter() = default; };\nstruct FormalGreeter : Greeter { int greet() const override { return 42; } };\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/main.cpp"),
            "#include \"greeter.hpp\"\nint call_it(const Greeter &g) { return g.greet(); }\nint main() { FormalGreeter fg; return call_it(fg) - 42; }\n",
        )
        .unwrap();

        let registry = ToolRegistry::new(
            AnvilLayout::new(tmp.path().join("anvil")),
            tmp.path().join("anvil-unix"),
            ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        // 1. Trigger clangd BEFORE cc_build (no compile_commands.json yet -> missing header).
        let before = registry.call_tool("lsp_diagnostics", &json!({ "file": "src/main.cpp" }));
        assert!(!before.is_error, "{:?}", before.payload);

        // 2. Run cc_build -> creates build/compile_commands.json and refreshes clangd.
        let built = registry.call_tool("cc_build", &json!({}));
        assert!(!built.is_error, "{:?}", built.payload);

        // 3. Re-query diagnostics: clangd now sees inc/greeter.hpp with zero errors!
        let after = registry.call_tool("lsp_diagnostics", &json!({ "file": "src/main.cpp" }));
        assert!(!after.is_error, "{:?}", after.payload);
        assert_eq!(
            after.payload["error_count"], 0,
            "clangd must reload compile_commands after cc_build: {}",
            after.payload
        );

        // 4. `lsp_definition` using `symbol` (no `col`!) returns a `snippet`.
        let def = registry.call_tool(
            "lsp_definition",
            &json!({ "file": "src/main.cpp", "line": 3, "symbol": "call_it" }),
        );
        assert!(!def.is_error, "{}", def.payload);
        let locs = def.payload["locations"].as_array().unwrap();
        assert!(!locs.is_empty(), "{}", def.payload);
        assert!(
            locs[0]["snippet"].as_str().unwrap_or("").contains("int call_it"),
            "{}",
            def.payload
        );

        // 5. `lsp_type_definition` on `fg` jumps to `FormalGreeter` with snippet.
        let tdef = registry.call_tool(
            "lsp_type_definition",
            &json!({ "file": "src/main.cpp", "line": 3, "symbol": "fg" }),
        );
        assert!(!tdef.is_error, "{}", tdef.payload);
        let tlocs = tdef.payload["locations"].as_array().unwrap();
        assert!(
            tlocs
                .iter()
                .any(|l| l["snippet"].as_str().unwrap_or("").contains("FormalGreeter")),
            "{}",
            tdef.payload
        );

        // 6. `lsp_implementation` on virtual method `greet` finds `FormalGreeter::greet`.
        let imp = registry.call_tool(
            "lsp_implementation",
            &json!({ "file": "src/main.cpp", "line": 2, "symbol": "greet" }),
        );
        assert!(!imp.is_error, "{}", imp.payload);
        let ilocs = imp.payload["locations"].as_array().unwrap();
        assert!(
            ilocs
                .iter()
                .any(|l| l["snippet"].as_str().unwrap_or("").contains("FormalGreeter")),
            "{}",
            imp.payload
        );

        // 7. `lsp_call_hierarchy` incoming on `call_it` finds `main` without redundant call_site file.
        let ch = registry.call_tool(
            "lsp_call_hierarchy",
            &json!({ "file": "src/main.cpp", "line": 2, "symbol": "call_it", "direction": "incoming" }),
        );
        assert!(!ch.is_error, "{}", ch.payload);
        let inc = ch.payload["incoming"].as_array().unwrap();
        let main_entry = inc.iter().find(|e| e["item"]["name"] == "main").unwrap();
        assert!(
            main_entry["call_sites"][0].get("file").is_none(),
            "incoming call_site in caller's own file should omit duplicate file: {}",
            ch.payload
        );

        // 7b. `lsp_call_hierarchy` with `direction: "both"` on clangd gracefully degrades to incoming + note.
        let ch_both = registry.call_tool(
            "lsp_call_hierarchy",
            &json!({ "file": "src/main.cpp", "line": 2, "symbol": "call_it", "direction": "both" }),
        );
        assert!(!ch_both.is_error, "{}", ch_both.payload);
        assert!(
            ch_both.payload["incoming"].as_array().is_some_and(|a| !a.is_empty()),
            "{}",
            ch_both.payload
        );
        assert!(
            ch_both.payload["note"].as_str().unwrap_or("").contains("outgoingCalls"),
            "{}",
            ch_both.payload
        );

        // 8. `lsp_symbols` with `file` + `query` filters document symbols and omits per-item `file`.
        let doc_syms = registry.call_tool("lsp_symbols", &json!({ "file": "src/main.cpp", "query": "call_it" }));
        assert!(!doc_syms.is_error, "{}", doc_syms.payload);
        let syms = doc_syms.payload["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 1, "{}", doc_syms.payload);
        assert_eq!(syms[0]["name"], "call_it");
        assert!(syms[0].get("file").is_none(), "{}", doc_syms.payload);

        registry.shutdown();
    }

    #[test]
    fn live_rust_analyzer_workspace_symbols_includes_functions() {
        if anvil_core::tools::find_tool("rust-analyzer").is_none() || anvil_core::tools::find_tool("cargo").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("rs_sym");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"rs_sym\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/lib.rs"),
            "pub struct AlphaData;\npub fn alpha() -> AlphaData { AlphaData }\n",
        )
        .unwrap();

        let registry = ToolRegistry::new(
            AnvilLayout::new(tmp.path().join("anvil")),
            tmp.path().join("anvil-unix"),
            ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        // Query without `#` or `_` must return both function `alpha` and struct `AlphaData`.
        let res = registry.call_tool(
            "lsp_symbols",
            &json!({ "query": "alpha", "workspace": ws.display().to_string(), "language": "rust" }),
        );
        assert!(!res.is_error, "{}", res.payload);
        let syms = res.payload["symbols"].as_array().unwrap();
        assert!(
            syms.iter().any(|s| s["name"] == "alpha" && s["kind"] == "function"),
            "rust-analyzer workspace symbols must search functions by default: {}",
            res.payload
        );
        registry.shutdown();
    }

    #[test]
    fn live_clangd_fallback_flags_missing_db_note_and_cold_code_actions() {
        if anvil_core::tools::find_tool("clangd").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("loose_c");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("warn.c"),
            "int main(void) {\n    int unused = 42;\n    return 0;\n}\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("missing.c"),
            "int main(void) {\n    printf(\"hi\\n\");\n    return 0;\n}\n",
        )
        .unwrap();

        let registry = ToolRegistry::new(
            AnvilLayout::new(tmp.path().join("anvil")),
            tmp.path().join("anvil-unix"),
            ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        // 1. Cold-start `lsp_code_actions` on `missing.c` (without prior `lsp_diagnostics`) returns quickfix.
        let actions = registry.call_tool(
            "lsp_code_actions",
            &json!({ "file": "missing.c", "line": 2, "symbol": "printf" }),
        );
        assert!(!actions.is_error, "{}", actions.payload);
        assert!(
            actions.payload["count"].as_u64().unwrap_or(0) >= 1,
            "cold-start clangd lsp_code_actions should wait for diagnostics and return quickfix: {}",
            actions.payload
        );

        // 2. `fallbackFlags: ["-Wall", "-Wextra"]` reports unused variable even without compile_commands.json.
        let diags = registry.call_tool("lsp_diagnostics", &json!({ "file": "warn.c" }));
        assert!(!diags.is_error, "{}", diags.payload);
        assert!(
            diags.payload["warning_count"].as_u64().unwrap_or(0) >= 1,
            "clangd fallbackFlags should report -Wunused-variable: {}",
            diags.payload
        );

        // 3. `lsp_symbols` on workspace without compile_commands.json includes a clear note when total == 0.
        let syms = registry.call_tool(
            "lsp_symbols",
            &json!({ "query": "main", "workspace": ws.display().to_string(), "language": "c" }),
        );
        assert!(!syms.is_error, "{}", syms.payload);
        if syms.payload["total"].as_u64() == Some(0) {
            assert!(
                syms.payload["note"]
                    .as_str()
                    .unwrap_or("")
                    .contains("compile_commands.json"),
                "{}",
                syms.payload
            );
        }

        registry.shutdown();
    }
}
