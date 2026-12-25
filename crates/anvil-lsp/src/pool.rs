//! Pool of lazy-started LSP clients keyed by `(LanguageKind, workspace_root)`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anvil_core::tools::{find_tool, tool_env_vars};

use serde::Serialize;
use serde_json::Value;

use crate::client::{
    parse_call_hierarchy_item, DiagnosticsResult, LspClient, Refresh, ServerCommand, SYMBOL_SEARCH_LIMIT, UNLINKED_FILE,
};
use crate::edit::{
    apply_changes, apply_checked, describe_changes, edit_items, edited_files, merge_aliases, plan_workspace_edit,
    touched_files, verify_rename, Change, EditItem, EditPolicy, FileChange, RawEdit, RenameCheck,
};
use crate::error::{LspError, Result};
use crate::includes::{self, Unit};
use crate::leftover::{self, CodeUse, LeftoverKind, Leftovers};
use crate::scan::{hash_bytes, Stamp};
use crate::types::{
    attach_location_snippets, discover_workspace_root, identifier_at, is_cpp_header, outside_cargo_project,
    read_line_snippet, CallDirection, CallHierarchyEntry, CallHierarchyResult, ExpandedMacro, HoverInfo, LanguageKind,
    LocationItem, SymbolItem,
};
use crate::uri::clean_posix_path;
use crate::uses::{is_shared_using, is_using_usr, may_be_overloads, owner_name, renamed_usr, Survey};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_REQ_TIMEOUT: Duration = Duration::from_secs(20);
// Returns as soon as clangd publishes; a cold parse of <iostream> alone takes 1-3 s.
const DEFAULT_DIAG_WAIT: Duration = Duration::from_millis(8_000);
const DEFAULT_RUST_DIAG_WAIT: Duration = Duration::from_millis(15_000);
/// Longest wait for a cold server to finish loading before a position query.
const DEFAULT_READY_WAIT: Duration = Duration::from_secs(15);
const LOOSE_RUST_FILE: &str =
    "this file is outside any Cargo package, so rust-analyzer does not analyse it; add it to a crate or compile it with rustc";
const NO_COMPILE_DB: &str = "no compile_commands.json: clangd only knows the open files, so uses in other files are missing (generate one with CMake, Meson or `bear -- make`)";
const MAX_LISTED_EDITS: usize = 100;
/// How long to wait for clangd's background index to start after opening a first file.
const INDEX_START_GRACE: Duration = Duration::from_secs(3);

/// Language servers kept running at once (each one can take over 500 MB).
const DEFAULT_MAX_SERVERS: usize = 3;
/// Files opened to complete a rename clangd's index has only part of.
const MAX_READ_MORE: usize = 40;
/// Up to this many sources clangd is asked about plain uses that it did not link to the symbol.
const MAX_PLAIN_SOURCES: usize = 16;
/// How long a rename may take when clangd has to be asked about many remaining uses: MCP
/// clients give up on a call after a minute or more. The next call goes on from there.
const RENAME_BUDGET: Duration = Duration::from_secs(50);
/// Attempts to get a rename that matches the files on disk before refusing it.
const RENAME_ATTEMPTS: u32 = 4;

/// The `compile_commands.json` a clangd was started with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompileDb {
    dir: PathBuf,
    stamp: Option<Stamp>,
    hash: u64,
}

impl CompileDb {
    fn find(root: &Path) -> Option<Self> {
        let dir = find_compile_commands_dir(root)?;
        let (stamp, hash) = Self::read(&dir)?;
        Some(Self { dir, stamp, hash })
    }

    fn read(dir: &Path) -> Option<(Option<Stamp>, u64)> {
        let file = dir.join("compile_commands.json");
        let stamp = Stamp::of(&std::fs::metadata(&file).ok()?).settled();
        Some((stamp, hash_bytes(&std::fs::read(&file).ok()?)))
    }

    /// Whether the database on disk now has other content (a deleted one does not count).
    fn is_outdated(&mut self) -> bool {
        let Ok(meta) = std::fs::metadata(self.dir.join("compile_commands.json")) else {
            return false;
        };
        if self.stamp == Some(Stamp::of(&meta)) {
            return false;
        }
        let Some((stamp, hash)) = Self::read(&self.dir) else {
            return false;
        };
        if hash == self.hash {
            self.stamp = stamp;
        }
        hash != self.hash
    }
}

struct PoolEntry {
    client: Arc<LspClient>,
    compile_db: Option<CompileDb>,
}

impl PoolEntry {
    /// Nobody outside the pool holds the client. Clients are only handed out under the map lock.
    fn is_idle(&self) -> bool {
        Arc::strong_count(&self.client) == 1
    }
}

/// How an attempt to start a server ended, for the calls that waited for it.
#[derive(Clone)]
enum Started {
    Ready(Arc<LspClient>),
    Failed(String),
    /// The call that was starting it went away: someone else has to try.
    Abandoned,
}

#[derive(Default)]
struct Starting {
    outcome: Mutex<Option<Started>>,
    done: Condvar,
}

impl Starting {
    fn finish(&self, outcome: Started) {
        let mut slot = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert(outcome);
        self.done.notify_all();
    }

    fn wait(&self, cancel: Option<&AtomicBool>) -> Result<Started> {
        let mut slot = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(outcome) = slot.as_ref() {
                return Ok(outcome.clone());
            }
            check_cancel(cancel)?;
            slot = self
                .done
                .wait_timeout(slot, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

type PoolKey = (LanguageKind, String);

#[derive(Default)]
struct Servers {
    ready: HashMap<PoolKey, PoolEntry>,
    starting: HashMap<PoolKey, Arc<Starting>>,
}

/// Clears the `starting` entry however the attempt ends (even by panicking).
struct StartGuard<'a> {
    pool: &'a LspPool,
    key: PoolKey,
    starting: Arc<Starting>,
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        self.pool.servers().starting.remove(&self.key);
        self.starting.finish(Started::Abandoned);
    }
}

/// Where a symbol can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Local variable or parameter.
    Function,
    /// Internal linkage in a source file.
    File,
    Project,
    /// Like `Project`, in the global namespace of C/C++: its name means the same everywhere.
    Global,
}

impl Scope {
    fn is_shared(self) -> bool {
        matches!(self, Self::Project | Self::Global)
    }
}

/// Result of [`LspPool::rename`].
#[derive(Debug, Clone, Serialize)]
pub struct RenameOutcome {
    pub applied: bool,
    /// `false` when uses may be missing: either nothing was written (see `note`), or the
    /// edits were written and `leftovers` lists uses to fix by hand.
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub total_edits: usize,
    pub changes: Vec<FileChange>,
    /// Individual edits (first 100), 1-based. Omitted after apply unless verbose.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<EditItem>,
    /// Textual uses of the old name the server did not include.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<Leftovers>,
}

/// Result of [`LspPool::workspace_symbols`].
#[derive(Debug, Clone, Default)]
pub struct SymbolSearch {
    pub symbols: Vec<SymbolItem>,
    /// The server stopped at its own limit: more symbols match.
    pub capped: bool,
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
    servers: Mutex<Servers>,
    max_servers: usize,
    idle_timeout: Duration,
    init_timeout: Duration,
    req_timeout: Duration,
    ready_wait: Duration,
    rename_budget: Duration,
}

impl LspPool {
    pub fn new(default_workspace: Option<PathBuf>) -> Self {
        Self {
            default_workspace,
            overrides: HashMap::new(),
            servers: Mutex::new(Servers::default()),
            max_servers: DEFAULT_MAX_SERVERS,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            init_timeout: DEFAULT_INIT_TIMEOUT,
            req_timeout: DEFAULT_REQ_TIMEOUT,
            ready_wait: DEFAULT_READY_WAIT,
            rename_budget: RENAME_BUDGET,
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

    /// Keep at most `max` servers running (more only while all of them are in use).
    pub fn with_max_servers(mut self, max: usize) -> Self {
        self.max_servers = max.max(1);
        self
    }

    fn servers(&self) -> std::sync::MutexGuard<'_, Servers> {
        self.servers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Number of servers currently running or starting.
    pub fn server_count(&self) -> usize {
        let servers = self.servers();
        servers.ready.len() + servers.starting.len()
    }

    /// Evict servers that have exited, that have been idle longer than `idle_timeout`, or
    /// that exceed the limit (least recently used first). Servers in use are kept.
    pub fn evict_stale(&self) {
        self.evict(0);
    }

    /// [`Self::evict_stale`], also making room for `incoming` new servers.
    fn evict(&self, incoming: usize) {
        let now = Instant::now();
        let mut stale: Vec<Arc<LspClient>> = Vec::new();
        {
            let mut servers = self.servers();
            let expired: Vec<PoolKey> = servers
                .ready
                .iter()
                .filter(|(_, e)| {
                    !e.client.is_alive()
                        || (e.is_idle() && now.saturating_duration_since(e.client.last_used()) >= self.idle_timeout)
                })
                .map(|(k, _)| k.clone())
                .collect();
            stale.extend(expired.iter().filter_map(|k| servers.ready.remove(k)).map(|e| e.client));
            // The caller's own entry in `starting` is part of `incoming`.
            let starting = servers.starting.len().saturating_sub(incoming);
            while servers.ready.len() + starting + incoming > self.max_servers {
                let oldest = servers
                    .ready
                    .iter()
                    .filter(|(_, e)| e.is_idle())
                    .min_by_key(|(_, e)| e.client.last_used())
                    .map(|(k, _)| k.clone());
                let Some(entry) = oldest.and_then(|k| servers.ready.remove(&k)) else {
                    break;
                };
                stale.push(entry.client);
            }
        }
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
            let mut servers = self.servers();
            let keys: Vec<_> = servers
                .ready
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
            keys.iter()
                .filter_map(|k| servers.ready.remove(k).map(|e| e.client))
                .collect()
        };
        let count = removed.len();
        for client in removed {
            client.shutdown();
        }
        count
    }

    /// Shut down every active language server cleanly.
    pub fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = self.servers().ready.drain().map(|(_, e)| e.client).collect();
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
        if outside_cargo_project(&abs) {
            return Ok(DiagnosticsResult {
                items: Vec::new(),
                complete: false,
                problem: Some(LOOSE_RUST_FILE.into()),
            });
        }
        let client = self.current_client(&abs, cancel)?;
        let default_wait = match client.kind() {
            LanguageKind::Rust => DEFAULT_RUST_DIAG_WAIT,
            LanguageKind::Cpp => DEFAULT_DIAG_WAIT,
        };
        client.diagnostics_with_cancel(&abs, wait.unwrap_or(default_wait), cancel)
    }

    /// Why the language server for `file` cannot answer completely yet (`None` = ready
    /// or not started). Never starts a server.
    pub fn busy(&self, file: &Path) -> Option<String> {
        let abs = resolve_file(file, self.default_workspace.as_deref()).ok()?;
        if outside_cargo_project(&abs) {
            return None;
        }
        let (kind, root) = self.classify_file(&abs).ok()?;
        self.existing_client(kind, &root)?.busy()
    }

    /// Why rust-analyzer knows nothing about `file` although it is ready: no crate includes
    /// it. Never starts a server.
    pub fn unlinked_note(&self, file: &Path, cancel: Option<&AtomicBool>) -> Option<&'static str> {
        let abs = resolve_file(file, self.default_workspace.as_deref()).ok()?;
        let (kind, root) = self.classify_file(&abs).ok()?;
        let client = self.existing_client(kind, &root)?;
        (client.busy().is_none() && client.is_unlinked(&abs, cancel).unwrap_or(false)).then_some(UNLINKED_FILE)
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

