//! `lsp_*` tool handlers.

use super::*;

/// Serialize a [`LocationItem`] compactly: omit `end_line`/`end_col` on single-line spans
/// and optionally omit `file` when it duplicates the enclosing parent's file.
pub(super) fn compact_location(loc: &LocationItem, omit_file: Option<&Path>) -> Value {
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

pub(super) fn compact_locations(locations: &[LocationItem]) -> Vec<Value> {
    locations.iter().map(|l| compact_location(l, None)).collect()
}

pub(super) fn compact_call_hierarchy_entry(entry: &CallHierarchyEntry, enclosing_file: &Path) -> Value {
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

pub(super) fn compact_doc_symbol(sym: &mut SymbolItem) {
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
pub(super) fn filter_doc_symbols(symbols: Vec<SymbolItem>, query: &str) -> Vec<SymbolItem> {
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

pub(super) struct RankedSymbols {
    pub(super) symbols: Vec<anvil_lsp::SymbolItem>,
    /// Matches outside the workspace that were left out.
    pub(super) external_omitted: usize,
}

/// Normalized POSIX path key for prefix comparisons.
pub(super) fn path_key(p: &Path) -> String {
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
pub(super) fn rank_workspace_symbols(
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

impl ToolRegistry {
    /// Add `indexing` + `note` to an LSP payload while the server is still loading.
    pub(super) fn annotate_busy(&self, mut payload: Value, busy: Option<String>, empty: bool) -> Value {
        if let Some(reason) = busy {
            payload["indexing"] = json!(reason);
            if empty {
                payload["note"] = json!("the language server has not finished loading; this empty result may be wrong, call again in a few seconds");
            }
        }
        payload
    }

    pub(super) fn resolve_position(&self, args: &Value) -> Result<(PathBuf, u32, u32), String> {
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

    pub(super) fn call_lsp_diagnostics(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_hover(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_definition(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_implementation(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_type_definition(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_references(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_call_hierarchy(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_symbols(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_rename(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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

    pub(super) fn call_lsp_code_actions(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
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
}

/// Truncate an oversized macro expansion at a UTF-8 newline boundary; returns `true` if cut.
pub(super) fn truncate_expansion(text: &mut String, max_bytes: usize) -> bool {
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
