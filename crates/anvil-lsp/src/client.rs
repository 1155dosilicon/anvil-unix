//! Stateful LSP client managing a single language server child process.

use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anvil_core::scratch::ScratchDir;
use serde_json::{json, Value};

use crate::edit::{apply_workspace_edit, project_roots, EditPolicy, FileChange};
use crate::error::{LspError, Result};
use crate::leftover::word_offsets;
use crate::protocol::{frame_message, read_message};
use crate::scan::{epoch_nanos, hash_bytes, walk, Stamp, MAX_WALK_ENTRIES};
use crate::types::{
    is_cpp_header, severity_name, symbol_kind_name, CallHierarchyEntry, CallHierarchyItem, DiagnosticItem,
    ExpandedMacro, HoverInfo, LanguageKind, LocationItem, SymbolItem,
};
use crate::uri::{normalize_uri, path_to_uri, uri_to_path};

/// How long a rust-analyzer that never sends `experimental/serverStatus` is
/// considered "starting up" before falling back to `$/progress` tracking.
const STATUS_GRACE: Duration = Duration::from_secs(20);

/// Matches rust-analyzer and clangd return at most for one `workspace/symbol` query. Their
/// own defaults (128 and 100) cut broad searches without saying so.
pub const SYMBOL_SEARCH_LIMIT: usize = 2_000;
/// Changed files handed to the server one by one. Beyond this, clangd is restarted (it
/// re-indexes what changed) and rust-analyzer is told to reload them from disk.
pub(crate) const MAX_SYNCED_CHANGES: usize = 64;
/// Files left open in clangd only because a rename or somebody else changed them. Each one can
/// hold 50 MB. Beyond this clangd is restarted as well.
pub(crate) const MAX_KEPT_CHANGES: usize = 16;
/// Name of the private temporary directory of each clangd.
const CLANGD_TEMP_PREFIX: &str = "anvil-clangd-";
/// rust-analyzer keeps publishing for a while after `cargo check` ends, one diagnostic more
/// each time: the list is final only when nothing arrived for this long.
const FLYCHECK_QUIET: Duration = Duration::from_millis(150);
/// The same when nothing at all was published for the file since the check began.
const FLYCHECK_FLUSH: Duration = Duration::from_millis(250);

/// Whether `new` is an older, shorter list than `current` of the same `cargo check`:
/// rust-analyzer adds rustc diagnostics one by one from several threads, so lists can arrive
/// out of order. Clearing the file removes every rustc item, and fixing an error found by
/// rust-analyzer itself removes others: those lists are current.
fn is_outdated_list(current: &[DiagnosticItem], new: &[DiagnosticItem]) -> bool {
    let from_check = |d: &DiagnosticItem| matches!(d.source.as_deref(), Some("rustc" | "clippy"));
    new.len() < current.len()
        && new.iter().any(from_check)
        && new.iter().all(|d| current.contains(d))
        && current.iter().filter(|d| !new.contains(d)).all(from_check)
}

/// Code of the hint rust-analyzer gives for a file that is in no crate.
const UNLINKED_CODE: &str = "unlinked-file";
pub(crate) const UNLINKED_FILE: &str = "no `mod` declaration includes this file, so it is not compiled or checked";

fn is_unlinked_list(items: &[DiagnosticItem]) -> bool {
    items.iter().any(|d| d.code.as_deref() == Some(UNLINKED_CODE))
}

/// clang gives up after a number of errors (`-ferror-limit`, 19 by default) and says so with
/// one more. That one is not a problem of the file, and the list is not complete.
fn without_limit_marker(mut items: Vec<DiagnosticItem>) -> DiagnosticsResult {
    let found = items.len();
    items.retain(|d| {
        d.code.as_deref() != Some("fatal_too_many_errors")
            && !d
                .message
                .to_lowercase()
                .contains("too many errors emitted, stopping now")
    });
    let stopped = items.len() < found;
    DiagnosticsResult {
        items,
        complete: !stopped,
        problem: stopped.then(|| {
            "clang stopped at its error limit (-ferror-limit): the counts are minimums and more errors follow; fix these and call again".to_string()
        }),
    }
}

/// Specification for launching a language server process.
#[derive(Debug, Clone)]
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, std::ffi::OsString)>,
}

struct OpenDoc {
    path: PathBuf,
    version: i64,
    content: String,
    /// `None` when the file was too fresh to trust its timestamps.
    stamp: Option<Stamp>,
    /// Kept open. Otherwise the file closes with the last [`Probe`] on it.
    pinned: bool,
    /// Open only because its text changed: no query asked about it yet.
    unasked: bool,
    probes: usize,
}

/// A file open only as long as some question about it takes.
pub(crate) struct Probe<'a> {
    client: &'a LspClient,
    uri: String,
}

impl Drop for Probe<'_> {
    fn drop(&mut self) {
        self.client.close_probe(&self.uri);
    }
}

/// What one use of a name means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Meaning {
    /// None if clangd cannot tell.
    pub usrs: Vec<String>,
    /// Taken from the occurrences the index has of a symbol. Unlike an answer about the use
    /// itself, it does not tell whether the name comes from a `using` declaration.
    pub inferred: bool,
}

/// Where a name is (0-based line and UTF-16 character) and what it means there.
pub(crate) type Meanings = HashMap<(PathBuf, u32, u32), Meaning>;

/// What clangd said about uses of names, valid until a file changes.
#[derive(Default)]
struct KnownMeanings {
    /// Counts the changes, so an answer about older text is not kept.
    generation: u64,
    known: Meanings,
    /// Whether each of these files has errors.
    broken: HashMap<PathBuf, bool>,
}

/// What [`LspClient::refresh`] knows about files on disk.
#[derive(Default)]
struct DiskState {
    last_scan: Option<Instant>,
    /// Files changed since the server started and already reported to it.
    seen: HashMap<PathBuf, (Option<Stamp>, u64)>,
}

/// Outcome of [`LspClient::refresh`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    Current,
    /// Too much changed to patch the running server: start a new one.
    Restart,
}

/// Extent of a function and position of its name (0-based line, UTF-16 character).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FunctionRange {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub name: (u32, u32),
}

/// Published diagnostics of one document.
struct Published {
    seq: u64,
    /// Document version they belong to (not every server says).
    version: Option<i64>,
    items: Vec<DiagnosticItem>,
}

/// A problem the server itself reports (`experimental/serverStatus` health).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerProblem {
    pub fatal: bool,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncState {
    Unchanged,
    Opened,
    Changed,
}

/// Result of [`LspClient::diagnostics`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsResult {
    pub items: Vec<DiagnosticItem>,
    /// `false` when the wait ended before the server finished analysing (cold start,
    /// slow `cargo check`) or could not analyse the file at all (see `problem`).
    pub complete: bool,
    /// Why the file could not be checked; waiting longer does not help.
    pub problem: Option<String>,
}

#[derive(Default)]
struct DiagStore {
    by_uri: HashMap<String, Published>,
    /// Raw LSP diagnostics per URI (sent back as `codeAction` context).
    raw_by_uri: HashMap<String, Vec<Value>>,
    seq: u64,
    /// `experimental/serverStatus` (rust-analyzer) was received at least once.
    status_seen: bool,
    /// Last `quiescent` flag from `experimental/serverStatus`.
    quiescent: bool,
    status_message: Option<String>,
    /// Problem reported with the last status (`health` other than `ok`).
    problem: Option<ServerProblem>,
    /// Number of `experimental/serverStatus` notifications received.
    status_seq: u64,
    /// Non-flycheck `$/progress` tokens in flight → title (indexing, loading, ...).
    active_progress: HashMap<String, String>,
    /// Changes applied by server-initiated `workspace/applyEdit` requests.
    applied_changes: Vec<FileChange>,
    /// Last error from a refused/failed server-initiated `workspace/applyEdit`.
    last_apply_edit_error: Option<String>,
    /// Number of `rust-analyzer/flycheck/*` progress runs currently in flight.
    flycheck_active: usize,
    /// Flycheck runs begun so far, and the number of the last one that ended.
    flycheck_begun: u64,
    flycheck_ended: u64,
    /// First run that has seen every change made so far.
    flycheck_wanted: u64,
    /// When diagnostics of any file last arrived.
    last_publish: Option<Instant>,
    /// `seq` at the time the latest flycheck began, used to detect whether a
    /// `publishDiagnostics` for that run has already arrived or is still flushing.
    flycheck_begin_seq: u64,
    /// Non-flycheck `$/progress` runs that began so far (clangd: background index).
    progress_begins: u64,
    /// Set by `reader_loop` on EOF / broken pipe so waiters wake and fail fast.
    disconnected: bool,
}

const MAX_STDERR_TAIL_BYTES: usize = 4096;

struct SharedState {
    pending: Mutex<HashMap<i64, Sender<Result<Value>>>>,
    diagnostics: Mutex<DiagStore>,
    diag_cv: Condvar,
    /// Where server-initiated `workspace/applyEdit` requests may write.
    server_edits: EditPolicy,
    /// Rolling tail of the language server's stderr for crash/startup diagnostics.
    stderr_tail: Mutex<Vec<u8>>,
}

impl SharedState {
    fn disconnected_error(&self) -> LspError {
        let raw = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
        let detail = if raw.is_empty() {
            None
        } else {
            let text = String::from_utf8_lossy(&raw);
            let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            if lines.is_empty() {
                None
            } else {
                let tail = lines[lines.len().saturating_sub(4)..].join(" | ");
                let clipped: String = tail.chars().take(400).collect();
                Some(clipped)
            }
        };
        LspError::Disconnected { detail }
    }
}