    /// Why references, implementations or callers of the symbol at `(line, col)` may be
    /// missing for a reason that calling again does not fix (`None` = they are all there).
    pub fn cross_file_note(&self, file: &Path, line: u32, col: u32, cancel: Option<&AtomicBool>) -> Option<String> {
        let abs = resolve_file(file, self.default_workspace.as_deref()).ok()?;
        let (kind, root) = self.classify_file(&abs).ok()?;
        let client = self.existing_client(kind, &root)?;
        match kind {
            LanguageKind::Rust => client.problem().filter(|p| p.fatal).map(|p| p.message),
            LanguageKind::Cpp if has_compile_db(&root, &abs) => (client.unparsed_documents() > 0)
                .then(|| "clangd is still parsing changed files; call again in a few seconds".to_string()),
            LanguageKind::Cpp => self
                .scope(&client, &abs, (line, col), &[], cancel)
                .is_shared()
                .then(|| NO_COMPILE_DB.to_string()),
        }
    }

    /// Which files can use the symbol at `(line, col)`. `plan`: the edits of its rename, if known.
    fn scope(
        &self,
        client: &LspClient,
        file: &Path,
        (line, col): (u32, u32),
        plan: &[Change],
        cancel: Option<&AtomicBool>,
    ) -> Scope {
        match client.kind() {
            LanguageKind::Cpp => client
                .symbol_usrs(file, line, col, self.req_timeout, cancel)
                .ok()
                .and_then(|usrs| {
                    // What the name means, wherever the question starts: not the `using`
                    // declaration it goes through, and the class rather than its constructor.
                    let meant = usrs.iter().rfind(|usr| !is_using_usr(usr)).or(usrs.first())?;
                    Some(usr_scope(renamed_usr(meant), file))
                })
                .unwrap_or(Scope::Project),
            LanguageKind::Rust => {
                let [Change::Edit { file: edited, edits }] = plan else {
                    return Scope::Project;
                };
                let ranges = client
                    .function_ranges(edited, self.req_timeout, cancel)
                    .unwrap_or_default();
                let local = ranges.iter().any(|f| {
                    edits.iter().all(|e| {
                        let at = (e.start_line, e.start_char);
                        f.start <= at && at < f.end && at != f.name
                    })
                });
                if local {
                    Scope::Function
                } else {
                    Scope::Project
                }
            }
        }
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
            // Text sent to clangd reaches its index only once the file is parsed.
            let _ = client.wait_parsed(self.ready_wait, cancel)?;
            Ok(())
        } else {
            self.settle(client, true, cancel)
        }
    }

    /// Why a cross-file answer from `client` may be incomplete (`None` = complete).
    fn cross_file_gap(client: &LspClient) -> Option<String> {
        let retry = |why: String| format!("{why}: uses in other files may be missing; call again in a few seconds");
        if let Some(busy) = client.busy() {
            return Some(retry(busy));
        }
        if client.index_start_pending(INDEX_START_GRACE) {
            return Some(retry("clangd has not started indexing the project yet".to_string()));
        }
        if client.unparsed_documents() > 0 {
            return Some(retry("clangd is still parsing changed files".to_string()));
        }
        client.problem().filter(|p| p.fatal).map(|p| {
            format!(
                "rust-analyzer could not load the project ({}): fix that first",
                p.message
            )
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

    /// Server for `file`, brought up to date with the files on disk.
    fn file_client(&self, file: &Path, cancel: Option<&AtomicBool>) -> Result<(PathBuf, Arc<LspClient>)> {
        let abs = resolve_file(file, self.default_workspace.as_deref())?;
        if outside_cargo_project(&abs) {
            return Err(LspError::Invalid(format!("{}: {LOOSE_RUST_FILE}", abs.display())));
        }
        let client = self.current_client(&abs, cancel)?;
        Ok((abs, client))
    }

    fn current_client(&self, abs: &Path, cancel: Option<&AtomicBool>) -> Result<Arc<LspClient>> {
        let (kind, root) = self.classify_file(abs)?;
        self.refreshed_client(kind, &root, cancel)
    }

    fn refreshed_client(&self, kind: LanguageKind, root: &Path, cancel: Option<&AtomicBool>) -> Result<Arc<LspClient>> {
        let client = self.client_for(kind, root, cancel)?;
        if client.refresh(cancel)? == Refresh::Current {
            return Ok(client);
        }
        // Forget this server; it exits when the last call using it returns.
        {
            let mut servers = self.servers();
            let key = (kind, pool_root_key(root));
            if servers.ready.get(&key).is_some_and(|e| Arc::ptr_eq(&e.client, &client)) {
                servers.ready.remove(&key);
            }
        }
        drop(client);
        self.client_for(kind, root, cancel)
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
        let (abs, client) = self.file_client(file, cancel)?;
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
        if self.classify_file(&abs)?.0 != LanguageKind::Rust {
            return Err(LspError::Invalid(
                "macro expansion (`rust-analyzer/expandMacro`) is only supported for Rust files".into(),
            ));
        }
        let (abs, client) = self.file_client(&abs, cancel)?;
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
        let (abs, client) = self.file_client(file, cancel)?;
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
        let (abs, client) = self.file_client(file, cancel)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        self.existing_locations(&client, &abs, cancel, || {
            client.implementation_with_cancel(&abs, line, col, self.req_timeout, cancel)
        })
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
        let (abs, client) = self.file_client(file, cancel)?;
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
        let (abs, client) = self.file_client(file, cancel)?;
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
        let enrich = |entries: &mut [CallHierarchyEntry]| {
            // Callers list at most this many.
            for e in entries.iter_mut().take(200) {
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
        let (abs, client) = self.file_client(file, cancel)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        self.existing_locations(&client, &abs, cancel, || {
            client.references_with_cancel(&abs, line, col, include_declaration, self.req_timeout, cancel)
        })
    }

    /// Run a cross-file query, again if its answer names files deleted meanwhile: servers
    /// notice a deletion on their own schedule.
    fn existing_locations(
        &self,
        client: &LspClient,
        file: &Path,
        cancel: Option<&AtomicBool>,
        query: impl Fn() -> Result<Vec<LocationItem>>,
    ) -> Result<Vec<LocationItem>> {
        let mut found = query()?;
        for attempt in 1..=3u32 {
            if found.iter().all(|l| l.file.exists()) {
                return Ok(found);
            }
            std::thread::sleep(Duration::from_millis(150) * attempt);
            client.refresh(cancel)?;
            self.settle_cross_file(client, file, cancel)?;
            found = query()?;
        }
        found.retain(|l| l.file.exists());
        Ok(found)
    }

    pub fn document_symbols(&self, file: &Path) -> Result<Vec<SymbolItem>> {
        self.document_symbols_with_cancel(file, None)
    }

    pub fn document_symbols_with_cancel(&self, file: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<SymbolItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file, cancel)?;
        self.settle(&client, false, cancel)?;
        client.document_symbols_with_cancel(&abs, self.req_timeout, cancel)
    }

    pub fn workspace_symbols(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
    ) -> Result<SymbolSearch> {
        self.workspace_symbols_with_cancel(query, workspace, language_hint, None)
    }

    pub fn workspace_symbols_with_cancel(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
        cancel: Option<&AtomicBool>,
    ) -> Result<SymbolSearch> {
        check_cancel(cancel)?;
        let (kind, root) = self.workspace_target(workspace, language_hint)?;
        let client = self.refreshed_client(kind, &root, cancel)?;
        // clangd loads compile_commands.json, and starts its background index, only
        // when a file is opened: a cold server would answer every search with nothing.
        let primed = kind == LanguageKind::Cpp
            && client.open_document_count() == 0
            && first_compile_db_source(&root).is_some_and(|f| client.sync_document(&f).is_ok());
        self.settle(&client, true, cancel)?;
        let _ = client.wait_parsed(self.ready_wait, cancel)?;
        let search = || -> Result<SymbolSearch> {
            let symbols = client.workspace_symbols_with_cancel(query, self.req_timeout, cancel)?;
            Ok(SymbolSearch {
                capped: symbols.len() >= symbol_limit(kind),
                symbols: symbols
                    .into_iter()
                    .filter(|s| s.file.as_deref().is_none_or(Path::exists))
                    .collect(),
            })
        };
        let found = search()?;
        if !primed || !found.symbols.is_empty() {
            return Ok(found);
        }
        // Indexing begins a moment after the first didOpen: wait for it to start and finish.
        let start = Instant::now();
        while client.busy().is_none() && start.elapsed() < INDEX_START_GRACE {
            check_cancel(cancel)?;
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = client.wait_ready_with_cancel(self.ready_wait.min(Duration::from_secs(20)), cancel)?;
        search()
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
        let deadline = Instant::now() + self.rename_budget;
        let (abs, client) = self.file_client(file, cancel)?;
        let nothing = || {
            LspError::Invalid(format!(
                "nothing to rename at {}:{line}:{col} (put line/col on an identifier)",
                abs.display()
            ))
        };
        let check = RenameCheck {
            old: identifier_at(&abs, line, col).ok_or_else(nothing)?,
        };
        let has_db = client.kind() == LanguageKind::Rust || has_compile_db(client.workspace_root(), &abs);
        let mut attempt = 0;
        let mut read_more = client.kind() == LanguageKind::Cpp && has_db;
        let (plan, scope, leftovers, kept, unready, unchecked) = loop {
            attempt += 1;
            self.settle_cross_file(&client, &abs, cancel)?;
            // An answer given now stays partial even if the server gets ready before the end.
            let unready = Self::cross_file_gap(&client);
            let edit = client
                .rename_with_cancel(&abs, line, col, new_name, self.req_timeout, cancel)
                .map_err(explain_file_limit)?;
            if edit.is_null() {
                return Err(nothing());
            }
            let plan = merge_aliases(plan_workspace_edit(&edit)?);
            let (plan, kept) = keep_path_modules(plan);
            // The server may still be catching up with a file that just changed.
            if let Err(e) = verify_rename(&plan, &check) {
                if attempt >= RENAME_ATTEMPTS {
                    return Err(e);
                }
                check_cancel(cancel)?;
                std::thread::sleep(Duration::from_millis(200) * attempt);
                client.refresh(cancel)?;
                // Servers count a UTF-8 BOM as a character of a file they read by themselves:
                // hand over the text.
                let misread: Vec<&Path> = plan
                    .iter()
                    .filter(|c| verify_rename(std::slice::from_ref(c), &check).is_err())
                    .flat_map(|c| edited_files(std::slice::from_ref(c)))
                    .take(MAX_READ_MORE)
                    .collect();
                client.open_files(&misread);
                continue;
            }
            let scope = self.scope(&client, &abs, (line, col), &plan, cancel);
            let leftovers = self.leftovers(&client, &abs, &check, scope, &plan, &HashSet::new());
            // clangd's index misses headers reached through links and files outside the
            // build: open the ones that mention the name and ask once more.
            let unread = &leftovers.unread;
            if std::mem::take(&mut read_more) && !unread.is_empty() && unread.len() <= MAX_READ_MORE {
                client.open_files(&unread.iter().map(PathBuf::as_path).collect::<Vec<_>>());
                continue;
            }
            let using = using_declarations(&plan);
            let using: Vec<CodeUse> = using.into_iter().map(|(u, _)| u).collect();
            let settled = leftovers.code.is_empty() && using.is_empty();
            if client.kind() == LanguageKind::Rust || settled || unready.is_some() {
                break (plan, scope, leftovers, kept, unready, Unchecked::default());
            }
            let (plan, suspects, unchecked) = self.add_missed_uses(
                &client,
                &abs,
                (line, col),
                (&check.old, new_name),
                plan,
                (&leftovers.code, using),
                (has_db, deadline),
                cancel,
            )?;
            let leftovers = self.leftovers(&client, &abs, &check, scope, &plan, &suspects);
            break (plan, scope, leftovers, kept, unready, unchecked);
        };
        let leftovers = Some(leftovers)
            .filter(|l| l.total > 0 || l.search_truncated)
            .map(|mut l| {
                if l.likely == 0 {
                    // A name shared by many symbols (`new`, `len`): the count is enough.
                    l.items.truncate(if l.total > 10 { 0 } else { 3 });
                } else {
                    l.items.truncate(l.likely);
                }
                l
            });
        let mut edits = edit_items(&plan);
        let total_edits = edits.len();
        if total_edits == 0 {
            return Err(nothing());
        }
        edits.truncate(MAX_LISTED_EDITS);
        let policy = self.edit_policy(&client, &abs);

        // A partial rename compiles nowhere: never write one.
        let local = client.kind() == LanguageKind::Cpp && scope == Scope::Function;
        let gap = unready.or_else(|| Self::cross_file_gap(&client)).filter(|_| !local);
        let gap = gap.or_else(|| unchecked.gap(&check.old)).or_else(|| {
            // Without a compilation database, a symbol other files can see is safe to rename
            // only if no other file mentions its name.
            let elsewhere = leftovers
                .as_ref()
                .is_some_and(|l| l.in_other_files > 0 || l.search_truncated);
            (!has_db && scope.is_shared() && elsewhere).then(|| NO_COMPILE_DB.to_string())
        });
        let applied = apply && gap.is_none();
        let changes = if applied {
            let changes = apply_checked(&plan, &policy, Some(&check))?;
            client.resync(&touched_files(&changes));
            changes
        } else {
            describe_changes(&plan)
        };
        let likely = leftovers.as_ref().is_some_and(|l| l.likely > 0);
        let complete = gap.is_none() && !likely;
        let note = match (gap, &leftovers) {
            (Some(why), _) if apply => Some(format!("nothing was written: {why}")),
            (Some(why), _) => Some(why),
            (None, Some(l)) => Some(leftover_note(&check.old, l, unchecked.uses)),
            (None, None) => None,
        };
        let note = match (note, kept) {
            (Some(note), Some(kept)) => Some(format!("{note}; {kept}")),
            (note, kept) => note.or(kept),
        };
        Ok(RenameOutcome {
            applied,
            complete,
            note,
            total_edits,
            changes,
            edits,
            leftovers,
        })
    }

    /// clangd's index files a use of a name brought in by `using ns::Name;` under that
    /// declaration, so a rename started elsewhere misses it. Ask what the remaining plain-code
    /// uses mean and add to `plan` those of the same symbol. Also returns the uses that may
    /// mean it although clangd does not confirm it, and how many it was not asked about.
    /// `using`: the `using` declarations that `plan` edits.
    #[allow(clippy::too_many_arguments)]
    fn add_missed_uses(
        &self,
        client: &LspClient,
        file: &Path,
        (line, col): (u32, u32),
        (old, new_name): (&str, &str),
        mut plan: Vec<Change>,
        (uses, using_edits): (&[CodeUse], Vec<CodeUse>),
        (has_db, deadline): (bool, Instant),
        cancel: Option<&AtomicBool>,
    ) -> Result<(Vec<Change>, HashSet<CodeUse>, Unchecked)> {
        let target: HashSet<String> = client
            .symbol_usrs(file, line, col, self.req_timeout, cancel)?
            .iter()
            .filter(|usr| !is_using_usr(usr))
            .map(|usr| renamed_usr(usr).to_string())
            .collect();
        // The index may have missed a declaration: a header that relies on what its users include
        // first means nothing by itself.
        let unplanned = |u: &CodeUse| Change::Edit {
            file: u.file.clone(),
            edits: vec![rename_edit(u, old, new_name)],
        };
        let candidates: Vec<Change> = uses.iter().filter(|u| u.qualified).map(unplanned).collect();
        let unlinked: HashSet<CodeUse> = using_declarations(&merge_aliases(candidates))
            .into_iter()
            .filter(|(_, owner)| target.iter().any(|t| owner_name(t) == owner))
            .map(|(u, _)| u)
            .collect();
        let using = !using_edits.is_empty() || !unlinked.is_empty();
        // Without such a declaration the index has every use it could resolve. It may have failed
        // at any member or qualified name; at a plain one, only files clangd parses anyway or
        // that may not see the declaration are worth asking about.
        let edited: HashSet<PathBuf> = edited_files(&plan).map(Path::to_path_buf).collect();
        let (mut order, rest): (Vec<&CodeUse>, Vec<&CodeUse>) = uses
            .iter()
            .partition(|u| using || (has_db && u.qualified) || edited.contains(&u.file) || client.is_open(&u.file));
        let canonical = |f: &Path| std::fs::canonicalize(f).unwrap_or_else(|_| f.to_path_buf());
        let plain: HashSet<PathBuf> = uses
            .iter()
            .filter(|u| !using && !u.qualified)
            .map(|u| canonical(&u.file))
            .collect();
        let doubtful = if plain.is_empty() {
            HashMap::new()
        } else {
            includes::doubtful(&compile_db_units(client.workspace_root()), &plain)
        };
        let sources: HashSet<&Path> = rest
            .iter()
            .map(|u| u.file.as_path())
            .filter(|f| !is_cpp_header(f))
            .collect();
        let few = has_db && sources.len() <= MAX_PLAIN_SOURCES;
        order.extend(
            rest.into_iter()
                .filter(|u| (few && !is_cpp_header(&u.file)) || doubtful.contains_key(&canonical(&u.file))),
        );
        // The declarations first: they may show that the rename is not possible.
        order.sort_by_key(|u| (!unlinked.contains(*u), !edited.contains(&u.file)));
        let mut order: Vec<CodeUse> = order.into_iter().cloned().collect();
        let count = using_edits.len();
        order.splice(0..0, using_edits);
        // One of the declarations that change, or have to, also names something else.
        let is_shared = |u: &CodeUse, usrs: &[String]| {
            let renamed = || usrs.iter().any(|usr| target.contains(renamed_usr(usr)));
            (order[..count].contains(u) || (unlinked.contains(u) && renamed())) && is_shared_using(&target, usrs)
        };
        let survey = Survey {
            client,
            name: old,
            target: &target,
            using,
            enough: &|u, usrs| is_shared(u, usrs),
            // Some time even after a long wait for the index, so that each call gets further.
            deadline: deadline.max(Instant::now() + self.rename_budget / 5),
            cancel,
        };
        let (answers, progress) = survey.run(&order)?;

        let mut unchecked = Unchecked {
            using,
            progress,
            asked: order.len(),
            ..Unchecked::default()
        };
        let mut shared = order
            .iter()
            .find(|u| answers.get(u).is_some_and(|m| is_shared(u, &m.usrs)));
        let unclear = |u: &&CodeUse| {
            answers
                .get(u)
                .is_none_or(|m| m.inferred || m.usrs.iter().all(|usr| is_using_usr(usr)))
        };
        let mut declarations = order
            .iter()
            .enumerate()
            .filter(|(i, u)| *i < count || unlinked.contains(u))
            .map(|(_, u)| u);
        let unclear_using = declarations.find(unclear);
        if shared.is_none() && unclear_using.is_some() && survey.has_other_overload()? {
            shared = unclear_using;
        }
        unchecked.shared_using = shared.map(|u| (u.file.clone(), u.line + 1));
        let mut suspects = HashSet::new();
        if unchecked.shared_using.is_some() {
            return Ok((plan, suspects, unchecked));
        }
        let mut unchecked_files: HashSet<&Path> = HashSet::new();
        for (i, found) in order.iter().enumerate() {
            let Some(meaning) = answers.get(found) else {
                unchecked.uses += 1;
                unchecked_files.insert(&found.file);
                suspects.insert(found.clone());
                continue;
            };
            if i < count {
                continue;
            }
            let usrs = &meaning.usrs;
            if usrs.iter().any(|usr| target.contains(renamed_usr(usr))) {
                plan.push(Change::Edit {
                    file: found.file.clone(),
                    edits: vec![rename_edit(found, old, new_name)],
                });
                continue;
            }
            let through_using = meaning.inferred || usrs.iter().any(|usr| is_using_usr(usr));
            let mut meant = usrs.iter().filter(|usr| !is_using_usr(usr)).peekable();
            let unknown = meant.peek().is_none();
            // Another overload behind the renamed `using`, if clangd did not say what that
            // declaration brings in, or a specialization, which has to change with its template.
            let overload = through_using
                && meant.any(|usr| {
                    (unclear_using.is_some() || usr.contains('<')) && target.iter().any(|t| may_be_overloads(usr, t))
                });
            let suspect = if using {
                unknown || overload
            } else if found.qualified {
                // A member of a template parameter, or code clangd cannot make sense of.
                unknown
            } else {
                // In code that compiles, a plain name nobody knows is disabled by `#if`.
                unknown && {
                    let itself = [found.file.clone()];
                    let sources = match doubtful.get(&canonical(&found.file)) {
                        Some(sources) => sources.as_slice(),
                        // The index has what the sources that include it make of it.
                        None if is_cpp_header(&found.file) => &[],
                        None => &itself,
                    };
                    let mut broken = false;
                    for source in sources {
                        broken = client.is_broken(source, survey.deadline, cancel)?.unwrap_or(true);
                        if broken {
                            break;
                        }
                    }
                    broken
                }
            };
            if suspect {
                suspects.insert(found.clone());
            }
        }
        unchecked.files = unchecked_files.len();
        Ok((merge_aliases(plan), suspects, unchecked))
    }

    /// Uses of the old name that the rename `plan` does not cover.
    fn leftovers(
        &self,
        client: &LspClient,
        file: &Path,
        check: &RenameCheck,
        scope: Scope,
        plan: &[Change],
        suspects: &HashSet<CodeUse>,
    ) -> Leftovers {
        if scope == Scope::Function {
            return Leftovers::default();
        }
        let root = client.workspace_root();
        let built = match client.kind() {
            LanguageKind::Cpp => compile_db_sources(root),
            LanguageKind::Rust => HashSet::new(),
        };
        leftover::find(
            &leftover::Search {
                kind: client.kind(),
                roots: &[root.to_path_buf()],
                name: &check.old,
                only: (scope == Scope::File).then_some(file),
                built: Some(&built).filter(|b| !b.is_empty()),
                global: scope == Scope::Global,
                suspects,
            },
            plan,
        )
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
        let (abs, client) = self.file_client(file, cancel)?;
        self.settle(&client, false, cancel)?;
        if client.kind() == LanguageKind::Cpp {
            // clangd attaches quickfixes to published diagnostics; wait for initial/updated parse
            // so cold-start `lsp_code_actions` sees diagnostics in `context.diagnostics`.
            let _ = client.diagnostics_with_cancel(&abs, DEFAULT_DIAG_WAIT, cancel)?;
        } else {
            client.recheck_if_changed(&abs)?;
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
        let (abs, client) = self.file_client(file, cancel)?;
        self.settle(&client, false, cancel)?;
        if client.kind() == LanguageKind::Cpp {
            let _ = client.diagnostics_with_cancel(&abs, DEFAULT_DIAG_WAIT, cancel)?;
        } else {
            client.recheck_if_changed(&abs)?;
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
                let plan = merge_aliases(plan_workspace_edit(edit)?);
                if let Some(stale) = edited_files(&plan).find(|f| client.is_stale(f)) {
                    return Err(LspError::Edit(format!(
                        "{} changed on disk while the action was computed; nothing was changed, call again",
                        stale.display()
                    )));
                }
                changes = apply_changes(&plan, &self.edit_policy(&client, &abs))?;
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
            .ok_or_else(|| {
                LspError::Invalid(format!(
                    "cannot tell the language of workspace {}: pass `language` (rust, c or cpp), or `workspace` with the project directory",
                    root.display()
                ))
            })?;
        Ok((kind, root))
    }

    fn existing_client(&self, kind: LanguageKind, root: &Path) -> Option<Arc<LspClient>> {
        let servers = self.servers();
        servers
            .ready
            .get(&(kind, pool_root_key(root)))
            .filter(|e| e.client.is_alive())
            .map(|e| Arc::clone(&e.client))
    }

    /// The running server for a project, started if needed. Concurrent calls for the same
    /// project share one start.
    fn client_for(&self, kind: LanguageKind, root: &Path, cancel: Option<&AtomicBool>) -> Result<Arc<LspClient>> {
        self.evict_stale();
        let key = (kind, pool_root_key(root));
        loop {
            check_cancel(cancel)?;
            let mut outdated: Option<PoolEntry> = None;
            let (starting, ours) = {
                let mut servers = self.servers();
                if let Some(entry) = servers.ready.get_mut(&key) {
                    let db_changed = kind == LanguageKind::Cpp
                        && match &mut entry.compile_db {
                            Some(db) => db.is_outdated(),
                            None => find_compile_commands_dir(root).is_some(),
                        };
                    if entry.client.is_alive() && !db_changed {
                        return Ok(Arc::clone(&entry.client));
                    }
                    outdated = servers.ready.remove(&key);
                }
                match servers.starting.get(&key) {
                    Some(s) => (Arc::clone(s), false),
                    None => {
                        let s = Arc::new(Starting::default());
                        servers.starting.insert(key.clone(), Arc::clone(&s));
                        (s, true)
                    }
                }
            };
            // Exits now, or when the last call still using it returns.
            drop(outdated);
            if !ours {
                match starting.wait(cancel)? {
                    Started::Ready(client) => return Ok(client),
                    Started::Failed(message) => return Err(LspError::Invalid(message)),
                    Started::Abandoned => continue,
                }
            }
            let guard = StartGuard {
                pool: self,
                key: key.clone(),
                starting,
            };
            // Free memory before taking more.
            self.evict(1);
            let compile_db = (kind == LanguageKind::Cpp).then(|| CompileDb::find(root)).flatten();
            let db_dir = compile_db.as_ref().map(|db| db.dir.as_path());
            let started = self.resolve_server_command(kind, root, db_dir).and_then(|cmd| {
                let includes = db_dir.map(|_| outside_include_dirs(root)).unwrap_or_default();
                LspClient::start_with_cancel(kind, root.to_path_buf(), &cmd, self.init_timeout, includes, cancel)
            });
            return match started {
                Ok(client) => {
                    let client = Arc::new(client);
                    let entry = PoolEntry {
                        client: Arc::clone(&client),
                        compile_db,
                    };
                    self.servers().ready.insert(key, entry);
                    guard.starting.finish(Started::Ready(Arc::clone(&client)));
                    Ok(client)
                }
                Err(e) => {
                    if !matches!(e, LspError::Cancelled) {
                        guard.starting.finish(Started::Failed(e.to_string()));
                    }
                    Err(e)
                }
            };
        }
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
            args.extend(clangd_limit_args(&program));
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

/// clangd stops at 100 symbols, 1000 references and renames in 50 files unless told
/// otherwise. Old versions refuse to start with a flag they do not know, so ask first.
fn clangd_limit_args(program: &Path) -> Vec<String> {
    static HELP: OnceLock<String> = OnceLock::new();
    let help = HELP.get_or_init(|| {
        let mut cmd = std::process::Command::new(program);
        cmd.arg("--help");
        anvil_core::process::run_with_timeout(&mut cmd, Duration::from_secs(5))
            .map(|out| out.stdout)
            .unwrap_or_default()
    });
    [
        ("--limit-results", SYMBOL_SEARCH_LIMIT),
        ("--limit-references", 0),
        ("--rename-file-limit", 0),
    ]
    .iter()
    .filter(|(flag, _)| help.contains(&format!("{flag}=")))
    .map(|(flag, value)| format!("{flag}={value}"))
    .collect()
}

/// Old versions of clangd (14, for one) have a fixed limit of files per rename.
fn explain_file_limit(e: LspError) -> LspError {
    match e {
        LspError::Rpc { message, .. } if message.contains("exceeds the max limit") => LspError::Invalid(format!(
            "nothing was written: {message}. This clangd cannot be told to rename in more files; install a newer one, or rename with a text search and the compiler"
        )),
        e => e,
    }
}

/// Matches at which the server for `kind` cuts a symbol search.
fn symbol_limit(kind: LanguageKind) -> usize {
    match kind {
        LanguageKind::Rust => SYMBOL_SEARCH_LIMIT,
        LanguageKind::Cpp => match find_tool(kind.server_tool()) {
            Some(p) if clangd_limit_args(&p).iter().any(|a| a.starts_with("--limit-results")) => SYMBOL_SEARCH_LIMIT,
            _ => 100,
        },
    }
}

/// Linkage from a clang USR: `c:a.c@62@F@main#@x` is a local variable of `a.c`,
/// `c:a.c@F@f` a static function, `c:@F@f` visible everywhere.
fn usr_scope(usr: &str, file: &Path) -> Scope {
    let Some((owner, rest)) = usr.strip_prefix("c:").and_then(|u| u.split_once('@')) else {
        return Scope::Project;
    };
    if owner.is_empty() {
        // `@name` or `@F@name#args#`; nested names (`@S@Type@FI@field`) have more parts.
        let name = rest.split_once('@').map_or(rest, |(_, name)| name);
        let plain = !name.split('#').next().unwrap_or("").contains('@') && !rest.starts_with("N@");
        return if plain { Scope::Global } else { Scope::Project };
    }
    if file.file_name().is_none_or(|n| n.to_string_lossy() != owner) {
        return Scope::Project;
    }
    let after_offset = rest
        .split_once('@')
        .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map(|(_, r)| r);
    match after_offset {
        // A name nested in a function: `F@name#...@local`.
        Some(r) if r.starts_with("F@") && r[2..].contains('@') => Scope::Function,
        _ if is_cpp_header(file) => Scope::Project,
        _ => Scope::File,
    }
}

/// rust-analyzer moves the file of a renamed module even if `#[path = "..."]` names it, and
/// leaves the attribute alone. Keep such a file where it is; also returns a note about it.
fn keep_path_modules(plan: Vec<Change>) -> (Vec<Change>, Option<String>) {
    let moves: Vec<(PathBuf, PathBuf)> = plan
        .iter()
        .filter_map(|c| match c {
            Change::Rename { from, to, .. } => Some((from.clone(), to.clone())),
            _ => None,
        })
        .collect();
    if moves.is_empty() {
        return (plan, None);
    }
    let named = plan.iter().any(|c| match c {
        Change::Edit { file, edits } => std::fs::read_to_string(file).is_ok_and(|text| {
            leftover::module_paths(&text, edits).iter().any(|p| {
                // For a `mod.rs`, the server moves a directory it expects but nobody has.
                moves.iter().any(|(from, _)| from.ends_with(p) || !from.exists())
            })
        }),
        _ => false,
    });
    if !named {
        return (plan, None);
    }
    let mut kept = Vec::new();
    for change in plan {
        match change {
            Change::Rename { .. } => {}
            Change::Edit { file, edits } => {
                let file = moves
                    .iter()
                    .find(|(_, to)| *to == file)
                    .map_or(file, |(from, _)| from.clone());
                kept.push(Change::Edit { file, edits });
            }
            other => kept.push(other),
        }
    }
    let note = "the module's file keeps its name: a `#[path]` attribute points to it";
    (kept, Some(note.to_string()))
}

fn rename_edit(found: &CodeUse, old: &str, new_name: &str) -> RawEdit {
    RawEdit {
        start_line: found.line,
        start_char: found.character,
        end_line: found.line,
        end_char: found.character + old.encode_utf16().count() as u32,
        new_text: new_name.to_string(),
    }
}

/// The names in `using ns::Name;` declarations that `plan` renames, each with its `ns`, in a
/// fixed order.
fn using_declarations(plan: &[Change]) -> Vec<(CodeUse, String)> {
    let mut found = Vec::new();
    for change in plan {
        let Change::Edit { file, edits } = change else { continue };
        if LanguageKind::from_path(file) == Some(LanguageKind::Rust) {
            continue;
        }
        let Ok(bytes) = std::fs::read(file) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for edit in leftover::using_declaration_edits(&text, edits) {
            let name = CodeUse {
                file: file.clone(),
                line: edit.start_line,
                character: edit.start_char,
                qualified: true,
            };
            found.push((name, leftover::qualifier(&text, edit).to_string()));
        }
    }
    found.sort_by(|(a, _), (b, _)| (&a.file, a.line, a.character).cmp(&(&b.file, b.line, b.character)));
    found
}

/// Uses clangd was not asked about because the time was over.
#[derive(Debug, Default)]
struct Unchecked {
    /// Where the rename edits a `using` declaration that also names something else.
    shared_using: Option<(PathBuf, u32)>,
    uses: usize,
    files: usize,
    /// Uses to ask about.
    asked: usize,
    /// The rename edits a `using ns::Name;` declaration.
    using: bool,
    /// This call got answers that the ones before it did not have.
    progress: bool,
}

impl Unchecked {
    /// Why the rename must wait for the rest of the answers.
    fn gap(&self, old: &str) -> Option<String> {
        if let Some((file, line)) = &self.shared_using {
            return Some(format!(
                "`using ...::{old};` at {}:{line} also brings in another symbol named `{old}` (such as another overload), so renaming only this one breaks the build whether that declaration changes or not. Rename by hand: keep the declaration, add one for the new name next to it, change the uses of this symbol and compile",
                file.display()
            ));
        }
        if self.uses == 0 {
            return None;
        }
        let why = format!(
            "there was no time to check {} of {} uses of the name `{old}` (in {} file(s))",
            self.uses, self.asked, self.files
        );
        if self.progress {
            Some(format!("{why}: call again, the check goes on from there"))
        } else if self.using {
            // Every use left alone behind a renamed `using` declaration breaks the build.
            Some(format!(
                "{why}, and this rename edits a `using` declaration, so skipping them would break the build: clangd is too slow or stuck on those files, rename with a text search and the compiler instead"
            ))
        } else {
            None
        }
    }
}

fn leftover_note(old: &str, l: &Leftovers, unchecked: usize) -> String {
    let mut parts = Vec::new();
    if l.likely > 0 {
        let has = |k: LeftoverKind| l.items.iter().any(|i| i.kind == k);
        let mut places = Vec::new();
        if has(LeftoverKind::Macro) {
            places.push("macro bodies");
        }
        if has(LeftoverKind::NotInBuild) {
            places.push("files missing from compile_commands.json");
        }
        if has(LeftoverKind::Code) || places.is_empty() {
            places.push("code the server did not link to it");
        }
        if has(LeftoverKind::DocTest) {
            places.push("doc examples");
        }
        let shown = if l.items.len() < l.likely {
            format!(" (`leftovers` lists the first {})", l.items.len())
        } else {
            String::new()
        };
        parts.push(format!(
            "`{old}` is still used {} time(s) in {}, which the language server did not rename: fix those by hand if they mean this symbol{shown}",
            l.likely,
            places.join(" and ")
        ));
        if unchecked > 0 {
            parts.push(format!("there was no time to check {unchecked} of them"));
        }
        if l.total > l.likely {
            parts.push(format!(
                "it also appears {} more time(s) where it is probably another symbol with the same name, or code disabled by cfg/#if",
                l.total - l.likely
            ));
        }
    } else if l.total > 0 {
        parts.push(format!(
            "`{old}` still appears {} time(s) in code the server did not link to this symbol: another symbol with the same name, code disabled by cfg/#if, or code it cannot resolve",
            l.total
        ));
    }
    if l.search_truncated {
        parts.push("the project is too large to search completely for leftover uses".to_string());
    }
    parts.join("; ")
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
    // No project file: go by the sources, if they all speak the same language.
    let mut kinds: Vec<LanguageKind> = [root.to_path_buf(), root.join("src")]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|entries| entries.flatten().take(1_000))
        .filter_map(|e| LanguageKind::from_path(&e.path()))
        .collect();
    kinds.dedup();
    match kinds[..] {
        [LanguageKind::Cpp] => Some(LanguageKind::Cpp),
        _ => None,
    }
}

/// Whether clangd has build information for `file`: found by us below `root`, or by clangd
/// itself in a directory above the file.
fn has_compile_db(root: &Path, file: &Path) -> bool {
    find_compile_commands_dir(root).is_some()
        || file
            .ancestors()
            .skip(1)
            .any(|a| a.join("compile_commands.json").is_file() || a.join("build/compile_commands.json").is_file())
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

/// `(directory, entry)` of every entry in the workspace's `compile_commands.json`.
fn compile_db_entries(root: &Path) -> Vec<(PathBuf, Value)> {
    let Some(dir) = find_compile_commands_dir(root) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(dir.join("compile_commands.json")) else {
        return Vec::new();
    };
    let Ok(Value::Array(entries)) = serde_json::from_str(&text) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .map(|e| {
            let base = e.get("directory").and_then(Value::as_str).map(PathBuf::from);
            (base.unwrap_or_default(), e)
        })
        .collect()
}

/// Source file of an entry, resolved against its `directory`.
fn entry_source((dir, entry): &(PathBuf, Value)) -> Option<PathBuf> {
    // `join` keeps an absolute `file` as it is.
    Some(dir.join(entry.get("file")?.as_str()?)).filter(|p| p.is_file())
}

/// First existing source file listed in the workspace's `compile_commands.json`.
fn first_compile_db_source(root: &Path) -> Option<PathBuf> {
    compile_db_entries(root).iter().find_map(entry_source)
}

/// Canonical paths of the sources in the workspace's `compile_commands.json`.
fn compile_db_sources(root: &Path) -> HashSet<PathBuf> {
    compile_db_entries(root)
        .iter()
        .filter_map(entry_source)
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect()
}

/// Arguments of an entry's command.
fn entry_args(entry: &Value) -> Vec<&str> {
    match (entry.get("arguments"), entry.get("command")) {
        (Some(Value::Array(a)), _) => a.iter().filter_map(Value::as_str).collect(),
        (_, Some(Value::String(c))) => c.split_whitespace().collect(),
        _ => Vec::new(),
    }
}

fn compile_db_units(root: &Path) -> Vec<Unit> {
    compile_db_entries(root)
        .iter()
        .filter_map(|e| {
            let source = std::fs::canonicalize(entry_source(e)?).ok()?;
            Some(Unit::new(source, &e.0, &entry_args(&e.1)))
        })
        .collect()
}

/// Include directories of the project that are outside `root` and not system ones: headers
/// there matter as much as the project's own.
fn outside_include_dirs(root: &Path) -> Vec<PathBuf> {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (base, entry) in compile_db_entries(root) {
        let args = entry_args(&entry);
        for (i, arg) in args.iter().enumerate() {
            let dir = match arg.strip_prefix("-I").or_else(|| arg.strip_prefix("-iquote")) {
                Some("") => args.get(i + 1).copied(),
                other => other,
            };
            let Some(dir) = dir.and_then(|d| std::fs::canonicalize(base.join(d)).ok()) else {
                continue;
            };
            let system = ["/usr", "/opt", "/nix"].iter().any(|s| dir.starts_with(s)) || dir.parent().is_none();
            if !system && !dir.starts_with(&canon_root) && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::MAX_KEPT_CHANGES;

    #[test]
    fn clangd_usrs_tell_the_scope() {
        for (usr, file, scope) in [
            ("c:main.c@62@F@main@s", "main.c", Scope::Function),
            ("c:main.cpp@62@F@main#@s", "main.cpp", Scope::Function),
            ("c:main.c@F@helper", "main.c", Scope::File),
            ("c:util.h@F@helper", "util.h", Scope::Project),
            ("c:geo.h@12@macro@D", "geo.h", Scope::Project),
            ("c:@F@escala", "main.c", Scope::Global),
            ("c:@F@escala#I#I#", "main.cpp", Scope::Global),
            ("c:@counter", "main.c", Scope::Global),
            ("c:@S@Quad@F@area#1", "geo.hpp", Scope::Project),
            ("c:@S@P@FI@x", "p.c", Scope::Project),
            ("c:@N@ns@F@f#", "a.cpp", Scope::Project),
            ("garbage", "a.c", Scope::Project),
        ] {
            assert_eq!(usr_scope(usr, Path::new("/p").join(file).as_path()), scope, "{usr}");
        }
    }

    #[test]
    fn the_file_limit_of_old_clangds_is_explained() {
        let rpc = |message: &str| LspError::Rpc {
            method: "textDocument/rename".into(),
            code: -32001,
            message: message.into(),
        };
        let e = explain_file_limit(rpc("The number of affected files exceeds the max limit 50")).to_string();
        assert!(e.starts_with("nothing was written: ") && e.contains("newer"), "{e}");
        assert!(matches!(explain_file_limit(rpc("other")), LspError::Rpc { .. }));
    }

    #[test]
    fn include_directories_outside_the_project_are_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        for d in ["proj/build", "proj/inc", "common"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        let root = base.join("proj");
        let db = serde_json::json!([
            { "directory": root.join("build"), "file": "a.c", "command": "cc -I../inc -I ../../common -I/usr/include -c a.c" },
            { "directory": root.join("build"), "file": "b.c", "arguments": ["cc", "-I../../common"] },
        ]);
        std::fs::write(root.join("compile_commands.json"), db.to_string()).unwrap();
        assert_eq!(outside_include_dirs(&root), [base.join("common")]);
    }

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

    fn has_tools(names: &[&str]) -> bool {
        let missing: Vec<_> = names.iter().filter(|n| find_tool(n).is_none()).collect();
        if !missing.is_empty() {
            eprintln!("skipped: {missing:?} not installed");
        }
        missing.is_empty()
    }

    /// Write `files` under a new directory and return it (canonical, so paths compare equal).
    fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        (tmp, root)
    }

    fn read(root: &Path, name: &str) -> String {
        std::fs::read_to_string(root.join(name)).unwrap()
    }

    fn compile_db(root: &Path, files: &[&str]) -> String {
        let entries: Vec<Value> = files
            .iter()
            .map(|f| serde_json::json!({ "directory": root, "file": f, "command": format!("cc -Iinclude -c {f}") }))
            .collect();
        Value::Array(entries).to_string()
    }

    /// Rename, waiting for a server that is still indexing.
    fn rename_ready(pool: &LspPool, file: &Path, at: (u32, u32), new_name: &str) -> RenameOutcome {
        for _ in 0..30 {
            let out = pool.rename(file, at.0, at.1, new_name, true).unwrap();
            if out.applied || !out.note.as_deref().unwrap_or("").contains("call again") {
                return out;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        panic!("server never became ready");
    }

    /// A minimal LSP server: appends its pid to `starts`, answers every request with null.
    /// `deaf`: stop reading after the handshake.
    fn fake_server(root: &Path, deaf: bool) -> Option<ServerCommand> {
        let python = find_tool("python3").or_else(|| {
            eprintln!("skipped: python3 not installed");
            None
        })?;
        let script = r#"
import json, os, sys, time
open(sys.argv[1], "a").write(f"{os.getpid()}\n")
inp, out = sys.stdin.buffer, sys.stdout.buffer
time.sleep(0.4)
while True:
    size = 0
    while (line := inp.readline().strip()):
        if line.lower().startswith(b"content-length:"):
            size = int(line.split(b":")[1])
    if not size:
        break
    msg = json.loads(inp.read(size))
    if msg.get("method") == "exit":
        break
    if "id" in msg:
        body = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {} if msg["method"] == "initialize" else None}).encode()
        out.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
        out.flush()
    if msg.get("method") == "initialized" and sys.argv[2] == "deaf":
        time.sleep(60)
"#;
        let mode = if deaf { "deaf" } else { "ok" };
        Some(ServerCommand {
            program: python,
            args: vec![
                "-c".into(),
                script.into(),
                root.join("starts").display().to_string(),
                mode.into(),
            ],
            env: Vec::new(),
        })
    }

    #[test]
    fn concurrent_calls_share_one_server_and_the_pool_is_bounded() {
        let (_tmp, root) = project(&[]);
        let Some(cmd) = fake_server(&root, false) else { return };
        for i in 0..4 {
            std::fs::create_dir_all(root.join(format!("p{i}"))).unwrap();
            std::fs::write(root.join(format!("p{i}/CMakeLists.txt")), "").unwrap();
            std::fs::write(root.join(format!("p{i}/a.c")), "int a;\n").unwrap();
        }
        let pool = LspPool::new(Some(root.clone()))
            .with_server_override(LanguageKind::Cpp, cmd)
            .with_max_servers(2);
        let starts = || read(&root, "starts").lines().count();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| pool.hover(&root.join("p0/a.c"), 1, 5).unwrap());
            }
        });
        assert_eq!(starts(), 1, "eight cold calls start one server");

        // Least recently used first: p1 is dropped for p2, p0 stays.
        pool.hover(&root.join("p1/a.c"), 1, 5).unwrap();
        pool.hover(&root.join("p0/a.c"), 1, 5).unwrap();
        pool.hover(&root.join("p2/a.c"), 1, 5).unwrap();
        assert_eq!((starts(), pool.server_count()), (3, 2));
        pool.hover(&root.join("p0/a.c"), 1, 5).unwrap();
        assert_eq!(starts(), 3, "p0 was still running");

        // A server in use is never stopped to make room.
        let held = pool.client_for(LanguageKind::Cpp, &root.join("p0"), None).unwrap();
        let held2 = pool.client_for(LanguageKind::Cpp, &root.join("p2"), None).unwrap();
        pool.hover(&root.join("p3/a.c"), 1, 5).unwrap();
        assert!(held.is_alive() && held2.is_alive());
        drop((held, held2));
        pool.evict_stale();
        assert_eq!(pool.server_count(), 2);
    }

    #[test]
    fn a_failed_start_is_reported_to_every_waiting_call() {
        let (_tmp, root) = project(&[("a.c", "int a;\n")]);
        let cmd = ServerCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "sleep 0.3; echo broken >&2; exit 3".into()],
            env: Vec::new(),
        };
        let pool = LspPool::new(Some(root.clone())).with_server_override(LanguageKind::Cpp, cmd);
        let errors: Vec<String> = std::thread::scope(|s| {
            let calls: Vec<_> = (0..3)
                .map(|_| s.spawn(|| pool.hover(&root.join("a.c"), 1, 5).unwrap_err().to_string()))
                .collect();
            calls.into_iter().map(|c| c.join().unwrap()).collect()
        });
        assert!(errors.iter().all(|e| e.contains("exited unexpectedly")), "{errors:?}");
        assert_eq!(pool.server_count(), 0);
    }

    #[test]
    fn a_server_that_stops_reading_cannot_hang_a_call() {
        // Larger than any pipe buffer.
        let text = "int a;\n".repeat(200_000);
        let (_tmp, root) = project(&[("a.c", &text)]);
        let Some(cmd) = fake_server(&root, true) else { return };
        let pool = LspPool::new(Some(root.clone()))
            .with_server_override(LanguageKind::Cpp, cmd)
            .with_timeouts(
                Duration::from_secs(10),
                Duration::from_millis(500),
                Duration::from_secs(600),
            );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(pool.hover(&root.join("a.c"), 1, 5).map(|_| ()));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the call respects its timeout");
        assert!(matches!(result, Err(LspError::Timeout { .. })), "{result:?}");
    }

    #[test]
    fn workspace_language_comes_from_sources_or_a_clear_error() {
        let (_tmp, root) = project(&[("c/a.c", ""), ("empty/notes.txt", "")]);
        assert_eq!(detect_workspace_language(&root.join("c")), Some(LanguageKind::Cpp));
        let pool = LspPool::new(Some(root.join("empty")));
        let err = pool.workspace_symbols("x", None, None).unwrap_err().to_string();
        assert!(err.contains("pass `language`"), "{err}");
    }

    #[test]
    fn live_clangd_follows_edits_made_behind_its_back() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let (_tmp, root) = project(&[
            (
                "include/geo.h",
                "int escala(int v, int f);\n#define DOBRO(x) escala((x), 2)\n",
            ),
            (
                "src/geo.c",
                "#include \"geo.h\"\nint escala(int v, int f) { return v * f; }\n",
            ),
            (
                "src/main.c",
                "#include \"geo.h\"\nint usa(void);\nint main(void) { return escala(1, 2) + usa(); }\n",
            ),
            (
                "src/uso.c",
                "#include \"geo.h\"\nint usa(void) { return escala(3, 4); }\n",
            ),
            ("CMakeLists.txt", ""),
        ]);
        std::fs::write(
            root.join("compile_commands.json"),
            compile_db(&root, &["src/geo.c", "src/main.c", "src/uso.c"]),
        )
        .unwrap();
        let pool = LspPool::new(Some(root.clone()));
        let main = root.join("src/main.c");
        let at = (3, 25);
        assert!(pool.hover(&root.join("src/uso.c"), 2, 24).unwrap().is_some());
        let clean = pool.diagnostics(&main, None).unwrap();
        assert!(clean.complete && clean.items.is_empty(), "{clean:?}");

        // Diagnostics follow a header, in both directions, although `main.c` never changes.
        let header = read(&root, "include/geo.h");
        std::fs::write(root.join("include/geo.h"), header.replace("int v, int f", "int v")).unwrap();
        let broken = pool.diagnostics(&main, None).unwrap();
        assert!(broken.items.iter().any(|d| d.severity == "error"), "{broken:?}");
        std::fs::write(root.join("include/geo.h"), &header).unwrap();
        let fixed = pool.diagnostics(&main, None).unwrap();
        assert!(fixed.complete && fixed.items.is_empty(), "{fixed:?}");

        // One open and one never opened file change: positions move and a use appears.
        for f in ["src/uso.c", "src/geo.c"] {
            std::fs::write(
                root.join(f),
                format!("// one line\n// another line\n{}", read(&root, f)),
            )
            .unwrap();
        }
        std::fs::write(
            root.join("src/uso.c"),
            read(&root, "src/uso.c") + "int mais(void) { return escala(9, 9); }\n",
        )
        .unwrap();
        let refs = pool.references(&main, at.0, at.1, true).unwrap();
        for r in &refs {
            let line = read(&root, r.file.strip_prefix(&root).unwrap().to_str().unwrap());
            let line = line.lines().nth(r.line as usize - 1).unwrap().to_string();
            assert!(line.contains("escala"), "{}:{}: {line}", r.file.display(), r.line);
        }
        let uses = |n: &str| refs.iter().filter(|r| r.file.ends_with(n)).count();
        assert_eq!((uses("uso.c"), uses("geo.c")), (2, 1), "{refs:?}");

        let out = rename_ready(&pool, &main, at, "fator");
        assert!(out.applied, "{out:?}");
        assert!(read(&root, "src/uso.c").starts_with("// one line\n// another line\n"));
        assert!(read(&root, "src/uso.c").contains("mais(void) { return fator(9, 9)"));
        assert!(!read(&root, "src/geo.c").contains("escala"));
        // The macro body is out of clangd's reach: say so.
        let left = out.leftovers.unwrap();
        assert!(!out.complete && left.total == 1, "{left:?}");
        assert_eq!((left.items[0].kind, left.items[0].line), (LeftoverKind::Macro, 2));
    }

    #[test]
    fn live_clangd_without_a_compile_db_never_writes_a_partial_rename() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let main_c = "#include \"geo.h\"\nstatic int own(int n) { return n; }\nint main(void) { int k = escala(1, 2); return own(k); }\n";
        let (_tmp, root) = project(&[
            ("geo.h", "int escala(int v, int f);\n"),
            (
                "geo.c",
                "#include \"geo.h\"\nint escala(int v, int f) { return v * f; }\n",
            ),
            ("main.c", main_c),
            ("Makefile", "all:\n"),
        ]);
        let pool = LspPool::new(Some(root.clone()));
        let main = root.join("main.c");
        let out = pool.rename(&main, 3, 27, "fator", true).unwrap();
        assert!(!out.applied && !out.complete, "{out:?}");
        assert!(out.note.unwrap().contains("compile_commands.json"));
        assert_eq!(read(&root, "main.c"), main_c);
        for (at, local) in [((3, 27), false), ((3, 22), true), ((2, 12), true)] {
            let note = pool.cross_file_note(&main, at.0, at.1, None);
            assert_eq!(note.is_none(), local, "{at:?}: {note:?}");
        }
        // Symbols other files cannot see are still renamed.
        assert!(rename_ready(&pool, &main, (3, 22), "total").complete);
        assert!(rename_ready(&pool, &main, (2, 12), "same").complete);
        assert_eq!(
            read(&root, "main.c"),
            main_c
                .replace("own", "same")
                .replace("int k", "int total")
                .replace("(k)", "(total)")
        );
    }

    #[test]
    fn live_rust_analyzer_follows_edits_and_reports_what_it_cannot_check() {
        if !has_tools(&["rust-analyzer", "cargo"]) {
            return;
        }
        let manifest = "[workspace]\n[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = "mod uso;\npub fn soma(a: i32) -> i32 { a }\nmacro_rules! m { () => { soma(1) }; }\npub fn n() -> i32 { m!() }\n";
        let uso = "use crate::soma;\npub struct P { pub r#type: i32 }\npub fn p(r#type: i32) -> P { let _ = soma(r#type); P { r#type } }\n";
        let (_tmp, root) = project(&[("Cargo.toml", manifest), ("src/lib.rs", lib), ("src/uso.rs", uso)]);
        let pool = LspPool::new(Some(root.clone())).with_timeouts(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(600),
        );
        let file = |n: &str| root.join(n);
        for _ in 0..60 {
            if pool.hover(&file("src/uso.rs"), 3, 38).unwrap().is_some() && pool.busy(&file("src/uso.rs")).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }

        // An open file changes on disk, and a new one appears.
        std::fs::write(
            file("src/uso.rs"),
            format!("// one\n// two\n{uso}pub fn extra() -> i32 {{ soma(7) }}\n"),
        )
        .unwrap();
        std::fs::write(file("src/novo.rs"), "pub fn novo() -> i32 { crate::soma(3) }\n").unwrap();
        std::fs::write(file("src/lib.rs"), format!("{lib}mod novo;\n")).unwrap();
        let found = pool.workspace_symbols("extra", None, None).unwrap();
        assert!(
            found.symbols.iter().any(|s| s.name == "extra") && !found.capped,
            "{found:?}"
        );
        let out = rename_ready(&pool, &file("src/lib.rs"), (2, 8), "adiciona");
        assert!(out.applied, "{out:?}");
        assert!(read(&root, "src/uso.rs").starts_with("// one\n// two\nuse crate::adiciona;\n"));
        assert!(read(&root, "src/uso.rs").contains("{ adiciona(7) }"));
        assert!(read(&root, "src/novo.rs").contains("crate::adiciona(3)"));
        let left = out.leftovers.unwrap();
        assert!(!out.complete && left.items[0].kind == LeftoverKind::Macro, "{left:?}");

        // Raw identifiers and field shorthand are legitimate edits.
        let out = rename_ready(&pool, &file("src/uso.rs"), (4, 20), "tipo");
        assert!(out.applied, "{out:?}");
        assert!(read(&root, "src/uso.rs").contains("pub struct P { pub tipo: i32 }"));
        assert!(
            read(&root, "src/uso.rs").contains("P { tipo: r#type }"),
            "{}",
            read(&root, "src/uso.rs")
        );

        // A clean result needs a `cargo check` that actually ran.
        std::fs::write(
            file("src/lib.rs"),
            read(&root, "src/lib.rs").replace("{ soma(1) }", "{ adiciona(1) }"),
        )
        .unwrap();
        let wait = Some(Duration::from_secs(60));
        let ok = pool.diagnostics(&file("src/lib.rs"), wait).unwrap();
        assert!(ok.complete, "{ok:?}");
        std::fs::write(file("Cargo.toml"), format!("{manifest}junk = = 1\n")).unwrap();
        let bad = pool.diagnostics(&file("src/lib.rs"), wait).unwrap();
        assert!(!bad.complete && bad.problem.is_some(), "{bad:?}");
        std::fs::write(file("Cargo.toml"), manifest).unwrap();
        let again = pool.diagnostics(&file("src/lib.rs"), wait).unwrap();
        assert!(again.complete, "{again:?}");
    }

    #[test]
    fn a_using_declaration_is_told_from_an_alias() {
        for (text, expected) in [
            ("using ns::X;\n", true),
            ("int main() { using ::a::ns::X; }\n", true),
            ("// one;\nusing /* two */ ns::X;\n", true),
            ("using Q = ns::X;\n", false),
            ("int using_it; ns::X x;\n", false),
        ] {
            let at = text.rfind("::X").unwrap() + 2;
            let line = text[..at].matches('\n').count() as u32;
            let character = (at - text[..at].rfind('\n').map_or(0, |i| i + 1)) as u32;
            let edit = RawEdit {
                start_line: line,
                start_char: character,
                end_line: line,
                end_char: character + 1,
                new_text: "Y".into(),
            };
            let found = !leftover::using_declaration_edits(text, &[edit]).is_empty();
            assert_eq!(found, expected, "{text}");
        }
        for (usr, renamed) in [
            ("c:@N@n@S@Box@F@Box#I#", "c:@N@n@S@Box"),
            ("c:@N@n@S@Box@F@~Box#", "c:@N@n@S@Box"),
            ("c:@N@n@S@Box@F@get#", "c:@N@n@S@Box@F@get#"),
            ("c:@F@Box#", "c:@F@Box#"),
            ("c:@N@n@ST>1#T@Box@FT@>1#TBox#t0.0#", "c:@N@n@ST>1#T@Box"),
            ("c:@N@n@S@Box@FT@>1#TgetBox#t0.0#", "c:@N@n@S@Box@FT@>1#TgetBox#t0.0#"),
        ] {
            assert_eq!(renamed_usr(usr), renamed);
        }
    }

    #[test]
    fn a_module_with_a_path_attribute_keeps_its_file() {
        let decl = "/// mod old;\n#[path = \"./other/x.rs\"]\npub(crate) mod old;\nmod plain;\n";
        let (_tmp, root) = project(&[("src/lib.rs", decl), ("src/other/x.rs", ""), ("src/plain.rs", "")]);
        let plan = |line: u32, start: u32, end: u32, from: &str, to: &str| {
            vec![
                Change::Edit {
                    file: root.join("src/lib.rs"),
                    edits: vec![RawEdit {
                        start_line: line,
                        start_char: start,
                        end_line: line,
                        end_char: end,
                        new_text: "new".into(),
                    }],
                },
                Change::Rename {
                    from: root.join(from),
                    to: root.join(to),
                    overwrite: false,
                },
            ]
        };
        let (kept, note) = keep_path_modules(plan(2, 15, 18, "src/other/x.rs", "src/other/new.rs"));
        assert!(kept.len() == 1 && note.unwrap().contains("#[path]"), "{kept:?}");
        let ordinary = plan(3, 4, 9, "src/plain.rs", "src/new.rs");
        assert_eq!(keep_path_modules(ordinary.clone()), (ordinary, None));
    }

    /// Renames of the same length, each right after the other: neither sizes nor
    /// timestamps tell clangd that the header changed.
    #[test]
    fn live_clangd_sees_a_header_edited_by_the_previous_rename() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let header =
            "#pragma once\nstruct S { int campo; int g0a(int x) const { return x + campo; } };\nint livre(int);\n";
        let b = "#include \"a.hpp\"\nint b(S s) { return s.g0a(1) + s.campo + livre(2); }\n";
        let c = "#include \"a.hpp\"\nint c(const S& s) { return s.g0a(3); }\n";
        let (_tmp, root) = project(&[
            ("include/a.hpp", header),
            ("src/a.cpp", "#include \"a.hpp\"\nint livre(int x) { return x; }\n"),
            ("src/b.cpp", b),
            ("src/c.cpp", c),
        ]);
        std::fs::write(
            root.join("compile_commands.json"),
            compile_db(&root, &["src/a.cpp", "src/b.cpp", "src/c.cpp"]),
        )
        .unwrap();
        let pool = LspPool::new(Some(root.clone()));
        let wait = Some(Duration::from_secs(60));
        pool.diagnostics(&root.join("src/c.cpp"), wait).unwrap();
        for i in 1..=6 {
            let new = format!("g{i}a");
            // From a use and from the declaration, in turns.
            let (file, at) = if i % 2 == 1 {
                ("src/b.cpp", (2, 24))
            } else {
                ("include/a.hpp", (2, 28))
            };
            let out = rename_ready(&pool, &root.join(file), at, &new);
            assert!(out.applied && out.complete, "{i}: {out:?}");
            for (file, text) in [("include/a.hpp", header), ("src/b.cpp", b), ("src/c.cpp", c)] {
                assert_eq!(read(&root, file), text.replace("g0a", &new), "{i}: {file}");
            }
            for file in ["src/b.cpp", "src/c.cpp"] {
                let clean = pool.diagnostics(&root.join(file), wait).unwrap();
                assert!(clean.complete && clean.items.is_empty(), "{i}: {file}: {clean:?}");
            }
        }
    }

    #[test]
    fn live_clangd_renames_uses_behind_a_using_declaration() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let main = "#include \"loja.hpp\"\nusing loja::Pedido;\nusing loja::fn;\nnamespace k { struct Pedido {}; Pedido w; }\nint main() { Pedido p(1); return loja::total(p) + fn(1) + fn(\"é\"); }\n";
        let (_tmp, root) = project(&[
            (
                "include/loja.hpp",
                "#pragma once\nnamespace loja {\nstruct Pedido { Pedido(int); };\nint total(const Pedido& p);\nint fn(int);\nint fn(const char*);\n}\n",
            ),
            ("src/main.cpp", main),
        ]);
        std::fs::write(root.join("compile_commands.json"), compile_db(&root, &["src/main.cpp"])).unwrap();
        let pool = LspPool::new(Some(root.clone()));
        let header = root.join("include/loja.hpp");
        let out = rename_ready(&pool, &header, (3, 8), "Ordem");
        assert!(out.applied && out.complete, "{out:?}");
        let renamed = main
            .replace("loja::Pedido", "loja::Ordem")
            .replace("{ Pedido p", "{ Ordem p");
        assert_eq!(read(&root, "src/main.cpp"), renamed);

        // The declaration names both overloads: renaming one of them cannot work.
        let out = rename_ready(&pool, &header, (5, 5), "gn");
        assert!(!out.applied && !out.complete, "{out:?}");
        assert_eq!(read(&root, "src/main.cpp"), renamed);
    }

    /// Qualified uses, whose answers say nothing about the `using` declarations, are asked about
    /// at the same time as the others: the outcome must not depend on which comes first.
    #[test]
    fn live_clangd_never_renames_one_overload_of_a_shared_using() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let header = "#pragma once\nnamespace util {\nint fmt(int);\nint fmt(double);\nint only(int);\nstruct item {};\nint item(int);\n}\n";
        let mut files = vec![("include/fmt.hpp".to_string(), header.to_string())];
        for i in 0..12 {
            let text = format!("#include \"fmt.hpp\"\nint a{i}() {{ return util::fmt({i}) + util::fmt({i}.5); }}\n");
            files.push((format!("src/a{i}.cpp"), text));
        }
        for i in 0..2 {
            let text = format!(
                "#include \"fmt.hpp\"\nusing util::fmt;\nusing util::only;\nusing util::item;\nint b{i}() {{ struct item t; (void)t; return fmt({i}) + fmt({i}.5) + only(1) + item(2); }}\n"
            );
            files.push((format!("src/b{i}.cpp"), text));
        }
        let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
        let (_tmp, root) = project(&files);
        let sources: Vec<&str> = files[1..].iter().map(|f| f.0).collect();
        std::fs::write(root.join("compile_commands.json"), compile_db(&root, &sources)).unwrap();
        for _ in 0..4 {
            let pool = LspPool::new(Some(root.clone()));
            // Both overloads, then the class and the function that share a name.
            for (at, old) in [((4, 5), "fmt"), ((3, 5), "fmt"), ((6, 8), "item"), ((7, 5), "item")] {
                let out = rename_ready(&pool, &root.join("include/fmt.hpp"), at, "novo");
                let note = out.note.clone().unwrap_or_default();
                assert!(!out.applied && !out.complete, "{out:?}");
                assert!(
                    note.contains("nothing was written") && note.contains(&format!("using ...::{old};")),
                    "{note}"
                );
                assert!(note.contains("src/b0.cpp"), "{note}");
            }
            for (name, text) in &files {
                assert_eq!(read(&root, name), *text, "{name}");
            }
        }
        // Another overload behind another declaration does not matter.
        let two = "namespace util { int only(double); }\nusing util::only;\nint c() { return only(2.5); }\n";
        std::fs::write(root.join("src/c.cpp"), two).unwrap();
        let sources: Vec<&str> = sources.into_iter().chain(["src/c.cpp"]).collect();
        std::fs::write(root.join("compile_commands.json"), compile_db(&root, &sources)).unwrap();
        // A declaration that brings in nothing else changes along with the function.
        let pool = LspPool::new(Some(root.clone()));
        let out = rename_ready(&pool, &root.join("include/fmt.hpp"), (5, 5), "novo");
        assert!(out.applied && out.complete && out.total_edits == 5, "{out:?}");
        assert!(read(&root, "src/b1.cpp").contains("using util::novo;"));
        assert_eq!(read(&root, "src/c.cpp"), two);
    }

    /// clangd cannot tell what a declaration in such a header names, and its index has the
    /// contents of the header only sometimes.
    #[test]
    fn live_clangd_never_renames_an_overload_behind_an_unclear_using() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let main = "#include \"a.hpp\"\n#include \"dep.hpp\"\nint x() { return f(1) + f(2.5); }\n";
        let dep = "#pragma once\nusing u::f;\ninline int dep() { return f(1); }\n";
        let (_tmp, root) = project(&[
            (
                "include/a.hpp",
                "#pragma once\nnamespace u { int f(int); int f(double); }\n",
            ),
            ("include/dep.hpp", dep),
            ("src/x.cpp", main),
        ]);
        std::fs::write(root.join("compile_commands.json"), compile_db(&root, &["src/x.cpp"])).unwrap();
        for _ in 0..4 {
            let _ = std::fs::remove_dir_all(root.join(".cache"));
            let pool = LspPool::new(Some(root.clone()));
            let out = rename_ready(&pool, &root.join("include/a.hpp"), (2, 19), "g");
            let note = out.note.clone().unwrap_or_default();
            assert!(!out.applied && note.contains("nothing was written"), "{out:?}");
            assert!(note.contains("include/dep.hpp:2"), "{note}");
            assert_eq!(
                (read(&root, "src/x.cpp"), read(&root, "include/dep.hpp")),
                (main.into(), dep.into())
            );
        }
    }

    #[test]
    fn live_clangd_reports_plain_uses_in_files_that_miss_a_header() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let good = "#include \"m.hpp\"\nusing namespace m;\nint f(const Nodo& n) { return n.v; }\n";
        // Fine for the compiler: the missing header and the unknown name are disabled.
        let ported = "#include \"m.hpp\"\n#ifdef _WIN32\n#include <none/windows.h>\nNodo w;\n#endif\nint g(m::Nodo n) { return n.v; }\n";
        // Through a header that is found, and in another that only this source includes.
        let lost =
            "#include \"all.hpp\"\n#include \"part.hpp\"\nusing namespace m;\nint h(const Nodo& n) { return n.v; }\n";
        let (_tmp, root) = project(&[
            (
                "include/m.hpp",
                "#pragma once\nnamespace m { struct Nodo { int v; }; }\n",
            ),
            ("include/all.hpp", "#pragma once\n#include \"gone/m.hpp\"\n"),
            (
                "include/part.hpp",
                "#pragma once\ninline int part(Nodo n) { return n.v; }\n",
            ),
            ("src/good.cpp", good),
            ("src/ported.cpp", ported),
            ("src/lost.cpp", lost),
        ]);
        let header = root.join("include/m.hpp");
        let db = root.join("compile_commands.json");
        std::fs::write(&db, compile_db(&root, &["src/good.cpp", "src/ported.cpp"])).unwrap();
        let pool = LspPool::new(Some(root.clone()));
        std::fs::remove_file(root.join("include/part.hpp")).unwrap();
        std::fs::remove_file(root.join("src/lost.cpp")).unwrap();
        let out = rename_ready(&pool, &header, (2, 22), "Vert");
        assert!(out.applied && out.complete, "{out:?}");
        drop(pool);

        for (name, text) in [
            (
                "include/part.hpp",
                "#pragma once\ninline int part(Vert n) { return n.v; }\n",
            ),
            ("src/lost.cpp", &lost.replace("Nodo", "Vert")),
        ] {
            std::fs::write(root.join(name), text).unwrap();
        }
        std::fs::write(
            &db,
            compile_db(&root, &["src/good.cpp", "src/ported.cpp", "src/lost.cpp"]),
        )
        .unwrap();
        let pool = LspPool::new(Some(root.clone()));
        let out = rename_ready(&pool, &header, (2, 22), "Item");
        assert!(out.applied && !out.complete, "{out:?}");
        let note = out.note.clone().unwrap_or_default();
        assert!(note.contains("still used 2 time(s)"), "{note}");
        let listed: Vec<PathBuf> = out.leftovers.unwrap().items.into_iter().map(|l| l.file).collect();
        assert_eq!(listed, [root.join("include/part.hpp"), root.join("src/lost.cpp")]);
    }

    /// Each open file costs clangd tens of MB if its headers are large.
    #[test]
    fn live_clangd_keeps_few_of_the_files_a_rename_edits_open() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let source =
            |i: usize| format!("#include \"core.hpp\"\nint f{i}(core::Nodo& n) {{ return n.get() + n.id; }}\n");
        let (_tmp, root, names) = many_sources(30, source);
        let pool = LspPool::new(Some(root.clone()));
        let header = root.join("include/core.hpp");
        let mut now = (String::from("get"), String::from("id"));
        for (at, new) in [((3, 27), "ler"), ((3, 19), "num"), ((3, 28), "obter")] {
            let out = rename_ready(&pool, &header, at, new);
            assert!(out.applied && out.complete && out.total_edits >= 31, "{out:?}");
            if at.1 == 19 {
                now.1 = new.into();
            } else {
                now.0 = new.into();
            }
            for (i, name) in names.iter().enumerate() {
                let text = source(i).replace("get", &now.0).replace(".id", &format!(".{}", now.1));
                assert_eq!(read(&root, name), text, "{name}");
            }
            let client = pool.existing_client(LanguageKind::Cpp, &root).unwrap();
            assert!(client.open_document_count() <= MAX_KEPT_CHANGES);
        }
    }

    /// A project of `n` sources that include `include/core.hpp`; `source(i)` is their text.
    fn many_sources(n: usize, source: impl Fn(usize) -> String) -> (tempfile::TempDir, PathBuf, Vec<String>) {
        let core = "#pragma once\nnamespace core {\nstruct Nodo { int id; int get() const { return id; } };\n}\nstruct Outra { int get() const { return 7; } };\n";
        let (tmp, root) = project(&[("include/core.hpp", core)]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let names: Vec<String> = (0..n).map(|i| format!("src/f{i}.cpp")).collect();
        for (i, name) in names.iter().enumerate() {
            std::fs::write(root.join(name), source(i)).unwrap();
        }
        let listed: Vec<&str> = names.iter().map(String::as_str).collect();
        std::fs::write(root.join("compile_commands.json"), compile_db(&root, &listed)).unwrap();
        (tmp, root, names)
    }

    #[test]
    fn live_clangd_completes_a_using_rename_in_many_files_or_writes_nothing() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let source = |i: usize| {
            format!(
                "#include \"core.hpp\"\nusing core::Nodo;\nint f{i}(const Nodo& n) {{ Nodo c = n; return c.get(); }}\n"
            )
        };
        // clangd 14 renames in 50 files at most, whatever its flags.
        let unlimited = find_tool("clangd").is_some_and(|p| {
            clangd_limit_args(&p)
                .iter()
                .any(|a| a.starts_with("--rename-file-limit"))
        });
        let n = if unlimited { 70 } else { 45 };
        let (_tmp, root, names) = many_sources(n, source);
        let header = root.join("include/core.hpp");
        let mut pool = LspPool::new(Some(root.clone()));

        // No time to ask about any use.
        pool.rename_budget = Duration::ZERO;
        let out = rename_ready(&pool, &header, (3, 8), "Vert");
        let note = out.note.clone().unwrap_or_default();
        assert!(!out.applied && !out.complete, "{out:?}");
        assert!(
            note.contains("nothing was written") && note.contains(&format!("{0} of {0}", 3 * n)),
            "{note}"
        );
        for (i, name) in names.iter().enumerate() {
            assert_eq!(read(&root, name), source(i));
        }

        pool.rename_budget = Duration::from_secs(300);
        let out = rename_ready(&pool, &header, (3, 8), "Vert");
        assert!(out.applied && out.complete && out.leftovers.is_none(), "{out:?}");
        for (i, name) in names.iter().enumerate() {
            assert_eq!(read(&root, name), source(i).replace("Nodo", "Vert"), "{name}");
        }
        let client = pool.existing_client(LanguageKind::Cpp, &root).unwrap();
        assert!(client.open_document_count() <= MAX_KEPT_CHANGES);
        drop(client);

        // The next call sees what this one wrote, although not every file was kept open.
        let out = rename_ready(&pool, &header, (3, 27), "valor");
        assert!(out.applied && out.complete, "{out:?}");
        for (i, name) in names.iter().enumerate() {
            let text = source(i).replace("Nodo", "Vert").replace("get", "valor");
            assert_eq!(read(&root, name), text, "{name}");
        }
    }

    #[test]
    fn live_clangd_reports_unresolved_member_uses_in_many_files() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let source = |i: usize, class: &str| {
            format!(
                "#include \"core.hpp\"\nint f{i}() {{ Outra o; int x = o.get(); {class} c; return x + c.get(); }}\n"
            )
        };
        // Every third file names a class that does not exist.
        let broken = |i: usize| source(i, if i % 3 == 0 { "Falta" } else { "core::Nodo" });
        let (_tmp, root, _) = many_sources(48, broken);
        let pool = LspPool::new(Some(root.clone()));
        let out = rename_ready(&pool, &root.join("include/core.hpp"), (3, 27), "valor");
        let note = out.note.clone().unwrap_or_default();
        assert!(
            out.applied && !out.complete && note.contains("still used 16 time(s)"),
            "{out:?}"
        );
        let left = out.leftovers.unwrap();
        // The 48 uses and the declaration of the other class are counted, not listed.
        assert_eq!((left.total, left.items.len()), (65, 5), "{left:?}");
        assert!(left.items.iter().all(|l| l.line == 2 && l.kind == LeftoverKind::Code));

        // The same project without errors: the other class does not matter.
        let (_tmp, root, _) = many_sources(48, |i| source(i, "core::Nodo"));
        let mut pool = LspPool::new(Some(root.clone()));
        let header = root.join("include/core.hpp");
        let out = rename_ready(&pool, &header, (3, 27), "valor");
        assert!(out.applied && out.complete && out.total_edits == 49, "{out:?}");

        // Uses nobody looked at are never taken for another symbol's.
        pool.rename_budget = Duration::ZERO;
        let out = rename_ready(&pool, &header, (5, 20), "get2");
        assert!(out.applied && out.complete && out.leftovers.is_none(), "{out:?}");
        std::fs::write(root.join("src/f0.cpp"), broken(0).replace("get", "valor")).unwrap();
        let out = rename_ready(&pool, &header, (3, 27), "ler");
        let note = out.note.clone().unwrap_or_default();
        assert!(!out.complete && note.contains("no time to check 2 of them"), "{out:?}");
    }

    #[test]
    fn live_clangd_tells_namesakes_behind_using_declarations_apart() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let one = "#include \"n.hpp\"\nusing a::Nodo;\nint f(const Nodo& q) { auto p = Nodo(q.v); return p.v; }\n";
        let two = "#include \"n.hpp\"\nusing b::Nodo;\nint g() { Nodo p; return p.w; }\n";
        let (_tmp, root) = project(&[
            (
                "include/n.hpp",
                "#pragma once\nnamespace a {\nstruct Nodo { int v; explicit Nodo(int x) : v(x) {} };\n}\nnamespace b { struct Nodo { int w = 0; }; }\n",
            ),
            ("src/one.cpp", one),
            ("src/two.cpp", two),
        ]);
        let db = compile_db(&root, &["src/one.cpp", "src/two.cpp"]);
        std::fs::write(root.join("compile_commands.json"), db).unwrap();
        // Wherever the rename starts: the class, the `using` declaration, a use and a constructor.
        let mut old = "Nodo";
        for (file, at, new) in [
            ("include/n.hpp", (3, 8), "Vert"),
            ("src/one.cpp", (2, 10), "Nodo"),
            ("src/one.cpp", (3, 13), "Item"),
            ("src/one.cpp", (2, 10), "Nodo"),
            ("src/one.cpp", (3, 33), "Elem"),
        ] {
            let pool = LspPool::new(Some(root.clone()));
            // clangd 14 finds the declaration and the class at some of these, and refuses.
            let ambiguous = |e: LspError| e.to_string().contains("multiple symbols");
            if at != (3, 8)
                && pool
                    .rename(&root.join(file), at.0, at.1, new, false)
                    .is_err_and(ambiguous)
            {
                continue;
            }
            let out = rename_ready(&pool, &root.join(file), at, new);
            assert!(out.applied && out.complete, "{old} to {new}: {out:?}");
            assert_eq!(read(&root, "src/one.cpp"), one.replace("Nodo", new));
            assert_eq!(read(&root, "src/two.cpp"), two);
            old = new;
        }
    }

    #[test]
    fn a_cancelled_rename_stops_while_it_asks_about_uses() {
        if !has_tools(&["clangd"]) {
            return;
        }
        let (_tmp, root, _) = many_sources(3, |i| {
            format!("#include \"core.hpp\"\nusing core::Nodo;\nint f{i}(Nodo n) {{ return n.id; }}\n")
        });
        let header = root.join("include/core.hpp");
        let pool = LspPool::new(Some(root.clone()));
        let (_, client) = pool.file_client(&header, None).unwrap();
        let uses = [CodeUse {
            file: root.join("src/f0.cpp"),
            line: 2,
            character: 7,
            qualified: false,
        }];
        let survey = Survey {
            client: &client,
            name: "Nodo",
            target: &HashSet::new(),
            using: true,
            enough: &|_, _| false,
            deadline: Instant::now() + Duration::from_secs(300),
            cancel: Some(&AtomicBool::new(true)),
        };
        let before = client.open_document_count();
        assert!(matches!(survey.run(&uses), Err(LspError::Cancelled)));
        assert_eq!(client.open_document_count(), before);
    }

    #[test]
    fn live_rust_analyzer_byte_order_marks_paths_and_unlinked_files() {
        if !has_tools(&["rust-analyzer", "cargo"]) {
            return;
        }
        let (_tmp, root) = project(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            (
                "a/src/lib.rs",
                "pub mod b;\npub fn soma(a: i32) -> i32 { a }\n#[path = \"outro/x.rs\"]\npub mod especial;\npub struct P { pub xy: i32 }\n",
            ),
            (
                "a/src/b.rs",
                "\u{feff}use crate::{soma, P}; pub fn p(xy: i32) -> P { P { xy } }\npub fn t() -> i32 { soma(1) }\n",
            ),
            ("a/src/outro/x.rs", "pub fn e() -> i32 { 1 }\n"),
        ]);
        let pool = LspPool::new(Some(root.clone())).with_timeouts(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(600),
        );
        let lib = root.join("a/src/lib.rs");
        let wait = Some(Duration::from_secs(90));
        let clean = pool.diagnostics(&lib, wait).unwrap();
        assert!(clean.complete && clean.items.is_empty(), "{clean:?}");

        // `solto.rs` appears while the server is running, below a manifest but in no crate.
        std::fs::write(root.join("solto.rs"), "pub fn main() { let x: i32 = \"a\"; }\n").unwrap();
        let loose = pool.diagnostics(&root.join("solto.rs"), wait).unwrap();
        assert!(!loose.complete && loose.problem.is_some(), "{loose:?}");
        assert_eq!(pool.unlinked_note(&root.join("solto.rs"), None), Some(UNLINKED_FILE));
        assert_eq!(pool.unlinked_note(&lib, None), None);

        // `b.rs` was only read by the server itself, byte order mark included.
        let out = rename_ready(&pool, &lib, (2, 8), "total");
        assert!(out.applied && out.complete, "{out:?}");
        assert!(read(&root, "a/src/b.rs").starts_with("\u{feff}use crate::{total, P};"));
        assert!(read(&root, "a/src/b.rs").contains("{ total(1) }"));
        assert!(rename_ready(&pool, &lib, (5, 20), "campo").applied);
        assert!(read(&root, "a/src/b.rs").contains("P { campo: xy }"));

        let out = rename_ready(&pool, &lib, (4, 9), "esp");
        assert!(out.applied && out.note.unwrap().contains("#[path]"));
        assert!(root.join("a/src/outro/x.rs").is_file() && read(&root, "a/src/lib.rs").contains("pub mod esp;"));
        let compiles = pool.diagnostics(&lib, wait).unwrap();
        assert!(compiles.complete && compiles.items.is_empty(), "{compiles:?}");
    }

    #[test]
    fn loose_rust_files_are_never_reported_as_clean() {
        let (_tmp, root) = project(&[("s.rs", "fn main() { let x: i32 = \"a\"; }\n")]);
        if !outside_cargo_project(&root.join("s.rs")) {
            eprintln!("skipped: the temporary directory is inside a Cargo project");
            return;
        }
        let pool = LspPool::new(Some(root.clone()));
        let out = pool.diagnostics(&root.join("s.rs"), None).unwrap();
        assert!(!out.complete && out.problem.unwrap().contains("Cargo"));
        assert!(pool.hover(&root.join("s.rs"), 1, 17).is_err());
        assert_eq!(pool.server_count(), 0);
    }
}
