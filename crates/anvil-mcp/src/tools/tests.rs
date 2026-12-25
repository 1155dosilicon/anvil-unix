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
    assert!(bad_apply.payload["error"]
        .as_str()
        .unwrap()
        .contains("expected an integer"));

    let both_idx = registry.call_tool(
        "lsp_code_actions",
        &json!({ "file": "main.rs", "line": 1, "col": 1, "action_index": 0, "apply": 1 }),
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
        list_json.len() <= 13_308,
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
        eprintln!("skipped: needs clangd and its build tools");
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

    // 7b. `lsp_call_hierarchy` with `direction: "both"` on clangd: newer versions return callees, older ones a note.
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
        ch_both.payload["outgoing"].as_array().is_some_and(|a| !a.is_empty())
            || ch_both.payload["note"].as_str().unwrap_or("").contains("outgoingCalls"),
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
        eprintln!("skipped: needs rust-analyzer and its build tools");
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
        eprintln!("skipped: needs clangd and its build tools");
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
