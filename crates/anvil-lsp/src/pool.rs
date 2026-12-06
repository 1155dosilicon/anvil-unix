//! Pool of lazy-started LSP clients keyed by `(LanguageKind, workspace_root)`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anvil_core::tools::{find_tool, tool_env_vars};

use serde::Serialize;
use serde_json::Value;

use crate::client::{DiagnosticsResult, LspClient, ServerCommand};
use crate::edit::{
    apply_changes, describe_changes, edit_items, plan_workspace_edit, touched_files, EditItem, EditPolicy, FileChange,
};
use crate::error::{LspError, Result};
use crate::types::{discover_workspace_root, ExpandedMacro, HoverInfo, LanguageKind, LocationItem, SymbolItem};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_REQ_TIMEOUT: Duration = Duration::from_secs(20);
// Returns as soon as clangd publishes; a cold parse of <iostream> alone takes 1-3 s.
const DEFAULT_DIAG_WAIT: Duration = Duration::from_millis(8_000);
const DEFAULT_RUST_DIAG_WAIT: Duration = Duration::from_millis(15_000);
/// Longest wait for a cold server to finish loading before a position query.
const DEFAULT_READY_WAIT: Duration = Duration::from_secs(15);
const MAX_LISTED_EDITS: usize = 100;
/// How long to wait for clangd's background index to start after opening a first file.
const INDEX_START_GRACE: Duration = Duration::from_secs(3);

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

