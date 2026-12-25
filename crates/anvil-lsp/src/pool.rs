//! Pool of lazy-started LSP clients keyed by `(LanguageKind, workspace_root)`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anvil_core::tools::{find_tool, tool_env_vars};

use serde::Serialize;
use serde_json::Value;

use crate::client::{parse_call_hierarchy_item, DiagnosticsResult, LspClient, ServerCommand};
use crate::edit::{
    apply_changes, describe_changes, edit_items, plan_workspace_edit, touched_files, EditItem, EditPolicy, FileChange,
};
use crate::error::{LspError, Result};
use crate::types::{
    attach_location_snippets, discover_workspace_root, read_line_snippet, CallDirection, CallHierarchyEntry,
    CallHierarchyResult, ExpandedMacro, HoverInfo, LanguageKind, LocationItem, SymbolItem,
};
use crate::uri::clean_posix_path;

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_REQ_TIMEOUT: Duration = Duration::from_secs(20);
// Returns as soon as clangd publishes; a cold parse of <iostream> alone takes 1-3 s.
const DEFAULT_DIAG_WAIT: Duration = Duration::from_millis(8_000);
const DEFAULT_RUST_DIAG_WAIT: Duration = Duration::from_millis(15_000);
/// Longest wait for a cold server to finish loading before a position query.
const DEFAULT_READY_WAIT: Duration = Duration::from_secs(15);
const MAX_LISTED_EDITS: usize = 100;
const MAX_CALL_HIERARCHY_ENTRIES: usize = 50;
/// How long to wait for clangd's background index to start after opening a first file.
const INDEX_START_GRACE: Duration = Duration::from_secs(3);

struct PoolEntry {
    client: Arc<LspClient>,
    /// For `clangd`, the `compile_commands.json` directory passed at spawn time.
    compile_commands_dir: Option<PathBuf>,
}

/// Result of [`LspPool::rename`].
#[derive(Debug, Clone, Serialize)]
pub struct RenameOutcome {
    pub applied: bool,
    /// `false` when the language server was still indexing the workspace: uses in
    /// files it has not indexed yet may be missing, so nothing was written.
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub total_edits: usize,
    pub changes: Vec<FileChange>,
    /// Individual edits (first 100), 1-based. Omitted after apply unless verbose.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<EditItem>,
}

/// One entry of [`LspPool::code_actions`].
#[derive(Debug, Clone, Serialize)]
pub struct CodeActionItem {
    pub index: usize,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub preferred: bool,
    /// Messages of the diagnostics this action fixes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<String>,
}