/// `ANVIL_UNTRUSTED=1`: keep rust-analyzer from running the project's build scripts,
/// proc-macros and `cargo check`. It is not a sandbox.
pub fn untrusted_mode() -> bool {
    std::env::var_os("ANVIL_UNTRUSTED").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Live connection to one language server (`rust-analyzer` or `clangd`).
pub struct LspClient {
    kind: LanguageKind,
    workspace_root: PathBuf,
    /// Framed messages for the writer thread. Callers never block on a server that stopped
    /// reading, so timeouts and cancellation always work and the reader never waits.
    outgoing: Sender<Vec<u8>>,
    /// The supervisor of the server process: it ends when the server and its children are gone.
    child: Mutex<Child>,
    supervision: anvil_core::process::Supervision,
    next_id: AtomicI64,
    shared: Arc<SharedState>,
    open_docs: Mutex<HashMap<String, OpenDoc>>,
    /// Never reused, so late diagnostics of a closed document are not mistaken for new ones.
    next_version: AtomicI64,
    disk: Mutex<DiskState>,
    meanings: Mutex<KnownMeanings>,
    /// Too many files changed to hand them over: start a new server, which reads them from disk.
    outgrown: AtomicBool,
    /// Files changed at or after this moment may be unknown to the server.
    disk_baseline: i128,
    /// Directories watched for changes besides the project itself (C/C++ include paths).
    extra_roots: Vec<PathBuf>,
    /// Something changed since the last `cargo check`.
    flycheck_dirty: AtomicBool,
    uses_flycheck: bool,
    /// rust-analyzer: readiness comes from `experimental/serverStatus`.
    expects_status: Arc<AtomicBool>,
    started: Instant,
    last_used: Mutex<Instant>,
    /// When the first document was opened (clangd starts indexing after it).
    first_open: Mutex<Option<Instant>>,
    shut_down: AtomicBool,
    /// clangd's own temporary directory: it leaves precompiled headers there when it is killed.
    scratch: Mutex<Option<ScratchDir>>,
    _reader: Option<JoinHandle<()>>,
    _stderr: Option<JoinHandle<()>>,
}

impl LspClient {
    /// Start `server_cmd` for `workspace_root` and complete the LSP `initialize` handshake.
    pub fn start(
        kind: LanguageKind,
        workspace_root: PathBuf,
        server_cmd: &ServerCommand,
        init_timeout: Duration,
    ) -> Result<Self> {
        Self::start_with_cancel(kind, workspace_root, server_cmd, init_timeout, Vec::new(), None)
    }

    /// Cancellable variant of [`Self::start`]; `extra_roots` are further directories whose
    /// changes matter to this server.
    pub fn start_with_cancel(
        kind: LanguageKind,
        workspace_root: PathBuf,
        server_cmd: &ServerCommand,
        init_timeout: Duration,
        extra_roots: Vec<PathBuf>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self> {
        // File timestamps come from a coarser clock that runs a few milliseconds behind.
        let disk_baseline = epoch_nanos(SystemTime::now() - Duration::from_millis(50));
        let mut cmd = Command::new(&server_cmd.program);
        cmd.args(&server_cmd.args)
            .current_dir(&workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &server_cmd.env {
            cmd.env(k, v);
        }
        // Without one, clangd uses the common directory as usual.
        let scratch = (kind == LanguageKind::Cpp)
            .then(|| ScratchDir::new(CLANGD_TEMP_PREFIX).ok())
            .flatten();
        if let Some(dir) = &scratch {
            cmd.env("TMPDIR", dir.path());
        }
        let (mut child, supervision) =
            anvil_core::process::spawn_supervised(&mut cmd).map_err(|source| LspError::Spawn {
                server: server_cmd.program.display().to_string(),
                source,
            })?;

        let stdin = child.stdin.take().ok_or(LspError::Disconnected { detail: None })?;
        let stdout = child.stdout.take().ok_or(LspError::Disconnected { detail: None })?;
        let stderr = child.stderr.take();

        let shared = Arc::new(SharedState {
            pending: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(DiagStore::default()),
            diag_cv: Condvar::new(),
            server_edits: EditPolicy::server_initiated(project_roots(&workspace_root)),
            stderr_tail: Mutex::new(Vec::new()),
        });

        let reader_shared = Arc::clone(&shared);
        let (outgoing, messages) = mpsc::channel();
        thread::spawn(move || writer_loop(stdin, messages));
        let reader_outgoing = outgoing.clone();
        let reader = thread::spawn(move || {
            reader_loop(stdout, reader_shared, reader_outgoing);
        });
        let expects_status = Arc::new(AtomicBool::new(false));

        let stderr_shared = Arc::clone(&shared);
        let stderr_handle = stderr.map(|mut err| {
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut tail = stderr_shared.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > MAX_STDERR_TAIL_BYTES {
                        let excess = tail.len() - MAX_STDERR_TAIL_BYTES;
                        tail.drain(..excess);
                    }
                }
            })
        });

        let mut client = Self {
            kind,
            workspace_root: workspace_root.clone(),
            outgoing,
            child: Mutex::new(child),
            supervision,
            next_id: AtomicI64::new(1),
            shared,
            open_docs: Mutex::new(HashMap::new()),
            next_version: AtomicI64::new(1),
            disk: Mutex::new(DiskState::default()),
            meanings: Mutex::default(),
            outgrown: AtomicBool::new(false),
            disk_baseline,
            extra_roots,
            flycheck_dirty: AtomicBool::new(false),
            uses_flycheck: false,
            expects_status,
            started: Instant::now(),
            last_used: Mutex::new(Instant::now()),
            first_open: Mutex::new(None),
            shut_down: AtomicBool::new(false),
            scratch: Mutex::new(scratch),
            _reader: Some(reader),
            _stderr: stderr_handle,
        };

        let root_uri = path_to_uri(&workspace_root)?;
        let mut init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": workspace_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "workspace".into()),
            }],
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "textDocument": {
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "typeDefinition": { "linkSupport": true },
                    "implementation": { "linkSupport": true },
                    "callHierarchy": {},
                    "references": {},
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    // `codeActionsInline`: clangd attaches its quick fixes to each diagnostic.
                    "publishDiagnostics": { "relatedInformation": true, "codeActionsInline": true },
                    "synchronization": { "didSave": true },
                    "rename": { "prepareSupport": false },
                    "codeAction": {
                        "isPreferredSupport": true,
                        "codeActionLiteralSupport": {
                            "codeActionKind": {
                                "valueSet": ["", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                                             "refactor.rewrite", "source", "source.organizeImports"]
                            }
                        }
                    }
                },
                "workspace": {
                    "symbol": {},
                    "workspaceFolders": true,
                    "applyEdit": true,
                    "workspaceEdit": {
                        "documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"]
                    },
                    "executeCommand": {}
                },
                // rust-analyzer: report readiness via `experimental/serverStatus`.
                "experimental": { "serverStatusNotification": true }
            },
            "clientInfo": {
                "name": "anvil",
                "version": anvil_core::ANVIL_VERSION
            }
        });
        if kind == LanguageKind::Rust {
            // By default rust-analyzer searches only types in `workspace/symbol` unless `#` is appended.
            init_params["initializationOptions"] = json!({
                "workspace": {
                    "symbol": {
                        "search": {
                            "kind": "all_symbols",
                            "limit": SYMBOL_SEARCH_LIMIT
                        }
                    }
                }
            });
            if untrusted_mode() {
                let options = &mut init_params["initializationOptions"];
                options["cargo"] = json!({ "buildScripts": { "enable": false } });
                options["procMacro"] = json!({ "enable": false });
                options["checkOnSave"] = json!(false);
            }
        } else if kind == LanguageKind::Cpp {
            // Applied by clangd only when no compile_commands.json / compile_flags.txt covers a file,
            // matching cc_build's default warning flags. clang stops after 19 errors by default.
            init_params["initializationOptions"] = json!({
                "fallbackFlags": ["-Wall", "-Wextra", "-ferror-limit=0"]
            });
        }

        let init_result = client.request_with_cancel("initialize", init_params, init_timeout, cancel)?;
        let server_name = init_result
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_rust_analyzer = kind == LanguageKind::Rust && server_name.eq_ignore_ascii_case("rust-analyzer");
        client.uses_flycheck = is_rust_analyzer && !untrusted_mode();
        client.expects_status.store(is_rust_analyzer, Ordering::Relaxed);

        client.notify("initialized", json!({}))?;
        Ok(client)
    }

    /// Why the server cannot give complete answers yet (`None` = ready).
    ///
    /// rust-analyzer reports readiness explicitly (`experimental/serverStatus`
    /// `quiescent`); for other servers any in-flight `$/progress` (clangd background
    /// indexing) counts as busy.
    pub fn busy(&self) -> Option<String> {
        let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        self.busy_locked(&store)
    }

    fn busy_locked(&self, store: &DiagStore) -> Option<String> {
        if store.disconnected {
            return None;
        }
        let server = self.kind.server_tool();
        if self.expects_status.load(Ordering::Relaxed) {
            if store.status_seen {
                if !store.quiescent {
                    let detail = store
                        .status_message
                        .as_deref()
                        .filter(|m| !m.trim().is_empty())
                        .map(|m| format!(": {}", m.trim()))
                        .unwrap_or_default();
                    return Some(format!("{server} is still loading/indexing the workspace{detail}"));
                }
                return None;
            }
            // Servers that never send a status fall back to progress tracking after a grace period.
            if self.started.elapsed() < STATUS_GRACE {
                return Some(format!("{server} is starting up"));
            }
        }
        if store.active_progress.is_empty() {
            return None;
        }
        let mut titles: Vec<&str> = store.active_progress.values().map(String::as_str).collect();
        titles.sort_unstable();
        titles.dedup();
        Some(format!("{server} is still working ({})", titles.join(", ")))
    }

    /// Problem the server reports about the project (broken manifest, failing build script).
    pub fn problem(&self) -> Option<ServerProblem> {
        let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.problem.clone()
    }

    /// clangd loads `compile_commands.json` and starts its background index only after
    /// the first `didOpen`, and announces it a moment later: `true` while that start may
    /// still be pending (no `$/progress` yet, nothing opened or opened less than `grace`
    /// ago). Until then cross-file answers (rename, references) cover open files only,
    /// although [`Self::busy`] reports nothing.
    pub fn index_start_pending(&self, grace: Duration) -> bool {
        if self.kind != LanguageKind::Cpp {
            return false;
        }
        let began = self
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress_begins
            > 0;
        if began {
            return false;
        }
        self.first_open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|t| t.elapsed() < grace)
    }

    /// Directories edits for this server may touch (see [`crate::edit::project_roots`]).
    pub fn edit_roots(&self) -> Vec<PathBuf> {
        project_roots(&self.workspace_root)
    }

    /// Wait up to `budget` for [`Self::busy`] to clear; returns `true` when ready.
    pub fn wait_ready(&self, budget: Duration) -> bool {
        self.wait_ready_with_cancel(budget, None).unwrap_or(false)
    }

    /// Cancellable variant of [`Self::wait_ready`].
    pub fn wait_ready_with_cancel(&self, budget: Duration, cancel: Option<&AtomicBool>) -> Result<bool> {
        let deadline = Instant::now() + budget;
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            if store.disconnected {
                return Ok(false);
            }
            if self.busy_locked(&store).is_none() {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            // Re-check periodically for cancellation and status grace period expiry.
            let wait = (deadline - now).min(Duration::from_millis(100));
            let (guard, _) = self
                .shared
                .diag_cv
                .wait_timeout(store, wait)
                .unwrap_or_else(|e| e.into_inner());
            store = guard;
        }
    }

    pub fn kind(&self) -> LanguageKind {
        self.kind
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn last_used(&self) -> Instant {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_alive(&self) -> bool {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        matches!(child.try_wait(), Ok(None))
    }

    fn touch(&self) {
        if let Ok(mut ts) = self.last_used.lock() {
            *ts = Instant::now();
        }
    }

    /// Number of documents currently open on the server.
    pub fn open_document_count(&self) -> usize {
        self.open_docs.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Ensure `file` is open and up to date with its on-disk content. Returns `(uri, changed)`.
    pub fn sync_document(&self, file: &Path) -> Result<(String, bool)> {
        let (uri, state) = self.sync_document_state(file)?;
        Ok((uri, state != SyncState::Unchanged))
    }

    fn sync_document_state(&self, file: &Path) -> Result<(String, SyncState)> {
        self.sync_open(file, true)
    }

    /// `pin`: keep the file open; otherwise count one more probe on it.
    fn sync_open(&self, file: &Path, pin: bool) -> Result<(String, SyncState)> {
        self.touch();
        let uri = path_to_uri(file)?;
        let (content, stamp) =
            read_source(file).map_err(|e| LspError::InvalidPath(format!("cannot read {}: {e}", file.display())))?;
        // Hold `open_docs` across `notify` so concurrent calls never send `didChange` before `didOpen`.
        let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(doc) = docs.get_mut(&uri) {
            doc.stamp = stamp;
            doc.pinned |= pin;
            doc.unasked &= !pin;
            doc.probes += usize::from(!pin);
            if doc.content == content {
                return Ok((uri, SyncState::Unchanged));
            }
            doc.content = content;
            self.send_change(&uri, doc, false)?;
            return Ok((uri, SyncState::Changed));
        }
        self.open_document(&mut docs, &uri, file, content, stamp)?;
        if let Some(doc) = docs.get_mut(&uri).filter(|_| !pin) {
            doc.pinned = false;
            doc.probes = 1;
        }
        Ok((uri, SyncState::Opened))
    }

    /// Open `file` until the returned value is dropped, unless something else keeps it open.
    pub(crate) fn probe(&self, file: &Path) -> Result<Probe<'_>> {
        let (uri, _) = self.sync_open(file, false)?;
        Ok(Probe { client: self, uri })
    }

    fn close_probe(&self, uri: &str) {
        let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        // Gone if the file was deleted meanwhile.
        let Some(doc) = docs.get_mut(uri) else { return };
        doc.probes = doc.probes.saturating_sub(1);
        if doc.pinned || doc.probes > 0 {
            return;
        }
        docs.remove(uri);
        let _ = self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.by_uri.remove(&normalize_uri(uri));
        store.raw_by_uri.remove(&normalize_uri(uri));
    }

    /// Answers of [`Self::usrs_in`] kept from earlier calls, and their generation.
    pub(crate) fn known_meanings(&self) -> (u64, Meanings) {
        let m = self.meanings.lock().unwrap_or_else(|e| e.into_inner());
        (m.generation, m.known.clone())
    }

    /// Keep answers for the next call, unless a file changed since `generation`.
    pub(crate) fn keep_meanings(&self, generation: u64, found: Meanings) {
        const MAX_KEPT: usize = 50_000;
        let mut m = self.meanings.lock().unwrap_or_else(|e| e.into_inner());
        if m.generation == generation {
            if m.known.len() + found.len() > MAX_KEPT {
                m.known.clear();
            }
            m.known.extend(found);
        }
    }

    /// Whether clangd finds errors in `file`; `None` if it does not say before `deadline`.
    pub(crate) fn is_broken(
        &self,
        file: &Path,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<bool>> {
        let generation = {
            let m = self.meanings.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&broken) = m.broken.get(file) {
                return Ok(Some(broken));
            }
            m.generation
        };
        let Ok(probe) = self.probe(file) else { return Ok(None) };
        let key = normalize_uri(&probe.uri);
        let broken = loop {
            let version = {
                let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
                docs.get(&probe.uri).map(|d| d.version)
            };
            let answer = {
                let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                let current = |p: &&Published| p.version.is_none_or(|v| Some(v) >= version);
                let published = store.by_uri.get(&key).filter(current);
                published.map(|p| p.items.iter().any(|d| d.severity == "error"))
            };
            if let Some(broken) = answer {
                break broken;
            }
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            if Instant::now() >= deadline || !self.is_alive() {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(20));
        };
        let mut m = self.meanings.lock().unwrap_or_else(|e| e.into_inner());
        if m.generation == generation {
            m.broken.insert(file.to_path_buf(), broken);
        }
        Ok(Some(broken))
    }

    fn forget_meanings(&self) {
        let mut m = self.meanings.lock().unwrap_or_else(|e| e.into_inner());
        m.generation += 1;
        m.known.clear();
        m.broken.clear();
    }

    /// Send the full text of `doc` as a new version. `force`: re-read included headers as well
    /// (clangd does not notice that they changed).
    fn send_change(&self, uri: &str, doc: &mut OpenDoc, force: bool) -> Result<()> {
        self.forget_meanings();
        doc.version = self.next_version.fetch_add(1, Ordering::Relaxed);
        let mut params = json!({
            "textDocument": { "uri": uri, "version": doc.version },
            "contentChanges": [{ "text": doc.content }],
        });
        if self.kind == LanguageKind::Cpp {
            // clangd extensions: always publish the diagnostics of this version, without debouncing.
            params["wantDiagnostics"] = json!(true);
            params["forceRebuild"] = json!(force);
        }
        self.flycheck_dirty.store(true, Ordering::Relaxed);
        self.notify("textDocument/didChange", params)
    }

    fn open_document(
        &self,
        docs: &mut HashMap<String, OpenDoc>,
        uri: &str,
        file: &Path,
        content: String,
        stamp: Option<Stamp>,
    ) -> Result<()> {
        {
            let mut first = self.first_open.lock().unwrap_or_else(|e| e.into_inner());
            first.get_or_insert_with(Instant::now);
        }
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": self.kind.lsp_language_id(file),
                    "version": version,
                    "text": content,
                }
            }),
        )?;
        docs.insert(
            uri.to_string(),
            OpenDoc {
                path: file.to_path_buf(),
                version,
                content,
                stamp,
                pinned: true,
                unasked: false,
                probes: 0,
            },
        );
        Ok(())
    }

    /// Bring the server up to date with every file changed on disk since it started: open
    /// documents (their text would otherwise stay the old one), other project files, and
    /// manifests. Call before any query. Cheap when nothing changed (one `stat` per file).
    pub fn refresh(&self, cancel: Option<&AtomicBool>) -> Result<Refresh> {
        let asked = Instant::now();
        self.touch();
        if self.outgrown.load(Ordering::Relaxed) {
            return Ok(Refresh::Restart);
        }
        let mut disk = self.disk.lock().unwrap_or_else(|e| e.into_inner());
        // Another call scanned while this one waited for the lock.
        if disk.last_scan.is_some_and(|t| t >= asked) {
            return Ok(Refresh::Current);
        }
        let started = Instant::now();
        let rust = self.kind == LanguageKind::Rust;
        let mut changed: Vec<PathBuf> = Vec::new();
        let mut events: Vec<Value> = Vec::new();
        {
            let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            let mut gone: Vec<String> = Vec::new();
            for (uri, doc) in docs.iter_mut() {
                match std::fs::metadata(&doc.path) {
                    Ok(meta) if doc.stamp == Some(Stamp::of(&meta)) => {}
                    Ok(_) => {
                        let Ok((content, stamp)) = read_source(&doc.path) else {
                            continue;
                        };
                        doc.stamp = stamp;
                        if doc.content != content {
                            doc.content = content;
                            self.send_change(uri, doc, false)?;
                            changed.push(doc.path.clone());
                            events.push(json!({ "uri": uri, "type": 2 }));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => gone.push(uri.clone()),
                    Err(_) => {}
                }
            }
            for uri in gone {
                self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }))?;
                if let Some(doc) = docs.remove(&uri) {
                    changed.push(doc.path);
                }
                let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                store.by_uri.remove(&normalize_uri(&uri));
                store.raw_by_uri.remove(&normalize_uri(&uri));
                events.push(json!({ "uri": uri, "type": 3 }));
            }
        }

        let mut roots = vec![self.workspace_root.clone()];
        roots.extend(self.extra_roots.iter().cloned());
        let kind = self.kind;
        let manifest = |p: &Path| p.file_name().is_some_and(|n| n == "Cargo.toml" || n == "build.rs");
        let found = walk(
            &roots,
            &|p| LanguageKind::from_path(p) == Some(kind) || if rust { manifest(p) } else { is_cpp_header(p) },
            MAX_WALK_ENTRIES,
        );
        // Files the server read by itself, now different.
        let mut fresh: Vec<(PathBuf, String)> = Vec::new();
        let mut reload = false;
        for (path, stamp) in &found.files {
            if !stamp.changed_since(self.disk_baseline) {
                continue;
            }
            let known = disk.seen.get(path).copied();
            if known.is_some_and(|(s, _)| s == Some(*stamp)) {
                continue;
            }
            let Ok((content, stamp)) = read_source(path) else {
                continue;
            };
            let hash = hash_bytes(content.as_bytes());
            disk.seen.insert(path.clone(), (stamp, hash));
            if known.is_some_and(|(_, h)| h == hash) {
                continue;
            }
            reload |= rust && manifest(path);
            events.push(json!({ "uri": path_to_uri(path)?, "type": if known.is_none() { 1 } else { 2 } }));
            fresh.push((path.clone(), content));
        }
        if !found.truncated {
            let present: std::collections::HashSet<&PathBuf> = found.files.iter().map(|(p, _)| p).collect();
            let deleted: Vec<PathBuf> = disk
                .seen
                .keys()
                .filter(|p| !present.contains(p) && !p.exists())
                .cloned()
                .collect();
            for path in deleted {
                disk.seen.remove(&path);
                events.push(json!({ "uri": path_to_uri(&path)?, "type": 3 }));
                changed.push(path);
            }
        }
        disk.last_scan = Some(started);

        let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        fresh.retain(|(p, _)| path_to_uri(p).is_ok_and(|uri| !docs.contains_key(&uri)));
        if rust {
            if fresh.len() <= MAX_SYNCED_CHANGES {
                for (path, content) in &fresh {
                    if LanguageKind::from_path(path) != Some(kind) {
                        continue;
                    }
                    // Opening hands over the new text before any later request; closing leaves
                    // the file to rust-analyzer's own watcher again.
                    let uri = path_to_uri(path)?;
                    self.notify(
                        "textDocument/didOpen",
                        json!({ "textDocument": {
                            "uri": uri,
                            "languageId": "rust",
                            "version": self.next_version.fetch_add(1, Ordering::Relaxed),
                            "text": content,
                        }}),
                    )?;
                    self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }))?;
                }
            }
            drop(docs);
            if !events.is_empty() {
                self.flycheck_dirty.store(true, Ordering::Relaxed);
                self.notify("workspace/didChangeWatchedFiles", json!({ "changes": events }))?;
            }
            if fresh.len() > MAX_SYNCED_CHANGES {
                // Loaded in the background; there is no acknowledgement to wait for.
                thread::sleep(Duration::from_millis(500));
            }
            if reload {
                self.reload_workspace(cancel)?;
            }
            return Ok(Refresh::Current);
        }

        changed.extend(fresh.iter().map(|(p, _)| p.clone()));
        if changed.is_empty() {
            return Ok(Refresh::Current);
        }
        self.forget_meanings();
        if too_many_to_keep(fresh.len(), &docs) {
            return Ok(Refresh::Restart);
        }
        // Reparse what includes a changed file, and open changed files: open ones take
        // precedence over clangd's index.
        self.reparse(&mut docs, &changed.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
        for (path, content) in fresh {
            if LanguageKind::from_path(&path) == Some(kind) {
                let uri = path_to_uri(&path)?;
                let stamp = disk.seen.get(&path).and_then(|(s, _)| *s);
                self.open_document(&mut docs, &uri, &path, content, stamp)?;
                if let Some(doc) = docs.get_mut(&uri) {
                    doc.unasked = true;
                }
            }
        }
        Ok(Refresh::Current)
    }

    /// clangd neither watches files nor re-reads headers by itself: make it parse again the
    /// open documents that may include one of the `changed` files.
    ///
    /// New text must have been sent before, in a message of its own: clangd first publishes a
    /// result based on the old headers when the text differs, under the same version.
    fn reparse(&self, docs: &mut HashMap<String, OpenDoc>, changed: &[&Path]) -> Result<()> {
        if changed.is_empty() {
            return Ok(());
        }
        let headers = changed.iter().any(|p| is_cpp_header(p));
        let included: Vec<String> = changed
            .iter()
            .filter_map(|p| Some(format!("{}\"", p.file_name()?.to_string_lossy())))
            .collect();
        for (uri, doc) in docs.iter_mut() {
            if headers || included.iter().any(|n| doc.content.contains(n)) {
                self.send_change(uri, doc, true)?;
            }
        }
        Ok(())
    }

    /// Ask rust-analyzer to read the Cargo manifests again and wait until it starts doing so.
    fn reload_workspace(&self, cancel: Option<&AtomicBool>) -> Result<()> {
        let status = || {
            let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            store.status_seq
        };
        let before = status();
        match self.request_with_cancel(
            "rust-analyzer/reloadWorkspace",
            Value::Null,
            Duration::from_secs(5),
            cancel,
        ) {
            Err(LspError::Rpc { .. } | LspError::Timeout { .. }) => return Ok(()),
            other => other?,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while status() == before && Instant::now() < deadline {
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// Open documents whose current text clangd has not parsed yet (always 0 for other
    /// servers, which apply changes in order with requests). A file open only for a probe does
    /// not count: its text is the one the index already has.
    pub fn unparsed_documents(&self) -> usize {
        if self.kind != LanguageKind::Cpp {
            return 0;
        }
        let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        docs.iter()
            .filter(|(_, doc)| doc.pinned)
            .filter(|(uri, doc)| {
                store
                    .by_uri
                    .get(&normalize_uri(uri))
                    .is_none_or(|p| p.version.is_some_and(|v| v < doc.version))
            })
            .count()
    }

    /// Wait (bounded) until clangd's index covers the current text of every open document.
    pub fn wait_parsed(&self, budget: Duration, cancel: Option<&AtomicBool>) -> Result<bool> {
        let deadline = Instant::now() + budget;
        while self.unparsed_documents() > 0 {
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            if Instant::now() >= deadline || !self.is_alive() {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(true)
    }

    /// `true` if `file` is open with a text different from the one on disk.
    pub fn is_stale(&self, file: &Path) -> bool {
        let Ok(uri) = path_to_uri(file) else { return false };
        let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        docs.get(&uri)
            .is_some_and(|d| read_source(file).map_or(true, |(text, _)| text != d.content))
    }

    /// clangd's identifiers (USR) of the symbols at 1-based `(line, col)`: they tell local
    /// variables and file-local functions from symbols other files can use. A name brought in
    /// by a `using` declaration has two: the declaration's and the one of what it names.
    pub fn symbol_usrs(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<String>> {
        let (uri, _) = self.sync_document(file)?;
        self.usrs_in(&uri, None, line, col, timeout, cancel)
    }

    /// [`Self::symbol_usrs`] of a use of `name` in a file that stays open. Where clangd cannot
    /// make sense of the name it may answer with what surrounds it, such as the parameter of
    /// that type: those symbols are left out.
    pub(crate) fn probe_usrs(
        &self,
        probe: &Probe<'_>,
        name: &str,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<String>> {
        self.usrs_in(&probe.uri, Some(name), line, col, timeout, cancel)
    }

    fn usrs_in(
        &self,
        uri: &str,
        name: Option<&str>,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<String>> {
        let val = self.request_with_cancel(
            "textDocument/symbolInfo",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        let symbols = val.as_array().map(Vec::as_slice).unwrap_or_default();
        Ok(symbols
            .iter()
            .filter(|s| {
                // Whole words: a destructor is `~Name`, a deduction guide a phrase about it.
                let named = s.get("name").and_then(Value::as_str).unwrap_or_default();
                name.is_none_or(|n| !word_offsets(named, n).is_empty())
            })
            .filter_map(|s| s.get("usr").and_then(Value::as_str))
            .map(str::to_string)
            .collect())
    }

    /// Start a new `cargo check` if files changed since the last one, without waiting for it.
    pub fn recheck_if_changed(&self, file: &Path) -> Result<()> {
        if self.uses_flycheck && self.flycheck_dirty.swap(false, Ordering::Relaxed) {
            self.want_flycheck();
            self.notify(
                "textDocument/didSave",
                json!({ "textDocument": { "uri": path_to_uri(file)? } }),
            )?;
        }
        Ok(())
    }

    fn want_flycheck(&self) {
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.flycheck_wanted = store.flycheck_begun + 1;
    }

    /// Fetch diagnostics for `file`, waiting for `publishDiagnostics` (and `rust-analyzer` flycheck when active).
    pub fn diagnostics(&self, file: &Path, wait: Duration) -> Result<DiagnosticsResult> {
        self.diagnostics_with_cancel(file, wait, None)
    }

    /// Cancellable variant of [`Self::diagnostics`].
    pub fn diagnostics_with_cancel(
        &self,
        file: &Path,
        wait: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<DiagnosticsResult> {
        if is_cancelled(cancel) {
            return Err(LspError::Cancelled);
        }
        let items_of = |store: &DiagStore, key: &str| -> Vec<DiagnosticItem> {
            store.by_uri.get(key).map(|p| p.items.clone()).unwrap_or_default()
        };
        let key = normalize_uri(&path_to_uri(file)?);
        let prev_seq = {
            let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            store.by_uri.get(&key).map_or(0, |p| p.seq)
        };
        let (uri, state) = self.sync_document_state(file)?;
        let version = {
            let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            docs.get(&uri).map_or(0, |d| d.version)
        };

        // A `cargo check` is needed for changes anywhere in the project, and to get the
        // diagnostics of a file opened after the last one.
        let mut triggered = state != SyncState::Unchanged;
        if self.uses_flycheck {
            let checked_before = {
                let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                store.flycheck_begun > 0
            };
            if self.flycheck_dirty.swap(false, Ordering::Relaxed) || (state == SyncState::Opened && checked_before) {
                triggered = true;
                self.want_flycheck();
                self.notify("textDocument/didSave", json!({ "textDocument": { "uri": uri } }))?;
            }
        }

        // Wait up to `wait` for fresh diagnostics (and flycheck completion on rust-analyzer).
        // Until rust-analyzer has loaded the project it does not know which crate a file is in.
        let deadline = Instant::now() + wait;
        let mut waited = false;
        let mut finished_at: Option<Instant> = None;
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            if store.disconnected {
                drop(store);
                return Err(self.shared.disconnected_error());
            }
            let now = Instant::now();
            let mut step = Duration::from_millis(100);
            if self.uses_flycheck {
                if store.flycheck_ended >= store.flycheck_wanted.max(1)
                    && store.flycheck_active == 0
                    && self.busy_locked(&store).is_none()
                {
                    // The final `publishDiagnostics` and the server status (which says whether
                    // cargo could run at all) may follow the end of the run.
                    let since = *finished_at.get_or_insert(now);
                    let flushed = store.by_uri.get(&key).is_some_and(|p| p.seq > store.flycheck_begin_seq);
                    let settle = if flushed { FLYCHECK_QUIET } else { FLYCHECK_FLUSH };
                    let since = store.last_publish.map_or(since, |t| t.max(since));
                    // Finished before this call and quiet since: nothing to wait for.
                    let idle = !waited && !triggered && store.last_publish.is_none_or(|t| t.elapsed() >= settle);
                    if idle || since.elapsed() >= settle {
                        let result = self.checked(file, items_of(&store, &key), &store);
                        drop(store);
                        return self.linked(file, result, cancel);
                    }
                    step = settle.saturating_sub(since.elapsed()).max(Duration::from_millis(1));
                } else {
                    finished_at = None;
                }
            } else if let Some(p) = store.by_uri.get(&key).filter(|_| {
                // clangd is only busy with its index here, which this answer does not need.
                self.kind == LanguageKind::Cpp || self.busy_locked(&store).is_none()
            }) {
                let current = match p.version {
                    Some(v) => v >= version,
                    None => state == SyncState::Unchanged || p.seq > prev_seq,
                };
                if current {
                    let result = without_limit_marker(p.items.clone());
                    drop(store);
                    return self.linked(file, result, cancel);
                }
            }
            if now >= deadline {
                // Timed out before the server finished: whatever we have may be partial.
                let mut result = self.checked(file, without_limit_marker(items_of(&store, &key)).items, &store);
                result.complete = false;
                return Ok(result);
            }
            waited = true;
            let (guard, _) = self
                .shared
                .diag_cv
                .wait_timeout(store, step.min(deadline - now))
                .unwrap_or_else(|e| e.into_inner());
            store = guard;
        }
    }

    /// rust-analyzer's result after a `cargo check`: complete unless cargo could not check
    /// the project or the file is not part of any crate.
    fn checked(&self, file: &Path, items: Vec<DiagnosticItem>, store: &DiagStore) -> DiagnosticsResult {
        let unlinked = is_unlinked_list(&items).then(|| UNLINKED_FILE.to_string());
        // Other warnings (a missing component, for example) do not stop the check itself.
        let blocking = |p: &&ServerProblem| {
            let text = p.message.to_lowercase();
            p.fatal
                || ["cargo", "build script", "metadata", "workspace"]
                    .iter()
                    .any(|w| text.contains(w))
        };
        let problem = unlinked
            .or_else(|| {
                let p = store.problem.as_ref().filter(blocking)?;
                Some(format!("rust-analyzer could not check the project: {}", p.message))
            })
            .or_else(|| {
                // cargo does not check a crate whose dependency fails to compile.
                fn package(f: &Path) -> Option<&Path> {
                    f.ancestors().skip(1).find(|a| a.join("Cargo.toml").is_file())
                }
                let own = package(file);
                let broken = store
                    .by_uri
                    .iter()
                    .filter(|(_, p)| {
                        p.items
                            .iter()
                            .any(|d| d.severity == "error" && d.source.as_deref() == Some("rustc"))
                    })
                    .map(|(f, _)| Path::new(f))
                    .filter(|f| package(f) != own)
                    .min()?;
                Some(format!(
                    "cargo found errors in another crate ({}) and may have stopped before this file",
                    broken.display()
                ))
            });
        DiagnosticsResult {
            items,
            complete: problem.is_none(),
            problem,
        }
    }

    /// `result`, unless it claims to cover a Rust file that no crate includes: the hint that
    /// says so may be published after everything else.
    fn linked(
        &self,
        file: &Path,
        mut result: DiagnosticsResult,
        cancel: Option<&AtomicBool>,
    ) -> Result<DiagnosticsResult> {
        if result.complete && self.is_unlinked(file, cancel)? {
            result.complete = false;
            result.problem = Some(UNLINKED_FILE.to_string());
        }
        Ok(result)
    }

    /// Hover information at 1-based `(line, col)`.
    pub fn hover(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Option<HoverInfo>> {
        self.hover_with_cancel(file, line, col, timeout, None)
    }

    pub fn hover_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<HoverInfo>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        if val.is_null() {
            return Ok(None);
        }
        let contents = extract_hover_contents(val.get("contents"));
        if contents.is_empty() {
            return Ok(None);
        }
        let range = val.get("range");
        let start_line = range
            .and_then(|r| r.pointer("/start/line"))
            .and_then(Value::as_u64)
            .map(lsp_u32_to_1based);
        let start_col = range
            .and_then(|r| r.pointer("/start/character"))
            .and_then(Value::as_u64)
            .map(lsp_u32_to_1based);
        Ok(Some(HoverInfo {
            contents,
            line: start_line,
            col: start_col,
        }))
    }

    /// Expand the Rust macro at 1-based `(line, col)` via `rust-analyzer/expandMacro`.
    pub fn expand_macro(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Option<ExpandedMacro>> {
        self.expand_macro_with_cancel(file, line, col, timeout, None)
    }

    pub fn expand_macro_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<ExpandedMacro>> {
        if self.kind != LanguageKind::Rust {
            return Err(LspError::Invalid(
                "macro expansion (`rust-analyzer/expandMacro`) is only supported for Rust files".into(),
            ));
        }
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "rust-analyzer/expandMacro",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        if val.is_null() {
            return Ok(None);
        }
        let name = val.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let expansion = val.get("expansion").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() && expansion.is_empty() {
            return Ok(None);
        }
        Ok(Some(ExpandedMacro { name, expansion }))
    }

    /// Go-to-definition at 1-based `(line, col)`.
    pub fn definition(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Vec<LocationItem>> {
        self.definition_with_cancel(file, line, col, timeout, None)
    }

    pub fn definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// Go-to-implementation at 1-based `(line, col)`.
    pub fn implementation(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Vec<LocationItem>> {
        self.implementation_with_cancel(file, line, col, timeout, None)
    }

    pub fn implementation_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/implementation",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// Go-to-type-definition at 1-based `(line, col)`.
    pub fn type_definition(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Vec<LocationItem>> {
        self.type_definition_with_cancel(file, line, col, timeout, None)
    }

    pub fn type_definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/typeDefinition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// Prepare call hierarchy items at 1-based `(line, col)`.
    pub fn prepare_call_hierarchy_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Value>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/prepareCallHierarchy",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(val.as_array().cloned().unwrap_or_default())
    }

    /// Incoming calls for a prepared LSP `CallHierarchyItem`.
    pub fn incoming_calls_with_cancel(
        &self,
        raw_item: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<CallHierarchyEntry>> {
        let val = self.request_with_cancel(
            "callHierarchy/incomingCalls",
            json!({ "item": raw_item }),
            timeout,
            cancel,
        )?;
        Ok(parse_call_hierarchy_entries(&val, "from", None))
    }

    /// Outgoing calls for a prepared LSP `CallHierarchyItem`.
    pub fn outgoing_calls_with_cancel(
        &self,
        raw_item: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<CallHierarchyEntry>> {
        let caller_file = raw_item.get("uri").and_then(Value::as_str).and_then(uri_to_path);
        let val = self.request_with_cancel(
            "callHierarchy/outgoingCalls",
            json!({ "item": raw_item }),
            timeout,
            cancel,
        )?;
        Ok(parse_call_hierarchy_entries(&val, "to", caller_file.as_deref()))
    }

    /// Find references at 1-based `(line, col)`.
    pub fn references(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        include_declaration: bool,
        timeout: Duration,
    ) -> Result<Vec<LocationItem>> {
        self.references_with_cancel(file, line, col, include_declaration, timeout, None)
    }

    pub fn references_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        include_declaration: bool,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document(file)?;
        self.references_in(&uri, (line, col), include_declaration, timeout, cancel)
    }

    /// Every occurrence of the symbol at `(line, col)`, declarations included.
    pub(crate) fn probe_references(
        &self,
        probe: &Probe<'_>,
        at: (u32, u32),
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        self.references_in(&probe.uri, at, true, timeout, cancel)
    }

    fn references_in(
        &self,
        uri: &str,
        (line, col): (u32, u32),
        include_declaration: bool,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let val = self.request_with_cancel(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) },
                "context": { "includeDeclaration": include_declaration }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// List symbols in a single document.
    pub fn document_symbols(&self, file: &Path, timeout: Duration) -> Result<Vec<SymbolItem>> {
        self.document_symbols_with_cancel(file, timeout, None)
    }

    pub fn document_symbols_with_cancel(
        &self,
        file: &Path,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<SymbolItem>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
            timeout,
            cancel,
        )?;
        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                collect_doc_symbol(item, file, None, &mut out);
            }
        }
        Ok(out)
    }

    /// Functions and methods of `file` in LSP coordinates, for telling local names apart.
    pub(crate) fn function_ranges(
        &self,
        file: &Path,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<FunctionRange>> {
        let (uri, _) = self.sync_document(file)?;
        let val = self.request_with_cancel(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
            timeout,
            cancel,
        )?;
        let mut out = Vec::new();
        let mut stack: Vec<&Value> = val.as_array().map(|a| a.iter().collect()).unwrap_or_default();
        while let Some(sym) = stack.pop() {
            if let Some(children) = sym.get("children").and_then(Value::as_array) {
                stack.extend(children);
            }
            let at = |ptr: &str| -> Option<(u32, u32)> {
                let p = sym.pointer(ptr)?;
                Some((p.get("line")?.as_u64()? as u32, p.get("character")?.as_u64()? as u32))
            };
            if matches!(sym.get("kind").and_then(Value::as_u64), Some(6 | 9 | 12)) {
                if let (Some(start), Some(end), Some(name)) =
                    (at("/range/start"), at("/range/end"), at("/selectionRange/start"))
                {
                    out.push(FunctionRange { start, end, name });
                }
            }
        }
        Ok(out)
    }

    /// Search symbols across the workspace.
    pub fn workspace_symbols(&self, query: &str, timeout: Duration) -> Result<Vec<SymbolItem>> {
        self.workspace_symbols_with_cancel(query, timeout, None)
    }

    pub fn workspace_symbols_with_cancel(
        &self,
        query: &str,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<SymbolItem>> {
        self.touch();
        let val = self.request_with_cancel("workspace/symbol", json!({ "query": query }), timeout, cancel)?;
        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(sym) = parse_symbol_information(item) {
                    out.push(sym);
                }
            }
        }
        Ok(out)
    }

    /// `textDocument/rename` at 1-based `(line, col)`; returns the raw `WorkspaceEdit` (or `null`).
    pub fn rename(&self, file: &Path, line: u32, col: u32, new_name: &str, timeout: Duration) -> Result<Value> {
        self.rename_with_cancel(file, line, col, new_name, timeout, None)
    }

    pub fn rename_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        new_name: &str,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        let (uri, _) = self.sync_document(file)?;
        self.request_with_cancel(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) },
                "newName": new_name
            }),
            timeout,
            cancel,
        )
    }

    /// `textDocument/codeAction` for a 1-based range (inclusive start, exclusive end),
    /// with the server's own diagnostics on those lines as context.
    pub fn code_actions(
        &self,
        file: &Path,
        (line, col): (u32, u32),
        (end_line, end_col): (u32, u32),
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        self.code_actions_with_cancel(file, (line, col), (end_line, end_col), timeout, None)
    }

    pub fn code_actions_with_cancel(
        &self,
        file: &Path,
        (line, col): (u32, u32),
        (end_line, end_col): (u32, u32),
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Value>> {
        let (uri, _) = self.sync_document(file)?;
        let (l0, l1) = (line.saturating_sub(1), end_line.saturating_sub(1));
        let context_diags: Vec<Value> = {
            let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            store
                .raw_by_uri
                .get(&normalize_uri(&uri))
                .map(|all| {
                    all.iter()
                        .filter(|d| {
                            let s = d.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as u32;
                            let e = d.pointer("/range/end/line").and_then(Value::as_u64).unwrap_or(0) as u32;
                            s <= l1 && e >= l0
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        let val = self.request_with_cancel(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": {
                    "start": { "line": l0, "character": col.saturating_sub(1) },
                    "end": { "line": l1, "character": end_col.saturating_sub(1) }
                },
                "context": { "diagnostics": context_diags }
            }),
            timeout,
            cancel,
        )?;
        Ok(val.as_array().cloned().unwrap_or_default())
    }

    /// `codeAction/resolve` (fills in a lazily computed `edit`).
    pub fn resolve_code_action(&self, action: &Value, timeout: Duration) -> Result<Value> {
        self.resolve_code_action_with_cancel(action, timeout, None)
    }

    pub fn resolve_code_action_with_cancel(
        &self,
        action: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        self.request_with_cancel("codeAction/resolve", action.clone(), timeout, cancel)
    }

    /// `workspace/executeCommand`; edits the server sends back via `workspace/applyEdit`
    /// are applied by the reader thread (see [`Self::take_applied_result`]).
    pub fn execute_command(&self, command: &Value, timeout: Duration) -> Result<Value> {
        self.execute_command_with_cancel(command, timeout, None)
    }

    pub fn execute_command_with_cancel(
        &self,
        command: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        let mut params = json!({ "command": command.get("command").cloned().unwrap_or(Value::Null) });
        if let Some(args) = command.get("arguments") {
            params["arguments"] = args.clone();
        }
        self.request_with_cancel("workspace/executeCommand", params, timeout, cancel)
    }

    /// Reset tracked server-initiated `workspace/applyEdit` state before running a command.
    pub fn clear_applied_tracking(&self) {
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.applied_changes.clear();
        store.last_apply_edit_error = None;
    }

    /// Changes and last refusal/error from server-initiated `workspace/applyEdit` since the last call.
    pub fn take_applied_result(&self) -> (Vec<FileChange>, Option<String>) {
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        (
            std::mem::take(&mut store.applied_changes),
            store.last_apply_edit_error.take(),
        )
    }

    /// Files written by server-initiated `workspace/applyEdit` since the last call.
    pub fn take_applied_files(&self) -> Vec<PathBuf> {
        let (changes, _) = self.take_applied_result();
        changes
            .into_iter()
            .flat_map(|c| std::iter::once(c.file).chain(c.new_file))
            .collect()
    }

    /// Hand over the text of `files` instead of leaving it to the server to read them.
    pub fn open_files(&self, files: &[&Path]) {
        for f in files {
            if f.is_file() && LanguageKind::from_path(f) == Some(self.kind) {
                let _ = self.sync_document(f);
            }
        }
    }

    /// Send the on-disk content of edited `files` to the server (`didOpen`/`didChange`),
    /// so later queries see the edit. Call it once every file is written: clangd parses the
    /// files that include an edited one again. Too many files to keep open are left to
    /// [`Self::refresh`].
    pub fn resync(&self, files: &[&Path]) {
        let files = files
            .iter()
            .filter(|f| f.is_file() && LanguageKind::from_path(f) == Some(self.kind));
        if self.kind == LanguageKind::Cpp {
            let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed: Vec<&Path> = Vec::new();
            for f in files.clone() {
                let Ok(doc_uri) = path_to_uri(f) else { continue };
                if let (Some(doc), Ok((content, stamp))) = (docs.get_mut(&doc_uri), read_source(f)) {
                    doc.stamp = stamp;
                    if doc.content == content {
                        continue;
                    }
                    doc.content = content;
                    let _ = self.send_change(&doc_uri, doc, false);
                }
                // A header nobody opened matters to the open files that include it.
                changed.push(f);
            }
            if !changed.is_empty() {
                self.forget_meanings();
            }
            let closed: Vec<String> = files
                .clone()
                .filter_map(|f| path_to_uri(f).ok())
                .filter(|uri| !docs.contains_key(uri))
                .collect();
            if too_many_to_keep(closed.len(), &docs) {
                self.outgrown.store(true, Ordering::Relaxed);
                return;
            }
            let _ = self.reparse(&mut docs, &changed);
            drop(docs);
            self.open_files(&files.copied().collect::<Vec<_>>());
            let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            for uri in closed {
                if let Some(doc) = docs.get_mut(&uri) {
                    doc.unasked = true;
                }
            }
            return;
        }
        self.open_files(&files.copied().collect::<Vec<_>>());
    }

    pub(crate) fn is_open(&self, file: &Path) -> bool {
        let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        path_to_uri(file).is_ok_and(|uri| docs.contains_key(&uri))
    }

    /// Whether rust-analyzer finds no crate that includes `file`. It answers from its current
    /// view, so only trust it once the server is not [`Self::busy`].
    pub fn is_unlinked(&self, file: &Path, cancel: Option<&AtomicBool>) -> Result<bool> {
        if self.kind != LanguageKind::Rust {
            return Ok(false);
        }
        let (uri, _) = self.sync_document(file)?;
        let answer = self.request_with_cancel(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
            Duration::from_secs(5),
            cancel,
        );
        match answer {
            Ok(v) => Ok(v.get("items").and_then(Value::as_array).is_some_and(|a| {
                a.iter()
                    .any(|d| d.get("code").and_then(Value::as_str) == Some(UNLINKED_CODE))
            })),
            // Not supported (older versions): go by what was published.
            Err(LspError::Rpc { .. } | LspError::Timeout { .. }) => {
                let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                Ok(store
                    .by_uri
                    .get(&normalize_uri(&uri))
                    .is_some_and(|p| is_unlinked_list(&p.items)))
            }
            Err(e) => Err(e),
        }
    }

    /// [`Self::request_once`], repeated when the server drops a request because the project
    /// changed while it was working on it.
    fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        const CONTENT_MODIFIED: i64 = -32801;
        const SERVER_CANCELLED: i64 = -32802;
        for _ in 0..4 {
            match self.request_once(method, params.clone(), timeout, cancel) {
                Err(LspError::Rpc {
                    code: CONTENT_MODIFIED | SERVER_CANCELLED,
                    ..
                }) => thread::sleep(Duration::from_millis(100)),
                other => return other,
            }
        }
        self.request_once(method, params, timeout, cancel)
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_with_cancel(method, params, timeout, None)
    }

    fn request_once(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        if is_cancelled(cancel) {
            return Err(LspError::Cancelled);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx): (Sender<Result<Value>>, Receiver<Result<Value>>) = mpsc::channel();
        {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(id, tx);
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.send_raw(&msg) {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&id);
            return Err(err);
        }

        let deadline = Instant::now() + timeout;
        loop {
            if is_cancelled(cancel) {
                {
                    let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                    pending.remove(&id);
                }
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                return Err(LspError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                pending.remove(&id);
                return Err(LspError::Timeout {
                    method: method.to_string(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            match rx.recv_timeout(slice) {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(LspError::Rpc { code, message, .. })) => {
                    return Err(LspError::Rpc {
                        method: method.to_string(),
                        code,
                        message,
                    })
                }
                Ok(Err(e)) => return Err(e),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.shared.disconnected_error()),
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send_raw(&msg)
    }

    fn send_raw(&self, msg: &Value) -> Result<()> {
        self.outgoing
            .send(frame_message(msg)?)
            .map_err(|_| self.shared.disconnected_error())
    }

    /// Gracefully shut down the language server (idempotent).
    pub fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.request("shutdown", Value::Null, Duration::from_millis(800));
        let _ = self.notify("exit", Value::Null);
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_millis(800);
        while !matches!(child.try_wait(), Ok(Some(_))) {
            if Instant::now() >= deadline {
                self.supervision.kill_all();
                let _ = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        // Nobody writes there any more. Not left to `drop`, which a signal does not run.
        self.scratch.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Whether clangd would hold too much memory with `more` changed files open besides `docs`.
fn too_many_to_keep(more: usize, docs: &HashMap<String, OpenDoc>) -> bool {
    let unasked = docs.values().filter(|d| d.unasked).count();
    more + unasked > MAX_KEPT_CHANGES || more + docs.len() > MAX_SYNCED_CHANGES
}

/// Source text as sent to servers, and its stamp when timestamps can be trusted.
fn read_source(file: &Path) -> std::io::Result<(String, Option<Stamp>)> {
    let stamp = Stamp::of(&std::fs::metadata(file)?).settled();
    let bytes = std::fs::read(file)?;
    // Tolerate legacy non-UTF-8 bytes (e.g. Latin-1 comments in C/C++ files).
    let text = String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok((without_bom(text), stamp))
}

/// Only thread that writes to the server. Ends when the pipe breaks or every sender is gone.
fn writer_loop<W: Write>(mut stdin: W, messages: Receiver<Vec<u8>>) {
    for msg in messages {
        if stdin.write_all(&msg).and_then(|()| stdin.flush()).is_err() {
            break;
        }
    }
}

fn reader_loop<R: Read>(stdout: R, shared: Arc<SharedState>, outgoing: Sender<Vec<u8>>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let msg = match read_message(&mut reader) {
            Ok(Some(msg)) => msg,
            // The body was consumed, so framing is intact: drop the bad message only.
            Err(LspError::Json(_) | LspError::Oversized(_)) => continue,
            Ok(None) | Err(_) => break,
        };
        let has_id = msg.get("id").is_some();
        let method = msg.get("method").and_then(Value::as_str);

        match (has_id, method) {
            // Response to a client request.
            (true, None) => {
                if let Some(id) = msg.get("id").and_then(Value::as_i64) {
                    let tx = {
                        let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                        pending.remove(&id)
                    };
                    if let Some(tx) = tx {
                        let res = if let Some(err) = msg.get("error") {
                            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                            let message = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("LSP error")
                                .to_string();
                            Err(LspError::Rpc {
                                method: String::new(),
                                code,
                                message,
                            })
                        } else {
                            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let _ = tx.send(res);
                    }
                }
            }
            // Server-to-client request: reply immediately so servers never deadlock.
            (true, Some(req_method)) => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let result = match req_method {
                    "workspace/configuration" => {
                        let count = msg
                            .pointer("/params/items")
                            .and_then(Value::as_array)
                            .map_or(1, Vec::len);
                        Value::Array(vec![json!({}); count])
                    }
                    // Edits from `workspace/executeCommand` (clangd tweaks, rust-analyzer commands).
                    "workspace/applyEdit" => match msg
                        .pointer("/params/edit")
                        .map(|edit| apply_workspace_edit(edit, &shared.server_edits))
                    {
                        Some(Ok(changes)) => {
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            store.applied_changes.extend(changes);
                            json!({ "applied": true })
                        }
                        Some(Err(e)) => {
                            let msg = e.to_string();
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            store.last_apply_edit_error = Some(msg.clone());
                            json!({ "applied": false, "failureReason": msg })
                        }
                        None => {
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            store.last_apply_edit_error = Some("missing edit".into());
                            json!({ "applied": false, "failureReason": "missing edit" })
                        }
                    },
                    _ => Value::Null,
                };
                let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                if let Ok(framed) = frame_message(&reply) {
                    let _ = outgoing.send(framed);
                }
            }
            // Server notification.
            (false, Some("textDocument/publishDiagnostics")) => {
                if let Some(params) = msg.get("params") {
                    if let Some(uri) = params.get("uri").and_then(Value::as_str) {
                        let raw: Vec<Value> = params
                            .get("diagnostics")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let items: Vec<DiagnosticItem> = raw.iter().filter_map(parse_diagnostic).collect();
                        let key = normalize_uri(uri);
                        let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                        store.seq += 1;
                        let seq = store.seq;
                        let version = params.get("version").and_then(Value::as_i64);
                        store.last_publish = Some(Instant::now());
                        let late = store.by_uri.get(&key).is_some_and(|p| {
                            p.seq > store.flycheck_begin_seq
                                && store.flycheck_begun > 0
                                && p.version == version
                                && is_outdated_list(&p.items, &items)
                        });
                        if late {
                            shared.diag_cv.notify_all();
                            continue;
                        }
                        store.by_uri.insert(key.clone(), Published { seq, version, items });
                        store.raw_by_uri.insert(key, raw);
                        shared.diag_cv.notify_all();
                    }
                }
            }
            (false, Some("experimental/serverStatus")) => {
                if let Some(params) = msg.get("params") {
                    let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                    store.status_seen = true;
                    store.quiescent = params.get("quiescent").and_then(Value::as_bool).unwrap_or(true);
                    store.status_message = params.get("message").and_then(Value::as_str).map(str::to_string);
                    store.status_seq += 1;
                    let health = params.get("health").and_then(Value::as_str).unwrap_or("ok");
                    store.problem = (health != "ok").then(|| ServerProblem {
                        fatal: health == "error",
                        message: problem_message(store.status_message.as_deref()),
                    });
                    shared.diag_cv.notify_all();
                }
            }
            (false, Some("$/progress")) => {
                if let Some(params) = msg.get("params") {
                    let token = match params.get("token") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    let is_flycheck = token.starts_with("rust-analyzer/flycheck");
                    if !is_flycheck {
                        let kind = params.pointer("/value/kind").and_then(Value::as_str);
                        let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                        match kind {
                            Some("begin") => {
                                let title = params
                                    .pointer("/value/title")
                                    .and_then(Value::as_str)
                                    .unwrap_or("working")
                                    .to_string();
                                store.active_progress.insert(token.clone(), title);
                                store.progress_begins += 1;
                                shared.diag_cv.notify_all();
                            }
                            Some("end") => {
                                store.active_progress.remove(&token);
                                shared.diag_cv.notify_all();
                            }
                            _ => {}
                        }
                    }
                    if is_flycheck {
                        if let Some(kind) = params.pointer("/value/kind").and_then(Value::as_str) {
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            match kind {
                                "begin" => {
                                    store.flycheck_active += 1;
                                    store.flycheck_begun += 1;
                                    store.flycheck_begin_seq = store.seq;
                                }
                                "end" => {
                                    store.flycheck_active = store.flycheck_active.saturating_sub(1);
                                    store.flycheck_ended = store.flycheck_begun;
                                    shared.diag_cv.notify_all();
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Wake up any waiters on disconnect.
    {
        let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.disconnected = true;
    }
    let waiters: Vec<_> = {
        let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiters {
        let _ = tx.send(Err(shared.disconnected_error()));
    }
    shared.diag_cv.notify_all();
}

/// First informative lines of a server status message, on one line.
fn problem_message(message: Option<&str>) -> String {
    const MAX_CHARS: usize = 300;
    let lines: Vec<&str> = message
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('|'))
        .collect();
    let mut text = if lines.is_empty() {
        "the server reports a problem with the project".to_string()
    } else {
        lines.join("; ")
    };
    // `(exit code: ExitStatus(unix_wait_status(25856, "exit status: 101")))` says nothing.
    if let Some((head, rest)) = text.split_once(" (exit code: ") {
        if let Some((_, tail)) = rest.split_once("\")))") {
            text = format!("{head}{tail}");
        }
    }
    if text.chars().count() <= MAX_CHARS {
        text
    } else {
        text.chars().take(MAX_CHARS - 1).chain(['…']).collect()
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Convert a 0-based LSP coordinate to 1-based `u32`, saturating instead of overflowing
/// on sentinel values such as `u32::MAX` ("end of line").
fn lsp_u32_to_1based(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX).saturating_add(1)
}

/// Document text as editors sync it: without a leading UTF-8 BOM (common in files
/// saved by Notepad or PowerShell 5.1). rust-analyzer reports a BOM it receives as
/// `Syntax Error: expected an item` at 1:1; positions are relative to the text after
/// it, which is how [`crate::edit::apply_text_edits`] applies edits.
fn without_bom(text: String) -> String {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

fn parse_diagnostic(val: &Value) -> Option<DiagnosticItem> {
    let message = val.get("message")?.as_str()?.to_string();
    let range = val.get("range")?;
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64).unwrap_or(0));
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64).unwrap_or(0));
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .map_or(line, lsp_u32_to_1based);
    let end_col = range
        .pointer("/end/character")
        .and_then(Value::as_u64)
        .map_or(col, lsp_u32_to_1based);
    let severity = severity_name(val.get("severity").and_then(Value::as_u64));
    let code = val.get("code").and_then(|c| match c {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let source = val.get("source").and_then(Value::as_str).map(str::to_string);
    let related = val
        .get("relatedInformation")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let msg = r.get("message")?.as_str()?;
                    let loc = parse_one_location(r.get("location")?)?;
                    Some(format!("{}:{}:{}: {msg}", loc.file.display(), loc.line, loc.col))
                })
                .take(8)
                .collect()
        })
        .unwrap_or_default();
    let fixes = val
        .get("codeActions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("title").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(DiagnosticItem {
        line,
        col,
        end_line,
        end_col,
        severity,
        code,
        source,
        message,
        related,
        fixes,
    })
}

fn extract_hover_contents(val: Option<&Value>) -> String {
    let Some(val) = val else {
        return String::new();
    };
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Object(obj) => obj
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        Value::Array(arr) => arr
            .iter()
            .map(|item| extract_hover_contents(Some(item)))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn parse_locations(val: &Value) -> Vec<LocationItem> {
    match val {
        Value::Null => Vec::new(),
        Value::Object(_) => parse_one_location(val).into_iter().collect(),
        Value::Array(arr) => arr.iter().filter_map(parse_one_location).collect(),
        _ => Vec::new(),
    }
}

fn parse_one_location(val: &Value) -> Option<LocationItem> {
    // Support both Location (`uri`, `range`) and LocationLink (`targetUri`, `targetSelectionRange`/`targetRange`).
    let (uri, range) = if let Some(u) = val.get("uri").and_then(Value::as_str) {
        (u, val.get("range")?)
    } else {
        let u = val.get("targetUri").and_then(Value::as_str)?;
        (u, val.get("targetSelectionRange").or_else(|| val.get("targetRange"))?)
    };
    let file = uri_to_path(uri)?;
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64)?);
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64)?);
    // A missing end collapses onto the start (never before it).
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .map_or(line, lsp_u32_to_1based);
    let end_col = range
        .pointer("/end/character")
        .and_then(Value::as_u64)
        .map_or(col, lsp_u32_to_1based);
    Some(LocationItem {
        file,
        line,
        col,
        end_line,
        end_col,
        snippet: None,
    })
}

/// Parse an LSP `CallHierarchyItem` JSON object into a 1-based [`CallHierarchyItem`].
pub(crate) fn parse_call_hierarchy_item(val: &Value) -> Option<CallHierarchyItem> {
    let name = val.get("name")?.as_str()?.to_string();
    let kind = symbol_kind_name(val.get("kind").and_then(Value::as_u64).unwrap_or(0)).to_string();
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let file = uri_to_path(val.get("uri")?.as_str()?)?;
    let range = val.get("selectionRange").or_else(|| val.get("range"))?;
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64).unwrap_or(0));
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64).unwrap_or(0));
    Some(CallHierarchyItem {
        name,
        kind,
        detail,
        file,
        line,
        col,
        snippet: None,
    })
}

fn parse_range_location(file: &Path, range: &Value) -> Option<LocationItem> {
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64)?);
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64)?);
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .map_or(line, lsp_u32_to_1based);
    let end_col = range
        .pointer("/end/character")
        .and_then(Value::as_u64)
        .map_or(col, lsp_u32_to_1based);
    Some(LocationItem {
        file: file.to_path_buf(),
        line,
        col,
        end_line,
        end_col,
        snippet: None,
    })
}

fn parse_call_hierarchy_entries(
    val: &Value,
    item_key: &str,
    range_file_override: Option<&Path>,
) -> Vec<CallHierarchyEntry> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(item) = entry.get(item_key).and_then(parse_call_hierarchy_item) else {
            continue;
        };
        let site_file = range_file_override.unwrap_or(&item.file);
        let call_sites = entry
            .get("fromRanges")
            .and_then(Value::as_array)
            .map(|ranges| {
                ranges
                    .iter()
                    .filter_map(|r| parse_range_location(site_file, r))
                    .collect()
            })
            .unwrap_or_default();
        out.push(CallHierarchyEntry { item, call_sites });
    }
    out
}

fn collect_doc_symbol(val: &Value, file: &Path, container: Option<&str>, out: &mut Vec<SymbolItem>) {
    // SymbolInformation has `location`; DocumentSymbol has `range`/`selectionRange` and optional `children`.
    if val.get("location").is_some() {
        if let Some(sym) = parse_symbol_information(val) {
            out.push(sym);
        }
        return;
    }
    let Some(name) = val.get("name").and_then(Value::as_str) else {
        return;
    };
    let kind = symbol_kind_name(val.get("kind").and_then(Value::as_u64).unwrap_or(0)).to_string();
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let range = val.get("selectionRange").or_else(|| val.get("range"));
    let line = lsp_u32_to_1based(
        range
            .and_then(|r| r.pointer("/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    let col = lsp_u32_to_1based(
        range
            .and_then(|r| r.pointer("/start/character"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );

    out.push(SymbolItem {
        name: name.to_string(),
        kind,
        detail,
        container: container.map(str::to_string),
        file: Some(file.to_path_buf()),
        line,
        col,
    });

    if let Some(children) = val.get("children").and_then(Value::as_array) {
        for child in children {
            collect_doc_symbol(child, file, Some(name), out);
        }
    }
}

fn parse_symbol_information(val: &Value) -> Option<SymbolItem> {
    let name = val.get("name")?.as_str()?.to_string();
    let kind = symbol_kind_name(val.get("kind").and_then(Value::as_u64).unwrap_or(0)).to_string();
    let container = val
        .get("containerName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let loc = val.get("location").and_then(parse_one_location);
    // LSP 3.17 `WorkspaceSymbol` may omit `range` and provide only `location.uri`.
    let file = loc.as_ref().map(|l| l.file.clone()).or_else(|| {
        val.pointer("/location/uri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
    });
    Some(SymbolItem {
        name,
        kind,
        detail: None,
        container,
        file,
        line: loc.as_ref().map_or(1, |l| l.line),
        col: loc.as_ref().map_or(1, |l| l.col),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_out_of_order_lists_are_outdated() {
        let item = |line: u32, source: &str| DiagnosticItem {
            line,
            col: 1,
            end_line: line,
            end_col: 2,
            severity: "error".into(),
            code: None,
            source: Some(source.into()),
            message: "m".into(),
            related: Vec::new(),
            fixes: Vec::new(),
        };
        let native = item(1, "rust-analyzer");
        let (a, b) = (item(2, "rustc"), item(3, "rustc"));
        let full = [native.clone(), a.clone(), b.clone()];
        assert!(is_outdated_list(&full, &[native.clone(), a.clone()]));
        // Cleared by a new check, fixed natively, or grown: all current.
        assert!(!is_outdated_list(&full, &[]));
        assert!(!is_outdated_list(&full, std::slice::from_ref(&native)));
        assert!(!is_outdated_list(&full, &[a.clone(), b.clone()]));
        assert!(!is_outdated_list(std::slice::from_ref(&a), &full));
    }

    #[test]
    fn the_error_limit_is_not_an_error_and_the_list_is_partial() {
        let item = |code: &str, message: &str| DiagnosticItem {
            line: 1,
            col: 1,
            end_line: 1,
            end_col: 2,
            severity: "error".into(),
            code: Some(code.into()),
            source: Some("clang".into()),
            message: message.into(),
            related: Vec::new(),
            fixes: Vec::new(),
        };
        let bad = item("undeclared_var_use", "Use of undeclared identifier 'x'");
        for marker in [
            item("fatal_too_many_errors", "Too many errors emitted, stopping now"),
            item("", "Too many errors emitted, stopping now"),
        ] {
            let cut = without_limit_marker(vec![marker, bad.clone()]);
            assert_eq!(
                (cut.items.as_slice(), cut.complete),
                (std::slice::from_ref(&bad), false)
            );
            assert!(cut.problem.unwrap().contains("minimums"));
        }
        let all = without_limit_marker(vec![bad]);
        assert!(all.complete && all.problem.is_none() && all.items.len() == 1);
    }

    #[test]
    fn server_problems_are_reported_briefly() {
        let text = problem_message(Some(
            "cargo check failed (exit code: ExitStatus(unix_wait_status(25856, \"exit status: 101\")))\n  |\nerror: bad",
        ));
        assert!(
            text.contains("error: bad") && !text.contains("unix_wait_status") && !text.contains('|'),
            "{text}"
        );
    }

    #[test]
    fn lsp_coordinates_saturate_on_u32_max_sentinel() {
        let diag = parse_diagnostic(&json!({
            "message": "eof",
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 1, "character": u32::MAX }
            }
        }))
        .unwrap();
        assert_eq!((diag.line, diag.col, diag.end_line, diag.end_col), (1, 1, 2, u32::MAX));

        let loc = parse_one_location(&json!({
            "uri": "file:///home/user/a.rs",
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": u64::MAX }
            }
        }))
        .unwrap();
        assert_eq!(loc.end_col, u32::MAX);
    }

    #[test]
    fn workspace_symbol_without_range_preserves_file() {
        let sym = parse_symbol_information(&json!({
            "name": "MyStruct",
            "kind": 23,
            "location": { "uri": "file:///home/user/src/lib.rs" }
        }))
        .unwrap();
        assert_eq!(sym.name, "MyStruct");
        assert_eq!(sym.file, Some(PathBuf::from("/home/user/src/lib.rs")));
        assert_eq!((sym.line, sym.col), (1, 1));
    }

    #[test]
    fn parses_call_hierarchy_incoming_and_outgoing() {
        let incoming = json!([{
            "from": {
                "name": "caller_fn",
                "kind": 12,
                "uri": "file:///work/src/a.rs",
                "range": { "start": { "line": 4, "character": 0 }, "end": { "line": 8, "character": 1 } },
                "selectionRange": { "start": { "line": 4, "character": 3 }, "end": { "line": 4, "character": 12 } }
            },
            "fromRanges": [
                { "start": { "line": 6, "character": 4 }, "end": { "line": 6, "character": 10 } }
            ]
        }]);
        let inc = parse_call_hierarchy_entries(&incoming, "from", None);
        assert_eq!(inc.len(), 1);
        assert_eq!(inc[0].item.name, "caller_fn");
        assert_eq!((inc[0].item.line, inc[0].item.col), (5, 4));
        assert_eq!(inc[0].call_sites.len(), 1);
        assert_eq!(inc[0].call_sites[0].file, PathBuf::from("/work/src/a.rs"));
        assert_eq!((inc[0].call_sites[0].line, inc[0].call_sites[0].col), (7, 5));

        let outgoing = json!([{
            "to": {
                "name": "callee_fn",
                "kind": 12,
                "uri": "file:///work/src/b.rs",
                "selectionRange": { "start": { "line": 1, "character": 3 }, "end": { "line": 1, "character": 12 } }
            },
            "fromRanges": [
                { "start": { "line": 9, "character": 8 }, "end": { "line": 9, "character": 17 } }
            ]
        }]);
        let out = parse_call_hierarchy_entries(&outgoing, "to", Some(Path::new("/work/src/a.rs")));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].item.file, PathBuf::from("/work/src/b.rs"));
        assert_eq!(out[0].call_sites[0].file, PathBuf::from("/work/src/a.rs"));
        assert_eq!((out[0].call_sites[0].line, out[0].call_sites[0].col), (10, 9));
    }
}
