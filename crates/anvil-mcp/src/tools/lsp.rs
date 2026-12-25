//! `lsp_*` tool handlers.

use super::*;

use anvil_lsp::{outside_cargo_project, resolve_symbol, DiagnosticItem};

/// Default diagnostics kept (errors first), and the ceiling of an explicit `limit`.
const DEFAULT_DIAGNOSTICS_LIMIT: usize = 30;
/// Longest diagnostic message and number of related locations kept (unless verbose).
const MAX_DIAGNOSTIC_CHARS: usize = 600;
const MAX_DIAGNOSTIC_RELATED: usize = 4;
/// Hover text kept: default and verbose.
const MAX_HOVER_BYTES: (usize, usize) = (2_000, 16_000);
/// Macro expansion ceiling with `verbose: true`.
const MAX_VERBOSE_EXPANSION_BYTES: usize = 64_000;
/// Callers/callees listed per direction, and call sites listed for each one: default and verbose.
const MAX_CALLS: (usize, usize) = (30, 200);
const MAX_CALL_SITES: (usize, usize) = (5, 50);
/// Ceiling for one list in a payload: default and verbose.
const MAX_LIST_BYTES: (usize, usize) = (12_000, 48_000);
/// Changed files listed by `lsp_rename` / `lsp_code_actions`.
const MAX_LISTED_CHANGES: usize = 40;

fn pick(limits: (usize, usize), verbose: bool) -> usize {
    if verbose {
        limits.1
    } else {
        limits.0
    }
}

/// Append `note` to the payload's `note`.
fn add_note(payload: &mut Value, note: &str) {
    let joined = match payload.get("note").and_then(Value::as_str) {
        Some(old) => format!("{old}; {note}"),
        None => note.to_string(),
    };
    payload["note"] = json!(joined);
}

/// Keep the leading items that fit in `max_bytes` of JSON (always at least one).
fn fit_list(items: &mut Vec<Value>, max_bytes: usize) {
    let mut used = 0;
    let fits = items
        .iter()
        .take_while(|v| {
            used += v.to_string().len() + 1;
            used <= max_bytes
        })
        .count();
    items.truncate(fits.max(1));
}

/// Cut `text` to about `max_bytes` at a line end; returns the number of bytes left out.
fn clip_text(text: &mut String, max_bytes: usize) -> usize {
    if text.len() <= max_bytes {
        return 0;
    }
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let cut = text[..cut].rfind('\n').filter(|&nl| nl >= cut / 2).unwrap_or(cut);
    let omitted = text.len() - cut;
    text.truncate(cut);
    omitted
}

/// Diagnostics worth an agent's context: errors first, without the `hint` entries
/// rust-analyzer adds to point back at another diagnostic (their text is in its `related`)
/// and without exact repetitions.
pub(super) fn select_diagnostics(items: Vec<DiagnosticItem>) -> Vec<DiagnosticItem> {
    let mut out: Vec<DiagnosticItem> = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    // rust-analyzer and rustc report many errors twice, on the same line with the same code.
    let from_rustc: std::collections::HashSet<(u32, Option<String>)> = items
        .iter()
        .filter(|d| d.source.as_deref() == Some("rustc") && d.severity != "hint")
        .map(|d| (d.line, d.code.clone()))
        .collect();
    for d in items {
        if d.source.as_deref() == Some("rust-analyzer")
            && d.code.is_some()
            && from_rustc.contains(&(d.line, d.code.clone()))
        {
            continue;
        }
        let pointer = d.severity == "hint"
            && !d.related.is_empty()
            && d.related.iter().all(|r| r.ends_with(": original diagnostic"));
        if !pointer && seen.insert((d.line, d.col, d.severity.clone(), d.code.clone(), d.message.clone())) {
            out.push(d);
        }
    }
    let rank = |d: &DiagnosticItem| match d.severity.as_str() {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 3,
    };
    out.sort_by_key(|d| (rank(d), d.line, d.col));
    out
}

fn compact_diagnostic(d: &mut DiagnosticItem) -> bool {
    let mut cut = false;
    if d.message.chars().count() > MAX_DIAGNOSTIC_CHARS {
        d.message = d.message.chars().take(MAX_DIAGNOSTIC_CHARS - 1).chain(['…']).collect();
        cut = true;
    }
    if d.related.len() > MAX_DIAGNOSTIC_RELATED {
        d.related.truncate(MAX_DIAGNOSTIC_RELATED);
        cut = true;
    }
    cut
}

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