fn describe_action(index: usize, a: &Value) -> CodeActionItem {
    CodeActionItem {
        index,
        title: action_title(a).to_string(),
        kind: a.get("kind").and_then(Value::as_str).map(str::to_string),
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
    clients: Mutex<HashMap<(LanguageKind, String), Arc<LspClient>>>,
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
                .filter(|(_, c)| !c.is_alive() || now.saturating_duration_since(c.last_used()) >= self.idle_timeout)
                .map(|(k, _)| k.clone())
                .collect();
            keys.iter().filter_map(|k| map.remove(k)).collect()
        };
        // Shutting a server down can take a while: never do it while holding the map lock.
        for client in stale {
            client.shutdown();
        }
    }

    /// Shut down every active language server cleanly.
    pub fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, c)| c).collect()
        };
        for client in clients {
            client.shutdown();
        }
    }

    pub fn diagnostics(&self, file: &Path, wait: Option<Duration>) -> Result<DiagnosticsResult> {
        let abs = resolve_file(file, self.default_workspace.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        let client = self.client_for(kind, &root)?;
        let default_wait = match kind {
            LanguageKind::Rust => DEFAULT_RUST_DIAG_WAIT,
            LanguageKind::Cpp => DEFAULT_DIAG_WAIT,
        };
        client.diagnostics(&abs, wait.unwrap_or(default_wait))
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

    /// Wait (bounded) for the server to finish loading before position queries, so a
    /// cold rust-analyzer does not answer `null`.
    fn settle(&self, client: &LspClient, cross_file: bool) {
        let budget = match (client.kind(), cross_file) {
            (LanguageKind::Rust, _) => self.ready_wait,
            // clangd answers single-file queries from the AST; cross-file ones need the index.
            (LanguageKind::Cpp, true) => self.ready_wait.min(Duration::from_secs(10)),
            (LanguageKind::Cpp, false) => Duration::ZERO,
        };
        if !budget.is_zero() {
            client.wait_ready(budget);
        }
    }

    /// Before a cross-file query (rename, references): clangd answers from its
    /// background index, which starts only once a file is open - open `file`, wait for
    /// the index to start, then for it to finish (bounded).
    fn settle_cross_file(&self, client: &LspClient, file: &Path) {
        if client.kind() == LanguageKind::Cpp {
            let _ = client.sync_document(file);
            let start = Instant::now();
            while client.index_start_pending(INDEX_START_GRACE)
                && client.busy().is_none()
                && start.elapsed() < INDEX_START_GRACE
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            client.wait_ready(self.ready_wait);
        } else {
            self.settle(client, true);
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
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false);
        client.hover(&abs, line, col, self.req_timeout)
    }

    /// Expand the Rust macro at 1-based `(line, col)` via `rust-analyzer/expandMacro`.
    pub fn expand_macro(&self, file: &Path, line: u32, col: u32) -> Result<Option<ExpandedMacro>> {
        let abs = resolve_file(file, self.default_workspace.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        if kind != LanguageKind::Rust {
            return Err(LspError::Invalid(
                "macro expansion (`rust-analyzer/expandMacro`) is only supported for Rust files".into(),
            ));
        }
        let client = self.client_for(kind, &root)?;
        self.settle(&client, false);
        client.expand_macro(&abs, line, col, self.req_timeout)
    }

    pub fn definition(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false);
        client.definition(&abs, line, col, self.req_timeout)
    }

    pub fn references(&self, file: &Path, line: u32, col: u32, include_declaration: bool) -> Result<Vec<LocationItem>> {
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs);
        client.references(&abs, line, col, include_declaration, self.req_timeout)
    }

    pub fn document_symbols(&self, file: &Path) -> Result<Vec<SymbolItem>> {
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false);
        client.document_symbols(&abs, self.req_timeout)
    }

    pub fn workspace_symbols(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
    ) -> Result<Vec<SymbolItem>> {
        let (kind, root) = self.workspace_target(workspace, language_hint)?;
        let client = self.client_for(kind, &root)?;
        // clangd loads compile_commands.json, and starts its background index, only
        // when a file is opened: a cold server would answer every search with nothing.
        let primed = kind == LanguageKind::Cpp
            && client.open_document_count() == 0
            && first_compile_db_source(&root).is_some_and(|f| client.sync_document(&f).is_ok());
        self.settle(&client, true);
        let symbols = client.workspace_symbols(query, self.req_timeout)?;
        if !primed || !symbols.is_empty() {
            return Ok(symbols);
        }
        // Indexing begins a moment after the first didOpen: wait for it to start and finish.
        let start = Instant::now();
        while client.busy().is_none() && start.elapsed() < INDEX_START_GRACE {
            std::thread::sleep(Duration::from_millis(100));
        }
        client.wait_ready(self.ready_wait.min(Duration::from_secs(20)));
        client.workspace_symbols(query, self.req_timeout)
    }

    /// Rename the symbol at 1-based `(line, col)` across the workspace. With
    /// `apply == false` only the planned edits are returned.
    pub fn rename(&self, file: &Path, line: u32, col: u32, new_name: &str, apply: bool) -> Result<RenameOutcome> {
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs);
        let edit = client.rename(&abs, line, col, new_name, self.req_timeout)?;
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
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false);
        let actions = client.code_actions(&abs, start, end, self.req_timeout)?;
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
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false);
        let actions = client.code_actions(&abs, start, end, self.req_timeout)?;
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
        // A bare `Command` (no CodeAction literal).
        if let Some(cmd) = action.get("command").and_then(Value::as_str) {
            command_name = Some(cmd.to_string());
            client.execute_command(action, self.req_timeout)?;
        } else {
            let mut action = action.clone();
            if action.get("edit").is_none() && action.get("data").is_some() {
                action = client.resolve_code_action(&action, self.req_timeout)?;
            }
            if let Some(edit) = action.get("edit") {
                changes = apply_changes(&plan_workspace_edit(edit)?, &self.edit_policy(&client, &abs))?;
            }
            if let Some(cmd) = action.get("command").filter(|c| c.is_object()) {
                command_name = cmd.get("command").and_then(Value::as_str).map(str::to_string);
                client.execute_command(cmd, self.req_timeout)?;
            }
        }
        // Edits the server pushed back through `workspace/applyEdit`.
        let pushed = client.take_applied_files();
        for f in &pushed {
            if !changes.iter().any(|c: &FileChange| &c.file == f) {
                changes.push(FileChange {
                    file: f.clone(),
                    kind: "edit".into(),
                    edits: 0,
                    new_file: None,
                });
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
        let kind = language_hint
            .or_else(|| detect_workspace_language(&root))
            .ok_or_else(|| LspError::UnsupportedFile { path: root.clone() })?;
        Ok((kind, root))
    }

    fn existing_client(&self, kind: LanguageKind, root: &Path) -> Option<Arc<LspClient>> {
        let map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(kind, pool_root_key(root))).filter(|c| c.is_alive()).cloned()
    }

    fn client_for(&self, kind: LanguageKind, root: &Path) -> Result<Arc<LspClient>> {
        self.evict_stale();
        let key = (kind, pool_root_key(root));
        {
            let map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(client) = map.get(&key) {
                if client.is_alive() {
                    return Ok(Arc::clone(client));
                }
            }
        }
        let cmd = self.resolve_server_command(kind, root)?;
        let client = Arc::new(LspClient::start(kind, root.to_path_buf(), &cmd, self.init_timeout)?);
        let (active, to_shutdown) = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key).filter(|c| c.is_alive()).cloned() {
                // Another caller started a live server for the same workspace concurrently:
                // keep it and shut down our duplicate outside the lock.
                (existing, Some(client))
            } else {
                let dead = map.insert(key, Arc::clone(&client));
                (client, dead)
            }
        };
        if let Some(old) = to_shutdown {
            old.shutdown();
        }
        Ok(active)
    }

    fn resolve_server_command(&self, kind: LanguageKind, root: &Path) -> Result<ServerCommand> {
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
            if let Some(cc_dir) = find_compile_commands_dir(root) {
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

fn resolve_file(file: &Path, default_workspace: Option<&Path>) -> Result<PathBuf> {
    let candidate = if file.is_absolute() {
        file.to_path_buf()
    } else if let Some(ws) = default_workspace {
        ws.join(file)
    } else {
        std::path::absolute(file).map_err(|e| LspError::InvalidPath(format!("{}: {e}", file.display())))?
    };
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
    if root.join("CMakeLists.txt").is_file() || root.join("compile_commands.json").is_file() {
        return Some(LanguageKind::Cpp);
    }
    None
}

fn find_compile_commands_dir(root: &Path) -> Option<PathBuf> {
    for rel in ["", "build", "out/build", "cmake-build-debug"] {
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
}
