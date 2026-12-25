//! Tool catalogue: names, schemas and annotations.
//!
//! One catalogue serves two readers. `validate` uses it as written; `tools/list` sends a
//! projection without the keys below, which only the server needs (every byte of
//! `tools/list` is paid for in each agent session):
//!
//! * `minimum` / `maximum`: enforced here with an explicit error;
//! * `x-alias`: older parameter names, still accepted;
//! * `x-also`: extra accepted values besides `enum`;
//! * `x-hidden`: accepted parameter that is not advertised.

use std::sync::OnceLock;

use super::*;

const SERVER_ONLY_KEYS: &[&str] = &["minimum", "maximum", "x-alias", "x-also", "x-hidden"];
const MAX_TIMEOUT_SECS: u64 = 1800;

/// What a tool may do, for clients deciding what needs confirmation.
enum Effect {
    /// Reads only. (Rust `lsp_*` calls still make rust-analyzer run build scripts and
    /// proc-macros unless `ANVIL_UNTRUSTED` is set; the README and instructions say so.)
    Read,
    /// Edits source files in place.
    Edit,
    /// Runs project code, or tools driven by project files, that can do anything.
    Execute,
}

fn annotations(effect: Effect) -> Value {
    match effect {
        Effect::Read => json!({ "readOnlyHint": true, "openWorldHint": false }),
        Effect::Edit => json!({ "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false }),
        Effect::Execute => json!({ "readOnlyHint": false, "destructiveHint": true, "openWorldHint": true }),
    }
}

fn typed(kind: &str, description: &str) -> Value {
    if description.is_empty() {
        json!({ "type": kind })
    } else {
        json!({ "type": kind, "description": description })
    }
}

fn string(description: &str) -> Value {
    typed("string", description)
}

fn flag(description: &str) -> Value {
    typed("boolean", description)
}

fn strings(description: &str) -> Value {
    let mut v = json!({ "type": "array", "items": { "type": "string" } });
    if !description.is_empty() {
        v["description"] = json!(description);
    }
    v
}

fn integer(description: &str, minimum: u64) -> Value {
    let mut v = typed("integer", description);
    v["minimum"] = json!(minimum);
    v
}

fn one_of(values: &[&str], description: &str) -> Value {
    let mut v = json!({ "type": "string", "enum": values });
    if !description.is_empty() {
        v["description"] = json!(description);
    }
    v
}

/// Attach a server-only key.
fn with(mut prop: Value, key: &str, value: Value) -> Value {
    prop[key] = value;
    prop
}

fn hidden(prop: Value) -> Value {
    with(prop, "x-hidden", json!(true))
}

fn timeout(default_secs: u64) -> Value {
    with(
        integer(&format!("Default {default_secs}, max {MAX_TIMEOUT_SECS}."), 1),
        "maximum",
        json!(MAX_TIMEOUT_SECS),
    )
}

fn env() -> Value {
    json!({ "type": "object", "additionalProperties": { "type": "string" } })
}

fn verbose() -> Value {
    flag("More output.")
}

fn limit() -> Value {
    integer("Default 50, max 200.", 1)
}

fn position_props() -> Value {
    json!({
        "file": string(""),
        "line": integer("", 1),
        "symbol": string("Identifier on `line`."),
        "col": integer("Instead of `symbol`.", 1),
        "occurrence": integer("Which match of `symbol`.", 1)
    })
}

fn build_props() -> Value {
    json!({
        "workspace": string(""),
        "build_system": one_of(&["auto", "cmake", "meson", "make"], ""),
        "compiler": with(one_of(&["clang", "gcc"], ""), "x-also", json!(["clang++", "g++"])),
        "sanitizers": strings("address, undefined, leak, thread, memory."),
        "build_dir": string("Default `build`, or `build-san` with sanitizers."),
        "build_type": string("Default: the configured one, else Debug (CMake) or the project's (Meson). Sets -O for `files`."),
        "static_link": flag(""),
        "reconfigure": flag("")
    })
}

fn merge(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

fn tool(name: &str, description: &str, effect: Effect, properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    json!({
        "name": name,
        "description": description,
        "annotations": annotations(effect),
        "inputSchema": schema
    })
}

/// Declare that the tool takes no other parameter. The server rejects unknown names for every
/// tool, with a better message; the declaration only goes where a strict client gains from it
/// (tools that run programs) and no undeclared alias would be refused.
fn closed(mut tool: Value) -> Value {
    tool["inputSchema"]["additionalProperties"] = json!(false);
    tool
}

/// Every tool with its full schema, server-only keys included.
pub(super) fn catalogue() -> &'static [Value] {
    static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
    TOOLS.get_or_init(build_catalogue)
}

/// `properties` and `required` of one tool.
pub(super) fn input_schema(name: &str) -> Option<&'static Value> {
    catalogue()
        .iter()
        .find(|t| t["name"] == name)
        .map(|t| &t["inputSchema"])
}

fn build_catalogue() -> Vec<Value> {
    vec![
        tool(
            "anvil_doctor",
            "Check installed compilers, debuggers, build tools and language servers, and agent setup.",
            Effect::Read,
            json!({
                "smoke_test": flag("Also compile and run C, C++, Rust and NASM samples."),
                "verbose": flag("Every tool version and path.")
            }),
            &[],
        ),
        tool(
            "rust_cargo",
            "Run Cargo: structured errors with fixes, test failures, built executables.",
            Effect::Execute,
            json!({
                "action": one_of(
                    &["check", "build", "test", "clippy", "doc", "fmt_check", "fmt"],
                    "`fmt` rewrites files."
                ),
                "workspace": string("Dir with Cargo.toml."),
                "release": flag(""),
                "package": string(""),
                "test_filter": with(string("A filter that matches no test fails."), "x-alias", json!(["filter"])),
                "extra_args": strings("e.g. --features x."),
                "env": env(),
                "timeout_secs": timeout(180),
                "verbose": verbose()
            }),
            &["action"],
        ),
        tool(
            "cc_build",
            "Build C/C++/NASM: `files` compiles them directly; without it, builds the CMake, Meson or Make project. Refreshes clangd.",
            Effect::Execute,
            merge(
                json!({
                    "files": strings("Sources of one program."),
                    "file": hidden(string("")),
                    "output": string("Default: source path without extension; never replaces a non-ELF file.")
                }),
                merge(
                    build_props(),
                    json!({
                        "target": string(""),
                        "extra_args": strings("Compiler flags with `files`, else build-system flags."),
                        "env": env(),
                        "timeout_secs": timeout(180),
                        "verbose": verbose()
                    }),
                ),
            ),
            &[],
        ),
        tool(
            "cc_test",
            "Build and run CTest, Meson or Make tests. Zero tests run is a failure.",
            Effect::Execute,
            merge(
                build_props(),
                json!({
                    "filter": with(string("Test name or regex."), "x-alias", json!(["test_filter"])),
                    "build": flag("Default true."),
                    "extra_args": strings("Test runner flags, e.g. -j4; -D... and --preset go to configure."),
                    "env": env(),
                    "timeout_secs": timeout(180),
                    "verbose": verbose()
                }),
            ),
            &[],
        ),
        tool(
            "cc_lint_format",
            "Run clang-format or clang-tidy on files.",
            Effect::Edit,
            json!({
                "tool": one_of(&["clang-format", "clang-tidy"], ""),
                "mode": one_of(&["check", "fix"], "Default check; `fix` rewrites files."),
                "files": strings(""),
                "file": hidden(string("")),
                "workspace": string(""),
                "build_dir": string("Dir with compile_commands.json, if not auto-detected."),
                "extra_args": strings("e.g. -checks=..., -style=..."),
                "timeout_secs": timeout(120),
                "verbose": verbose()
            }),
            &["tool"],
        ),
        closed(tool(
            "run_program",
            "Run a program, optionally under valgrind (memory errors, leaks) or strace (failed syscalls). Decodes crash signals and sanitizer reports.",
            Effect::Execute,
            json!({
                "program": string(""),
                "args": strings(""),
                "workspace": string("Working dir."),
                "stdin": string(""),
                "env": env(),
                "runner": one_of(&["direct", "valgrind", "strace"], ""),
                "timeout_secs": timeout(30),
                "verbose": verbose()
            }),
            &["program"],
        )),
        closed(tool(
            "debug_run",
            "Run a program under LLDB/GDB until it stops: stop reason, bounded backtrace, variables. On timeout, shows where it was stuck.",
            Effect::Execute,
            json!({
                "program": string(""),
                "args": strings(""),
                "workspace": string("Working dir."),
                "stdin": string(""),
                "env": env(),
                "breakpoints": strings("`file:line` or function."),
                "commands": strings("Debugger commands to run at the stop."),
                "debugger": one_of(&["lldb", "gdb", "rust-lldb", "rust-gdb"], ""),
                "timeout_secs": timeout(60),
                "verbose": verbose()
            }),
            &["program"],
        )),
        tool(
            "lsp_diagnostics",
            "Language server diagnostics for one file. Build to confirm that a project compiles.",
            Effect::Read,
            json!({
                "file": string(""),
                "limit": integer("Default 30, max 200; errors first.", 1),
                "wait_ms": with(integer("Default 15000 Rust, 8000 C/C++.", 0), "maximum", json!(120_000)),
                "verbose": verbose()
            }),
            &["file"],
        ),
        tool(
            "lsp_hover",
            "Type and docs of a symbol.",
            Effect::Read,
            merge(
                position_props(),
                json!({
                    "expand_macro": flag("Expand the Rust macro instead."),
                    "verbose": verbose()
                }),
            ),
            &["file", "line"],
        ),
        tool(
            "lsp_definition",
            "Go to definition.",
            Effect::Read,
            position_props(),
            &["file", "line"],
        ),
        tool(
            "lsp_implementation",
            "Implementations of a trait, virtual method or type.",
            Effect::Read,
            merge(position_props(), json!({ "limit": limit() })),
            &["file", "line"],
        ),
        tool(
            "lsp_type_definition",
            "Go to the definition of an expression's type.",
            Effect::Read,
            position_props(),
            &["file", "line"],
        ),
        tool(
            "lsp_references",
            "All uses of a symbol.",
            Effect::Read,
            merge(
                position_props(),
                json!({
                    "include_declaration": flag("Default true."),
                    "limit": limit()
                }),
            ),
            &["file", "line"],
        ),
        tool(
            "lsp_call_hierarchy",
            "Callers and/or callees of a function.",
            Effect::Read,
            merge(
                position_props(),
                json!({
                    "direction": with(
                        one_of(&["incoming", "outgoing", "both"], "Default incoming (callers)."),
                        "x-also",
                        json!(["in", "callers", "out", "callees", "all"])
                    ),
                    "include_external": flag("Include stdlib/deps."),
                    "verbose": verbose()
                }),
            ),
            &["file", "line"],
        ),
        tool(
            "lsp_symbols",
            "Symbols of `file` (`query` filters them), or workspace search by `query`.",
            Effect::Read,
            json!({
                "file": string(""),
                "query": string(""),
                "workspace": string(""),
                "language": with(
                    one_of(&["rust", "c", "cpp"], ""),
                    "x-also",
                    json!(["rs", "rust-analyzer", "cc", "c++", "cxx", "clangd"])
                ),
                "include_external": flag("Include system headers/deps."),
                "limit": limit()
            }),
            &[],
        ),
        tool(
            "lsp_rename",
            "Rename a symbol across the project and write the files; `apply: false` (or `dry_run: true`) only previews. Refuses unsafe edits. Fix any `leftovers` by hand.",
            Effect::Edit,
            merge(
                position_props(),
                json!({
                    "new_name": string(""),
                    "apply": flag("Default true."),
                    "verbose": flag("List every edit.")
                }),
            ),
            &["file", "line", "new_name"],
        ),
        tool(
            "lsp_code_actions",
            "List quick fixes and refactorings; pass `action_index` or `title` to apply one.",
            Effect::Edit,
            merge(
                position_props(),
                json!({
                    "end_line": integer("", 1),
                    "end_col": integer("Exclusive.", 1),
                    "action_index": with(integer("0-based.", 0), "x-alias", json!(["apply"])),
                    "title": string("Exact or substring.")
                }),
            ),
            &["file", "line"],
        ),
        tool("skill_list", "List the coding guides.", Effect::Read, json!({}), &[]),
        tool(
            "skill_read",
            "Read a coding guide.",
            Effect::Read,
            json!({ "name": string("e.g. rust-systems, c-modern.") }),
            &["name"],
        ),
    ]
}

impl ToolRegistry {
    /// MCP `tools/list` definitions: the catalogue without its server-only keys.
    pub fn list_tools(&self) -> Vec<Value> {
        let mut tools = catalogue().to_vec();
        for tool in &mut tools {
            let Some(props) = tool["inputSchema"]["properties"].as_object_mut() else {
                continue;
            };
            props.retain(|_, p| p.get("x-hidden").is_none());
            for prop in props.values_mut().filter_map(Value::as_object_mut) {
                prop.retain(|k, _| !SERVER_ONLY_KEYS.contains(&k.as_str()));
            }
        }
        tools
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    fn wire() -> Vec<Value> {
        let tmp = tempfile::tempdir().unwrap();
        ToolRegistry::new(
            AnvilLayout::new(tmp.path().join("anvil")),
            tmp.path().join("anvil-unix"),
            tmp.path().to_path_buf(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        )
        .list_tools()
    }

    #[test]
    fn tools_list_is_lean_and_hides_server_only_keys() {
        let tools = wire();
        assert_eq!(tools.len(), 19);
        let text = serde_json::to_string(&tools).unwrap();
        // 0.1.2 sent 17,744 bytes. Stay at least 25% below that.
        assert!(text.len() <= 13_308, "tools/list grew to {} bytes", text.len());
        for key in SERVER_ONLY_KEYS {
            assert!(!text.contains(&format!("\"{key}\"")), "{key} leaked into tools/list");
        }
    }

    #[test]
    fn annotations_do_not_promise_safety_for_tools_that_run_or_rewrite_code() {
        let tools = wire();
        let hints = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap()["annotations"].clone();
        for name in ["rust_cargo", "cc_build", "cc_test", "run_program", "debug_run"] {
            assert_eq!(hints(name)["destructiveHint"], true, "{name}");
            assert_eq!(hints(name)["openWorldHint"], true, "{name}");
        }
        for name in ["cc_lint_format", "lsp_rename", "lsp_code_actions"] {
            assert_eq!(hints(name)["readOnlyHint"], false, "{name}");
            assert_eq!(hints(name)["destructiveHint"], true, "{name}");
        }
        assert_eq!(hints("lsp_hover")["readOnlyHint"], true);
    }

    /// Arguments are validated against the schema, so a handler that reads a parameter the
    /// schema does not declare would never receive it.
    #[test]
    fn every_parameter_a_handler_reads_is_declared() {
        let mut checked = 0;
        for source in [include_str!("mod.rs"), include_str!("lsp.rs")] {
            for body in source.split("fn call_").skip(1) {
                let Some(tool) = body.split('(').next() else { continue };
                let Some(schema) = input_schema(tool) else { continue };
                let body = body.split("\n    }\n").next().unwrap_or(body);
                for found in body.split("(args, \"").chain(body.split("args.get(\"")).skip(1) {
                    let key = found.split('"').next().unwrap_or_default();
                    if key.is_empty() || !key.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                        continue;
                    }
                    let declared = schema["properties"].as_object().unwrap().iter().any(|(name, prop)| {
                        name == key || prop["x-alias"].as_array().is_some_and(|a| a.iter().any(|v| v == key))
                    });
                    assert!(
                        declared || key == "verbose",
                        "{tool} reads `{key}`, missing from its schema"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 40, "the scan found only {checked} parameters");
    }
}