/// Result of [`LspPool::apply_code_action`].
#[derive(Debug, Clone, Serialize)]
pub struct CodeActionOutcome {
    pub title: String,
    pub applied: bool,
    pub changes: Vec<FileChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

fn action_title(a: &Value) -> &str {
    a.get("title").and_then(Value::as_str).unwrap_or("")
}

/// Collapse multiline LSP signatures into a compact single line (max 120 chars).
fn compact_detail(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 120 {
        collapsed
    } else {
        let head: String = collapsed.chars().take(119).collect();
        format!("{head}…")
    }
}

fn describe_action(index: usize, a: &Value) -> CodeActionItem {
    CodeActionItem {
        index,
        title: action_title(a).to_string(),
        kind: a
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        preferred: a.get("isPreferred").and_then(Value::as_bool).unwrap_or(false),
        fixes: a
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|d| {
                d.iter()
                    .filter_map(|x| x.get("message").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Manages live `rust-analyzer` and `clangd` instances across workspaces.
pub struct LspPool {
    default_workspace: Option<PathBuf>,
    overrides: HashMap<LanguageKind, ServerCommand>,
    clients: Mutex<HashMap<(LanguageKind, String), PoolEntry>>,
    idle_timeout: Duration,
    init_timeout: Duration,
    req_timeout: Duration,
    ready_wait: Duration,
}

impl LspPool {
    pub fn new(default_workspace: Option<PathBuf>) -> Self {
        Self {
            default_workspace,
            overrides: HashMap::new(),
            clients: Mutex::new(HashMap::new()),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            init_timeout: DEFAULT_INIT_TIMEOUT,
            req_timeout: DEFAULT_REQ_TIMEOUT,
            ready_wait: DEFAULT_READY_WAIT,
        }
    }

    /// Override the server command for a language (used in tests or custom setups).
    pub fn with_server_override(mut self, kind: LanguageKind, cmd: ServerCommand) -> Self {
        self.overrides.insert(kind, cmd);
        self
    }

    pub fn with_timeouts(mut self, init: Duration, req: Duration, idle: Duration) -> Self {
        self.init_timeout = init;
        self.req_timeout = req;
        self.idle_timeout = idle;
        self
    }

    /// Evict servers that have been idle longer than `idle_timeout` or have exited.
    pub fn evict_stale(&self) {
        let now = Instant::now();
        let stale: Vec<Arc<LspClient>> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<_> = map
                .iter()
                .filter(|(_, e)| {
                    !e.client.is_alive() || now.saturating_duration_since(e.client.last_used()) >= self.idle_timeout
                })
                .map(|(k, _)| k.clone())
                .collect();
            keys.iter().filter_map(|k| map.remove(k).map(|e| e.client)).collect()
        };
        // Shutting a server down can take a while: never do it while holding the map lock.
        for client in stale {
            client.shutdown();
        }
    }

    /// Shut down and remove any cached server of `kind` overlapping `workspace`
    /// (e.g. restarting `clangd` after `cc_build` generates or reconfigures `compile_commands.json`).
    pub fn invalidate(&self, kind: LanguageKind, workspace: &Path) -> usize {
        let target = pool_root_key(workspace);
        let target_slash = format!("{}/", target.trim_end_matches('/'));
        let removed: Vec<Arc<LspClient>> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<_> = map
                .keys()
                .filter(|(k, root)| {
                    if *k != kind {
                        return false;
                    }
                    let root_slash = format!("{}/", root.trim_end_matches('/'));
                    *root == target || root.starts_with(&target_slash) || target.starts_with(&root_slash)
                })
                .cloned()
                .collect();
            keys.iter().filter_map(|k| map.remove(k).map(|e| e.client)).collect()
        };
        let count = removed.len();
        for client in removed {
            client.shutdown();
        }
        count
    }

    /// Shut down every active language server cleanly.
    pub fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, e)| e.client).collect()
        };
        for client in clients {
            client.shutdown();
        }
    }

    pub fn diagnostics(&self, file: &Path, wait: Option<Duration>) -> Result<DiagnosticsResult> {
        self.diagnostics_with_cancel(file, wait, None)
    }

    pub fn diagnostics_with_cancel(
        &self,
        file: &Path,
        wait: Option<Duration>,
        cancel: Option<&AtomicBool>,
    ) -> Result<DiagnosticsResult> {
        check_cancel(cancel)?;
        let abs = resolve_file(file, self.default_workspace.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        let client = self.client_for(kind, &root)?;
        let default_wait = match kind {
            LanguageKind::Rust => DEFAULT_RUST_DIAG_WAIT,
            LanguageKind::Cpp => DEFAULT_DIAG_WAIT,
        };
        client.diagnostics_with_cancel(&abs, wait.unwrap_or(default_wait), cancel)
    }

    /// Why the language server for `file` cannot answer completely yet (`None` = ready
    /// or not started). Never starts a server.
    pub fn busy(&self, file: &Path) -> Option<String> {
        let abs = resolve_file(file, self.default_workspace.as_deref()).ok()?;
        let (kind, root) = self.classify_file(&abs).ok()?;
        self.existing_client(kind, &root)?.busy()
    }

    /// [`Self::busy`] for a workspace-wide query.
    pub fn busy_workspace(&self, workspace: Option<&Path>, language_hint: Option<LanguageKind>) -> Option<String> {
        let (kind, root) = self.workspace_target(workspace, language_hint).ok()?;
        self.existing_client(kind, &root)?.busy()
    }

    /// True when the resolved workspace is C/C++ (`clangd`) and has no `compile_commands.json`
    /// (so workspace-wide symbol indexing has no compilation database).
    pub fn missing_compile_db_workspace(&self, workspace: Option<&Path>, language_hint: Option<LanguageKind>) -> bool {
        let Ok((kind, root)) = self.workspace_target(workspace, language_hint) else {
            return false;
        };
        kind == LanguageKind::Cpp && find_compile_commands_dir(&root).is_none()
    }

    /// Wait (bounded) for the server to finish loading before position queries, so a
    /// cold rust-analyzer does not answer `null`.
    fn settle(&self, client: &LspClient, cross_file: bool, cancel: Option<&AtomicBool>) -> Result<()> {
        let budget = match (client.kind(), cross_file) {
            (LanguageKind::Rust, _) => self.ready_wait,
            // clangd answers single-file queries from the AST; cross-file ones need the index.
            (LanguageKind::Cpp, true) => self.ready_wait.min(Duration::from_secs(10)),
            (LanguageKind::Cpp, false) => Duration::ZERO,
        };
        if !budget.is_zero() {
            let _ = client.wait_ready_with_cancel(budget, cancel)?;
        }
        Ok(())
    }

    /// Before a cross-file query (rename, references): clangd answers from its
    /// background index, which starts only once a file is open - open `file`, wait for
    /// the index to start, then for it to finish (bounded).
    fn settle_cross_file(&self, client: &LspClient, file: &Path, cancel: Option<&AtomicBool>) -> Result<()> {
        if client.kind() == LanguageKind::Cpp {
            let _ = client.sync_document(file);
            let start = Instant::now();
            while client.index_start_pending(INDEX_START_GRACE)
                && client.busy().is_none()
                && start.elapsed() < INDEX_START_GRACE
            {
                check_cancel(cancel)?;
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = client.wait_ready_with_cancel(self.ready_wait, cancel)?;
            Ok(())
        } else {
            self.settle(client, true, cancel)
        }
    }

    /// Why a cross-file answer from `client` may be incomplete (`None` = complete).
    fn cross_file_gap(client: &LspClient) -> Option<String> {
        client.busy().or_else(|| {
            client
                .index_start_pending(INDEX_START_GRACE)
                .then(|| "clangd has not started indexing the project yet".to_string())
        })
    }

    /// Where edits requested through `client` on `file` may write: the server's project
    /// (and its Git work tree), the default workspace, and the directory of the file the
    /// agent is working on (a loose file outside any project has no other root).
    fn edit_policy(&self, client: &LspClient, file: &Path) -> EditPolicy {
        let mut roots = client.edit_roots();
        roots.extend(self.default_workspace.iter().cloned());
        roots.extend(file.parent().map(Path::to_path_buf));
        let mut unique: Vec<PathBuf> = Vec::new();
        for r in roots {
            if !unique.contains(&r) {
                unique.push(r);
            }
        }
        EditPolicy::requested(unique)
    }

    fn file_client(&self, file: &Path) -> Result<(PathBuf, Arc<LspClient>)> {
        let abs = resolve_file(file, self.default_workspace.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        let client = self.client_for(kind, &root)?;
        Ok((abs, client))
    }

    pub fn hover(&self, file: &Path, line: u32, col: u32) -> Result<Option<HoverInfo>> {
        self.hover_with_cancel(file, line, col, None)
    }

    pub fn hover_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<HoverInfo>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.hover_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    /// Expand the Rust macro at 1-based `(line, col)` via `rust-analyzer/expandMacro`.
    pub fn expand_macro(&self, file: &Path, line: u32, col: u32) -> Result<Option<ExpandedMacro>> {
        self.expand_macro_with_cancel(file, line, col, None)
    }

    pub fn expand_macro_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<ExpandedMacro>> {
        check_cancel(cancel)?;
        let abs = resolve_file(file, self.default_workspace.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        if kind != LanguageKind::Rust {
            return Err(LspError::Invalid(
                "macro expansion (`rust-analyzer/expandMacro`) is only supported for Rust files".into(),
            ));
        }
        let client = self.client_for(kind, &root)?;
        self.settle(&client, false, cancel)?;
        client.expand_macro_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn definition(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        self.definition_with_cancel(file, line, col, None)
    }

    pub fn definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.definition_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn implementation(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        self.implementation_with_cancel(file, line, col, None)
    }

    pub fn implementation_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        client.implementation_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn type_definition(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        self.type_definition_with_cancel(file, line, col, None)
    }

    pub fn type_definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.type_definition_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn call_hierarchy(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        direction: CallDirection,
        include_external: bool,
    ) -> Result<Option<CallHierarchyResult>> {
        self.call_hierarchy_with_cancel(file, line, col, direction, include_external, None)
    }

    pub fn call_hierarchy_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        direction: CallDirection,
        include_external: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<CallHierarchyResult>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        let prepared = client.prepare_call_hierarchy_with_cancel(&abs, line, col, self.req_timeout, cancel)?;
        let Some(raw_item) = prepared.first() else {
            return Ok(None);
        };
        let Some(mut target) = parse_call_hierarchy_item(raw_item) else {
            return Ok(None);
        };
        if target.detail.as_deref().is_some_and(|d| !d.trim().is_empty()) {
            target.detail = target.detail.as_deref().map(compact_detail);
        } else {
            target.snippet = read_line_snippet(&target.file, target.line);
        }

        let mut roots: Vec<String> = Vec::new();
        let mut push_root = |p: &Path| {
            let mut s = pool_root_key(p);
            if !s.ends_with('/') {
                s.push('/');
            }
            if !roots.contains(&s) {
                roots.push(s);
            }
        };
        push_root(client.workspace_root());
        if let Some(ws) = &self.default_workspace {
            push_root(ws);
        }
        let in_project = |p: &Path| {
            let k = pool_root_key(p);
            roots.iter().any(|r| k.starts_with(r))
        };

        let mut external_omitted = 0usize;
        let mut filter_external = |entries: &mut Vec<CallHierarchyEntry>| {
            if include_external {
                return;
            }
            let before = entries.len();
            entries.retain(|e| in_project(&e.item.file));
            external_omitted += before - entries.len();
        };

        let mut truncated = false;
        let mut unsupported: Vec<&str> = Vec::new();
        let mut incoming = if matches!(direction, CallDirection::Incoming | CallDirection::Both) {
            match client.incoming_calls_with_cancel(raw_item, self.req_timeout, cancel) {
                Ok(v) => v,
                Err(LspError::Rpc { code: -32601, .. }) if direction == CallDirection::Both => {
                    unsupported.push("callHierarchy/incomingCalls");
                    Vec::new()
                }
                Err(LspError::Rpc { code: -32601, .. }) => {
                    return Err(LspError::Invalid(
                        "LSP server does not support callHierarchy/incomingCalls".into(),
                    ));
                }
                Err(e) => return Err(e),
            }
        } else {
            Vec::new()
        };
        let mut outgoing = if matches!(direction, CallDirection::Outgoing | CallDirection::Both) {
            match client.outgoing_calls_with_cancel(raw_item, self.req_timeout, cancel) {
                Ok(v) => v,
                Err(LspError::Rpc { code: -32601, .. }) if direction == CallDirection::Both => {
                    unsupported.push("callHierarchy/outgoingCalls");
                    Vec::new()
                }
                Err(LspError::Rpc { code: -32601, .. }) => {
                    return Err(LspError::Invalid(
                        "LSP server does not support callHierarchy/outgoingCalls (older clangd only supports direction: \"incoming\")".into(),
                    ));
                }
                Err(e) => return Err(e),
            }
        } else {
            Vec::new()
        };
        if direction == CallDirection::Both && unsupported.len() == 2 {
            return Err(LspError::Invalid(
                "LSP server does not support callHierarchy/incomingCalls or callHierarchy/outgoingCalls".into(),
            ));
        }
        let note = (!unsupported.is_empty()).then(|| {
            format!(
                "LSP server does not support {}; returning only the supported direction",
                unsupported.join(", ")
            )
        });
        filter_external(&mut incoming);
        filter_external(&mut outgoing);
        if incoming.len() > MAX_CALL_HIERARCHY_ENTRIES {
            incoming.truncate(MAX_CALL_HIERARCHY_ENTRIES);
            truncated = true;
        }
        if outgoing.len() > MAX_CALL_HIERARCHY_ENTRIES {
            outgoing.truncate(MAX_CALL_HIERARCHY_ENTRIES);
            truncated = true;
        }
        let enrich = |entries: &mut [CallHierarchyEntry]| {
            for e in entries {
                if e.item.detail.as_deref().is_some_and(|d| !d.trim().is_empty()) {
                    e.item.detail = e.item.detail.as_deref().map(compact_detail);
                } else {
                    e.item.snippet = read_line_snippet(&e.item.file, e.item.line);
                }
                attach_location_snippets(&mut e.call_sites);
            }
        };
        enrich(&mut incoming);
        enrich(&mut outgoing);
        Ok(Some(CallHierarchyResult {
            target,
            incoming,
            outgoing,
            external_omitted,
            truncated,
            note,
        }))
    }

    pub fn references(&self, file: &Path, line: u32, col: u32, include_declaration: bool) -> Result<Vec<LocationItem>> {
        self.references_with_cancel(file, line, col, include_declaration, None)
    }

    pub fn references_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        include_declaration: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        client.references_with_cancel(&abs, line, col, include_declaration, self.req_timeout, cancel)
    }

    pub fn document_symbols(&self, file: &Path) -> Result<Vec<SymbolItem>> {
        self.document_symbols_with_cancel(file, None)
    }

    pub fn document_symbols_with_cancel(&self, file: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<SymbolItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.document_symbols_with_cancel(&abs, self.req_timeout, cancel)
    }

    pub fn workspace_symbols(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
    ) -> Result<Vec<SymbolItem>> {
        self.workspace_symbols_with_cancel(query, workspace, language_hint, None)
    }

    pub fn workspace_symbols_with_cancel(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<SymbolItem>> {
        check_cancel(cancel)?;
        let (kind, root) = self.workspace_target(workspace, language_hint)?;
        let client = self.client_for(kind, &root)?;
        // clangd loads compile_commands.json, and starts its background index, only
        // when a file is opened: a cold server would answer every search with nothing.
        let primed = kind == LanguageKind::Cpp
            && client.open_document_count() == 0
            && first_compile_db_source(&root).is_some_and(|f| client.sync_document(&f).is_ok());
        self.settle(&client, true, cancel)?;
        let symbols = client.workspace_symbols_with_cancel(query, self.req_timeout, cancel)?;
        if !primed || !symbols.is_empty() {
            return Ok(symbols);
        }
        // Indexing begins a moment after the first didOpen: wait for it to start and finish.
        let start = Instant::now();
        while client.busy().is_none() && start.elapsed() < INDEX_START_GRACE {
            check_cancel(cancel)?;
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = client.wait_ready_with_cancel(self.ready_wait.min(Duration::from_secs(20)), cancel)?;
        client.workspace_symbols_with_cancel(query, self.req_timeout, cancel)
    }

    /// Rename the symbol at 1-based `(line, col)` across the workspace. With
    /// `apply == false` only the planned edits are returned.
    pub fn rename(&self, file: &Path, line: u32, col: u32, new_name: &str, apply: bool) -> Result<RenameOutcome> {
        self.rename_with_cancel(file, line, col, new_name, apply, None)
    }

    pub fn rename_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        new_name: &str,
        apply: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<RenameOutcome> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        let edit = client.rename_with_cancel(&abs, line, col, new_name, self.req_timeout, cancel)?;
        if edit.is_null() {
            return Err(LspError::Invalid(format!(
                "nothing to rename at {}:{line}:{col} (put line/col on an identifier)",
                abs.display()
            )));
        }
        let plan = plan_workspace_edit(&edit)?;
        let mut edits = edit_items(&plan);
        let total_edits = edits.len();
        edits.truncate(MAX_LISTED_EDITS);
        // A partial rename compiles nowhere: never write one.
        let gap = Self::cross_file_gap(&client);
        let applied = apply && gap.is_none();
        let changes = if applied {
            let changes = apply_changes(&plan, &self.edit_policy(&client, &abs))?;
            client.resync(&touched_files(&changes));
            changes
        } else {
            describe_changes(&plan)
        };
        let note = gap.map(|why| {
            format!(
                "{why}: this edit list may miss uses in other files{}; call again in a few seconds",
                if apply { ", so nothing was written" } else { "" }
            )
        });
        Ok(RenameOutcome {
            applied,
            complete: note.is_none(),
            note,
            total_edits,
            changes,
            edits,
        })
    }

    /// List the code actions (quick fixes, refactorings) available for a 1-based range.
    pub fn code_actions(&self, file: &Path, start: (u32, u32), end: (u32, u32)) -> Result<Vec<CodeActionItem>> {
        self.code_actions_with_cancel(file, start, end, None)
    }

    pub fn code_actions_with_cancel(
        &self,
        file: &Path,
        start: (u32, u32),
        end: (u32, u32),
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<CodeActionItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        if client.kind() == LanguageKind::Cpp {
            // clangd attaches quickfixes to published diagnostics; wait for initial/updated parse
            // so cold-start `lsp_code_actions` sees diagnostics in `context.diagnostics`.
            let _ = client.diagnostics_with_cancel(&abs, DEFAULT_DIAG_WAIT, cancel)?;
        }
        let actions = client.code_actions_with_cancel(&abs, start, end, self.req_timeout, cancel)?;
        Ok(actions.iter().enumerate().map(|(i, a)| describe_action(i, a)).collect())
    }

    /// Apply the code action picked by `index` (from [`Self::code_actions`]) or by `title`.
    pub fn apply_code_action(
        &self,
        file: &Path,
        start: (u32, u32),
        end: (u32, u32),
        index: Option<usize>,
        title: Option<&str>,
    ) -> Result<CodeActionOutcome> {
        self.apply_code_action_with_cancel(file, start, end, index, title, None)
    }

    pub fn apply_code_action_with_cancel(
        &self,
        file: &Path,
        start: (u32, u32),
        end: (u32, u32),
        index: Option<usize>,
        title: Option<&str>,
        cancel: Option<&AtomicBool>,
    ) -> Result<CodeActionOutcome> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        if client.kind() == LanguageKind::Cpp {
            let _ = client.diagnostics_with_cancel(&abs, DEFAULT_DIAG_WAIT, cancel)?;
        }
        let actions = client.code_actions_with_cancel(&abs, start, end, self.req_timeout, cancel)?;
        let picked = match (index, title) {
            (Some(i), _) => actions.get(i),
            (None, Some(t)) => {
                let t_low = t.to_lowercase();
                actions
                    .iter()
                    .find(|a| action_title(a) == t)
                    .or_else(|| actions.iter().find(|a| action_title(a).to_lowercase().contains(&t_low)))
            }
            (None, None) => actions
                .iter()
                .find(|a| a.get("isPreferred").and_then(Value::as_bool) == Some(true))
                .or(if actions.len() == 1 { actions.first() } else { None }),
        };
        let Some(action) = picked else {
            let titles: Vec<String> = actions.iter().map(action_title).map(str::to_string).collect();
            return Err(LspError::Invalid(if titles.is_empty() {
                "no code actions available at this range".to_string()
            } else {
                format!(
                    "pick an action with `apply` (index) or `title`; available: {}",
                    titles
                        .iter()
                        .enumerate()
                        .map(|(i, t)| format!("[{i}] {t}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            }));
        };

        let title = action_title(action).to_string();
        let mut changes = Vec::new();
        let mut command_name = None;
        client.clear_applied_tracking();
        // A bare `Command` (no CodeAction literal).
        if let Some(cmd) = action.get("command").and_then(Value::as_str) {
            command_name = Some(cmd.to_string());
            client.execute_command_with_cancel(action, self.req_timeout, cancel)?;
        } else {
            let mut action = action.clone();
            if action.get("edit").is_none() && action.get("data").is_some() {
                action = client.resolve_code_action_with_cancel(&action, self.req_timeout, cancel)?;
            }
            if let Some(edit) = action.get("edit") {
                changes = apply_changes(&plan_workspace_edit(edit)?, &self.edit_policy(&client, &abs))?;
            }
            if let Some(cmd) = action.get("command").filter(|c| c.is_object()) {
                command_name = cmd.get("command").and_then(Value::as_str).map(str::to_string);
                client.execute_command_with_cancel(cmd, self.req_timeout, cancel)?;
            }
        }
        // Edits (or refusals) the server pushed back through `workspace/applyEdit`.
        let (pushed, apply_err) = client.take_applied_result();
        for ch in pushed {
            if !changes
                .iter()
                .any(|c: &FileChange| c.file == ch.file && c.kind == ch.kind)
            {
                changes.push(ch);
            }
        }
        if let Some(err) = apply_err {
            if changes.is_empty() {
                return Err(LspError::Edit(err));
            }
        }
        client.resync(&touched_files(&changes));
        Ok(CodeActionOutcome {
            title,
            applied: !changes.is_empty() || command_name.is_some(),
            changes,
            command: command_name,
        })
    }

    fn classify_file(&self, abs_file: &Path) -> Result<(LanguageKind, PathBuf)> {
        let kind = LanguageKind::from_path(abs_file).ok_or_else(|| LspError::UnsupportedFile {
            path: abs_file.to_path_buf(),
        })?;
        let root = discover_workspace_root(abs_file, self.default_workspace.as_deref());
        Ok((kind, root))
    }

    fn workspace_target(
        &self,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
    ) -> Result<(LanguageKind, PathBuf)> {
        let root = workspace
            .map(Path::to_path_buf)
            .or_else(|| self.default_workspace.clone())
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| LspError::InvalidPath("cannot determine workspace directory".into()))?;
        let root = std::path::absolute(&root).unwrap_or(root);
        let root = clean_posix_path(&root);
        let kind = language_hint
            .or_else(|| detect_workspace_language(&root))
            .ok_or_else(|| LspError::UnsupportedFile { path: root.clone() })?;
        Ok((kind, root))
    }

    fn existing_client(&self, kind: LanguageKind, root: &Path) -> Option<Arc<LspClient>> {
        let map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(kind, pool_root_key(root)))
            .filter(|e| e.client.is_alive())
            .map(|e| Arc::clone(&e.client))
    }

    fn client_for(&self, kind: LanguageKind, root: &Path) -> Result<Arc<LspClient>> {
        self.evict_stale();
        let key = (kind, pool_root_key(root));
        let current_cc_dir = (kind == LanguageKind::Cpp)
            .then(|| find_compile_commands_dir(root))
            .flatten();
        let mut stale_to_shutdown: Option<Arc<LspClient>> = None;
        {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get(&key) {
                let cc_appeared =
                    kind == LanguageKind::Cpp && entry.compile_commands_dir.is_none() && current_cc_dir.is_some();
                if entry.client.is_alive() && !cc_appeared {
                    return Ok(Arc::clone(&entry.client));
                }
                if cc_appeared {
                    stale_to_shutdown = map.remove(&key).map(|e| e.client);
                }
            }
        }
        if let Some(old) = stale_to_shutdown {
            old.shutdown();
        }
        let cmd = self.resolve_server_command(kind, root, current_cc_dir.as_deref())?;
        let client = Arc::new(LspClient::start(kind, root.to_path_buf(), &cmd, self.init_timeout)?);
        let (active, to_shutdown) = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key).filter(|e| e.client.is_alive()) {
                // Another caller started a live server for the same workspace concurrently:
                // keep it and shut down our duplicate outside the lock.
                (Arc::clone(&existing.client), Some(client))
            } else {
                let dead = map
                    .insert(
                        key,
                        PoolEntry {
                            client: Arc::clone(&client),
                            compile_commands_dir: current_cc_dir,
                        },
                    )
                    .map(|e| e.client);
                (client, dead)
            }
        };
        if let Some(old) = to_shutdown {
            old.shutdown();
        }
        Ok(active)
    }

    fn resolve_server_command(&self, kind: LanguageKind, _root: &Path, cc_dir: Option<&Path>) -> Result<ServerCommand> {
        if let Some(over) = self.overrides.get(&kind) {
            return Ok(over.clone());
        }
        let tool_name = kind.server_tool();
        let program = find_tool(tool_name).ok_or_else(|| LspError::ServerNotFound {
            server: tool_name.to_string(),
        })?;

        let mut args = Vec::new();
        if kind == LanguageKind::Cpp {
            args.push("--background-index".to_string());
            if let Some(cc_dir) = cc_dir {
                args.push(format!("--compile-commands-dir={}", cc_dir.display()));
            }
        }

        let env = tool_env_vars()
            .into_iter()
            .map(|(k, v)| (k, std::ffi::OsString::from(v)))
            .collect();
        Ok(ServerCommand { program, args, env })
    }
}

impl Drop for LspPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

/// Canonical POSIX key for workspace roots so `/a/b` and `/a/b/` reuse the same server.
fn pool_root_key(root: &Path) -> String {
    let resolved = std::fs::canonicalize(root)
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_path_buf());
    let text = resolved.display().to_string();
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() && text.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LspError::Cancelled);
    }
    Ok(())
}

fn resolve_file(file: &Path, default_workspace: Option<&Path>) -> Result<PathBuf> {
    let raw = if file.is_absolute() {
        file.to_path_buf()
    } else if let Some(ws) = default_workspace {
        ws.join(file)
    } else {
        std::path::absolute(file).map_err(|e| LspError::InvalidPath(format!("{}: {e}", file.display())))?
    };
    let candidate = clean_posix_path(&raw);
    if !candidate.is_file() {
        return Err(LspError::InvalidPath(format!(
            "file does not exist: {}",
            candidate.display()
        )));
    }
    Ok(candidate)
}

fn detect_workspace_language(root: &Path) -> Option<LanguageKind> {
    if root.join("Cargo.toml").is_file() {
        return Some(LanguageKind::Rust);
    }
    if root.join("CMakeLists.txt").is_file()
        || root.join("compile_commands.json").is_file()
        || root.join(".clangd").is_file()
        || root.join("Makefile").is_file()
        || root.join("meson.build").is_file()
        || find_compile_commands_dir(root).is_some()
    {
        return Some(LanguageKind::Cpp);
    }
    None
}

fn find_compile_commands_dir(root: &Path) -> Option<PathBuf> {
    for rel in [
        "",
        "build",
        "build-san",
        "builddir",
        "out/build",
        "build-debug",
        "build-release",
        "cmake-build-debug",
        "cmake-build-release",
    ] {
        let dir = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        if dir.join("compile_commands.json").is_file() {
            return Some(dir);
        }
    }
    None
}

/// First existing source file listed in the workspace's `compile_commands.json`
/// (`file` resolved against the entry's `directory`).
fn first_compile_db_source(root: &Path) -> Option<PathBuf> {
    let db = find_compile_commands_dir(root)?.join("compile_commands.json");
    let entries: Value = serde_json::from_str(&std::fs::read_to_string(db).ok()?).ok()?;
    entries.as_array()?.iter().find_map(|e| {
        let file = Path::new(e.get("file")?.as_str()?);
        let path = if file.is_absolute() {
            file.to_path_buf()
        } else {
            Path::new(e.get("directory")?.as_str()?).join(file)
        };
        path.is_file().then_some(path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_compile_db_source_resolves_relative_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("b.cpp"), "int b;").unwrap();
        let db = serde_json::json!([
            { "directory": root.join("build"), "file": "../src/missing.cpp", "command": "clang++" },
            { "directory": root, "file": "src/b.cpp", "command": "clang++" },
        ]);
        std::fs::write(root.join("build").join("compile_commands.json"), db.to_string()).unwrap();
        assert_eq!(first_compile_db_source(root), Some(root.join("src/b.cpp")));
        assert_eq!(first_compile_db_source(&root.join("src")), None);
    }

    #[test]
    fn pool_root_key_unifies_trailing_slashes() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("MyProj");
        std::fs::create_dir_all(&proj).unwrap();
        let trailing = PathBuf::from(format!("{}/", proj.display()));
        assert_eq!(pool_root_key(&proj), pool_root_key(&trailing));
    }

    #[test]
    fn resolve_file_normalizes_dot_segments_and_detects_makefile_cpp_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let lib = src.join("lib.rs");
        std::fs::write(&lib, "pub fn hi() {}\n").unwrap();

        assert_eq!(resolve_file(Path::new("./src/lib.rs"), Some(tmp.path())).unwrap(), lib);
        assert_eq!(
            resolve_file(Path::new("src/../src/lib.rs"), Some(tmp.path())).unwrap(),
            lib
        );

        let mk = tmp.path().join("mkproj");
        std::fs::create_dir_all(&mk).unwrap();
        std::fs::write(mk.join("Makefile"), "all:\n\t@true\n").unwrap();
        assert_eq!(detect_workspace_language(&mk), Some(LanguageKind::Cpp));
    }
}