pub(super) fn compact_call_hierarchy_entry(
    entry: &CallHierarchyEntry,
    enclosing_file: &Path,
    max_sites: usize,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("item".into(), json!(entry.item));
    if !entry.call_sites.is_empty() {
        let sites: Vec<Value> = entry
            .call_sites
            .iter()
            .take(max_sites)
            .map(|s| compact_location(s, Some(enclosing_file)))
            .collect();
        obj.insert("call_sites".into(), Value::Array(sites));
        if entry.call_sites.len() > max_sites {
            obj.insert("call_sites_total".into(), json!(entry.call_sites.len()));
        }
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
                add_note(&mut payload, "the language server has not finished loading; this empty result may be wrong, call again in a few seconds");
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

    /// When `symbol` is only part of an identifier on `line`, the identifier it was matched to.
    fn partial_symbol(&self, args: &Value, path: &Path, line: u32) -> Option<(String, String)> {
        let symbol = str_arg(args, "symbol")?;
        let found = resolve_symbol(path, line, symbol, u32_arg(args, "occurrence"), u32_arg(args, "col")).ok()?;
        found.part_of.map(|whole| (symbol.to_string(), whole))
    }

    /// Edits need the exact name: a mistyped one must not change another symbol.
    fn require_whole_symbol(&self, args: &Value, path: &Path, line: u32) -> Result<(), String> {
        match self.partial_symbol(args, path, line) {
            None => Ok(()),
            Some((symbol, whole)) => Err(format!(
                "`{symbol}` is not an identifier on {}:{line}, only part of `{whole}`; pass the whole name",
                path.display()
            )),
        }
    }

    /// Notes every position query shares: server still loading, symbol matched by a part of
    /// its name.
    fn finish_position(
        &self,
        payload: Value,
        args: &Value,
        (path, line): (&Path, u32),
        empty: bool,
        ctx: &CallContext,
    ) -> ToolCallOutcome {
        let busy = self.lsp.busy(path);
        let unlinked = (empty && busy.is_none())
            .then(|| self.lsp.unlinked_note(path, Some(&ctx.cancel)))
            .flatten();
        let mut payload = self.annotate_busy(payload, busy, empty);
        if let Some(why) = unlinked {
            add_note(&mut payload, why);
        }
        if let Some((symbol, whole)) = self.partial_symbol(args, path, line) {
            add_note(
                &mut payload,
                &format!("`{symbol}` is only part of a name on this line; this answers for `{whole}`"),
            );
        }
        ToolCallOutcome::ok(payload)
    }

    /// [`Self::finish_position`] for answers that span the whole project.
    fn finish_cross_file(
        &self,
        mut payload: Value,
        args: &Value,
        (path, line, col): (&Path, u32, u32),
        empty: bool,
        ctx: &CallContext,
    ) -> ToolCallOutcome {
        if let Some(why) = self.lsp.cross_file_note(path, line, col, Some(&ctx.cancel)) {
            payload["complete"] = json!(false);
            add_note(&mut payload, &why);
        }
        self.finish_position(payload, args, (path, line), empty, ctx)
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
                let mut items = select_diagnostics(res.items);
                let errors = items.iter().filter(|d| d.severity == "error").count();
                let warnings = items.iter().filter(|d| d.severity == "warning").count();
                let count = items.len();
                let mut truncated = false;
                items.truncate(limit_arg(args, DEFAULT_DIAGNOSTICS_LIMIT));
                if !ctx.verbose {
                    for d in &mut items {
                        truncated |= compact_diagnostic(d);
                    }
                }
                let mut shown: Vec<Value> = items.iter().map(|d| json!(d)).collect();
                if !shown.is_empty() {
                    fit_list(
                        &mut shown,
                        pick(MAX_LIST_BYTES, ctx.verbose || args.get("limit").is_some()),
                    );
                }
                let mut payload = json!({
                    "ok": true,
                    "file": path,
                    "complete": res.complete,
                    "count": count,
                    "error_count": errors,
                    "warning_count": warnings,
                });
                if truncated || shown.len() < count {
                    payload["truncated"] = json!(true);
                }
                if shown.len() < count {
                    payload["omitted"] = json!(count - shown.len());
                }
                payload["diagnostics"] = Value::Array(shown);
                match res.problem {
                    Some(why) => {
                        let in_cargo =
                            LanguageKind::from_path(&path) == Some(LanguageKind::Rust) && !outside_cargo_project(&path);
                        let confirm = if in_cargo {
                            " (rust_cargo check shows the full output)"
                        } else {
                            ""
                        };
                        payload["note"] = json!(format!("{why}{confirm}"));
                        return ToolCallOutcome::ok(payload);
                    }
                    None if !res.complete => {
                        payload["note"] = json!("the language server was still analysing when the wait ended; the list may be incomplete or out of date, call again (or pass a larger wait_ms)");
                    }
                    None if errors == 0 && is_cplusplus(&path) => {
                        payload["note"] = json!(
                            "errors inside templates and function bodies of included headers are not reported here; cc_build confirms that it compiles"
                        );
                    }
                    None => {}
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
                        let max = pick((MAX_MACRO_EXPANSION_BYTES, MAX_VERBOSE_EXPANSION_BYTES), ctx.verbose);
                        if truncate_expansion(&mut m.expansion, max) {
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
                    if empty && self.lsp.busy(&path).is_none() {
                        let derive = anvil_lsp::read_line_snippet(&path, line).is_some_and(|l| l.contains("derive"));
                        payload["note"] = json!(if derive {
                            "rust-analyzer does not expand built-in derives (Debug, Clone, ...); `cargo expand` does, if installed"
                        } else {
                            "no macro call to expand here: point `symbol` at the macro name, e.g. `vec` in `vec![1]`"
                        });
                    }
                    self.finish_position(payload, args, (&path, line), empty, ctx)
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        match self.lsp.hover_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(mut hover) => {
                let empty = hover.is_none();
                let mut omitted = 0;
                if let Some(h) = &mut hover {
                    omitted = clip_text(&mut h.contents, pick(MAX_HOVER_BYTES, ctx.verbose));
                    if omitted > 0 {
                        // Close a code block cut in the middle.
                        if h.contents.matches("```").count() % 2 == 1 {
                            h.contents.push_str("\n```");
                        }
                        h.contents.push_str(&format!("\n… {omitted} more bytes"));
                        if !ctx.verbose {
                            h.contents.push_str(" (verbose: true)");
                        }
                    }
                }
                let mut payload = json!({ "ok": true, "file": path, "line": line, "col": col, "hover": hover });
                if omitted > 0 {
                    payload["truncated"] = json!(true);
                }
                self.finish_position(payload, args, (&path, line), empty, ctx)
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
                self.finish_position(payload, args, (&path, line), total == 0, ctx)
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
                self.finish_cross_file(payload, args, (&path, line, col), total == 0, ctx)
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
                self.finish_position(payload, args, (&path, line), total == 0, ctx)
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
                self.finish_cross_file(payload, args, (&path, line, col), total == 0, ctx)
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
                let mut truncated = false;
                for (key, entries) in [("incoming", &res.incoming), ("outgoing", &res.outgoing)] {
                    if entries.is_empty() {
                        continue;
                    }
                    let max_sites = pick(MAX_CALL_SITES, ctx.verbose);
                    let mut listed: Vec<Value> = entries
                        .iter()
                        .take(pick(MAX_CALLS, ctx.verbose))
                        .map(|e| {
                            // Call sites are in the caller's file.
                            let file = if key == "incoming" {
                                &e.item.file
                            } else {
                                &res.target.file
                            };
                            truncated |= e.call_sites.len() > max_sites;
                            compact_call_hierarchy_entry(e, file, max_sites)
                        })
                        .collect();
                    fit_list(&mut listed, pick(MAX_LIST_BYTES, ctx.verbose));
                    if listed.len() < entries.len() {
                        truncated = true;
                        payload[format!("{key}_total")] = json!(entries.len());
                    }
                    payload[key] = Value::Array(listed);
                }
                if truncated {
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
                self.finish_cross_file(payload, args, (&path, line, col), empty, ctx)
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
                self.finish_cross_file(payload, args, (&path, line, col), true, ctx)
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
            Ok(found) => {
                let ranked = rank_workspace_symbols(found.symbols, query, &ws, include_external);
                let total = ranked.symbols.len();
                let mut symbols = ranked.symbols;
                let truncated = total > limit || found.capped;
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
                if found.capped {
                    add_note(
                        &mut payload,
                        "the language server stopped at its limit, so the real total is higher: use a longer query",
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
        if let Err(e) = self.require_whole_symbol(args, &path, line) {
            return ToolCallOutcome::err(e);
        }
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
                cap_changes(&mut payload);
                payload["summary"] = json!(format!(
                    "{} {} edit(s) in {files} file(s){}",
                    if outcome.applied { "applied" } else { "planned" },
                    outcome.total_edits,
                    match (outcome.complete, outcome.applied) {
                        (true, _) => "",
                        (false, true) => " (written, but uses may remain: see `leftovers`; do not call again)",
                        (false, false) => " (incomplete, nothing written: see `note`)",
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
        if let Err(e) = self.require_whole_symbol(args, &path, line) {
            return ToolCallOutcome::err(e);
        }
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
                cap_changes(&mut payload);
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }
}

/// C++ (not C) file, where most errors hide in templates.
fn is_cplusplus(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx"
        )
    })
}

/// Limit the listed files of an edit; the total stays visible.
fn cap_changes(payload: &mut Value) {
    if let Some(changes) = payload.get_mut("changes").and_then(Value::as_array_mut) {
        if changes.len() > MAX_LISTED_CHANGES {
            let omitted = changes.len() - MAX_LISTED_CHANGES;
            changes.truncate(MAX_LISTED_CHANGES);
            payload["changes_omitted"] = json!(omitted);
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

#[cfg(test)]
mod lsp_tests {
    use super::*;

    fn registry(ws: &Path) -> ToolRegistry {
        ToolRegistry::new(
            AnvilLayout::new(ws.join("anvil")),
            ws.join("anvil-unix"),
            ws.to_path_buf(),
            EnvMode::Sandbox(ws.join("sandbox")),
        )
    }

    fn diagnostic(line: u32, severity: &str, source: &str, message: &str, related: &[&str]) -> DiagnosticItem {
        DiagnosticItem {
            line,
            col: 1,
            end_line: line,
            end_col: 2,
            severity: severity.into(),
            code: Some("E0308".into()),
            source: Some(source.into()),
            message: message.into(),
            related: related.iter().map(|r| r.to_string()).collect(),
            fixes: Vec::new(),
        }
    }

    #[test]
    fn diagnostics_put_errors_first_without_echoes() {
        let items = vec![
            diagnostic(9, "warning", "rustc", "unused", &[]),
            diagnostic(
                5,
                "hint",
                "rustc",
                "expected due to this",
                &["/a.rs:5:9: original diagnostic"],
            ),
            diagnostic(
                5,
                "error",
                "rustc",
                "mismatched types",
                &["/a.rs:5:1: expected due to this"],
            ),
            diagnostic(5, "error", "rust-analyzer", "expected i32, found &str", &[]),
            diagnostic(5, "error", "rustc", "mismatched types", &[]),
            diagnostic(2, "hint", "rust-analyzer", "a real hint", &[]),
        ];
        let kept: Vec<(u32, String)> = select_diagnostics(items)
            .into_iter()
            .map(|d| (d.line, d.severity))
            .collect();
        assert_eq!(kept, [(5, "error".into()), (9, "warning".into()), (2, "hint".into())]);
    }

    #[test]
    fn size_limits_cut_at_safe_places() {
        let mut text = format!("fn f()\n{}", "é".repeat(100));
        assert_eq!(clip_text(&mut text.clone(), 1_000), 0);
        let total = text.len();
        let omitted = clip_text(&mut text, 50);
        assert_eq!(text.len() + omitted, total);
        let mut list: Vec<Value> = (0..100).map(|i| json!({ "line": i })).collect();
        fit_list(&mut list, 100);
        assert!(list.len() > 1 && json!(list).to_string().len() <= 102, "{list:?}");
        fit_list(&mut list, 1);
        assert_eq!(list.len(), 1, "never empty");
        let mut payload = json!({ "changes": vec![1; MAX_LISTED_CHANGES + 3] });
        cap_changes(&mut payload);
        assert_eq!(payload["changes_omitted"], 3);
    }

    #[test]
    fn edits_refuse_a_partial_symbol_name() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.c"), "int soma(void);\n").unwrap();
        let reg = registry(tmp.path());
        for (tool, extra) in [
            ("lsp_rename", json!({ "new_name": "x" })),
            ("lsp_code_actions", json!({})),
        ] {
            let mut args = json!({ "file": "a.c", "line": 1, "symbol": "som" });
            for (k, v) in extra.as_object().unwrap() {
                args[k] = v.clone();
            }
            let out = reg.call_tool(tool, &args);
            assert!(out.is_error, "{}", out.payload);
            assert!(
                out.payload["error"].as_str().unwrap().contains("only part of `soma`"),
                "{}",
                out.payload
            );
        }
    }

    #[test]
    fn live_clangd_totals_are_real_or_marked_as_partial() {
        if anvil_core::tools::find_tool("clangd").is_none() {
            eprintln!("skipped: clangd not installed");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let errors: String = (0..35).map(|i| format!("  x{i} = 1;\n")).collect();
        let text = format!("int main(void) {{\n{errors}}}\n");
        for dir in ["loose", "built"] {
            std::fs::create_dir(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("e.c"), &text).unwrap();
        }
        let built = root.join("built");
        let db = json!([{ "directory": built, "file": "e.c", "command": "cc -c e.c" }]);
        std::fs::write(built.join("compile_commands.json"), db.to_string()).unwrap();
        let ask = |dir: &Path| {
            let reg = registry(dir);
            let args = json!({ "file": "e.c", "limit": 200, "wait_ms": 60_000 });
            let out = reg.call_tool("lsp_diagnostics", &args).payload;
            reg.shutdown();
            assert!(!out.to_string().contains("stopping now"), "{out}");
            out
        };
        let out = ask(&root.join("loose"));
        assert_eq!(
            (&out["complete"], &out["error_count"]),
            (&json!(true), &json!(35)),
            "{out}"
        );
        // The project's own flags apply: clang stops early, and the answer says so.
        let out = ask(&built);
        assert_eq!(out["complete"], false, "{out}");
        assert_eq!(
            out["error_count"],
            out["diagnostics"].as_array().unwrap().len(),
            "{out}"
        );
        assert!(out["note"].as_str().unwrap().contains("minimums"), "{out}");
    }

    #[test]
    fn live_clangd_answers_are_bounded_and_say_what_is_missing() {
        if anvil_core::tools::find_tool("clangd").is_none() {
            eprintln!("skipped: clangd not installed");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut text = String::from("int soma(int a);\nint many(void) {\n");
        for i in 0..120 {
            text.push_str(&format!("  int unused{i}; soma({i});\n"));
        }
        text.push_str("  return 0;\n}\n");
        std::fs::write(tmp.path().join("a.c"), text).unwrap();
        std::fs::write(tmp.path().join("ok.cpp"), "int main() { return 0; }\n").unwrap();
        let reg = registry(tmp.path());

        let out = reg.call_tool("lsp_diagnostics", &json!({ "file": "a.c" })).payload;
        assert_eq!(
            (&out["count"], &out["omitted"], &out["truncated"]),
            (&json!(120), &json!(90), &json!(true))
        );
        assert_eq!(out["diagnostics"].as_array().unwrap().len(), 30);
        let out = reg
            .call_tool("lsp_diagnostics", &json!({ "file": "a.c", "limit": 200 }))
            .payload;
        assert!(out.get("truncated").is_none() && out["diagnostics"].as_array().unwrap().len() == 120);
        let out = reg.call_tool("lsp_diagnostics", &json!({ "file": "ok.cpp" })).payload;
        assert!(out["note"].as_str().unwrap().contains("template"), "{out}");

        let at = json!({ "file": "a.c", "line": 1, "symbol": "soma" });
        let out = reg.call_tool("lsp_call_hierarchy", &at).payload;
        let caller = &out["incoming"][0];
        assert_eq!(
            caller["call_sites"].as_array().unwrap().len(),
            MAX_CALL_SITES.0,
            "{out}"
        );
        assert_eq!(
            (&caller["call_sites_total"], &out["truncated"]),
            (&json!(120), &json!(true))
        );
        // No compilation database: callers in other files are unknown.
        assert_eq!(out["complete"], false, "{out}");
        assert!(out["note"].as_str().unwrap().contains("compile_commands.json"));

        let out = reg
            .call_tool("lsp_hover", &json!({ "file": "a.c", "line": 1, "symbol": "som" }))
            .payload;
        assert!(out["note"].as_str().unwrap().contains("answers for `soma`"), "{out}");
        reg.shutdown();
    }
}
