//! Applying LSP `WorkspaceEdit`s to files on disk.
//!
//! LSP positions count UTF-16 code units from 0; everything returned to agents is
//! 1-based (see [`EditItem`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::error::{LspError, Result};
use crate::types::{identifier_around, is_ident_char};
use crate::uri::uri_to_path;

/// One text edit in LSP coordinates (0-based line, UTF-16 character).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEdit {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub new_text: String,
}

/// An edit as shown to agents (1-based, `end_col` exclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditItem {
    pub file: PathBuf,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub new_text: String,
}

/// Per-file result of applying (or planning) a workspace edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub file: PathBuf,
    /// `edit`, `create`, `rename` or `delete`.
    pub kind: String,
    pub edits: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_file: Option<PathBuf>,
}

/// A planned workspace change, in application order.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Edit {
        file: PathBuf,
        edits: Vec<RawEdit>,
    },
    Create {
        file: PathBuf,
        overwrite: bool,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        overwrite: bool,
    },
    Delete {
        file: PathBuf,
        /// Delete a non-empty directory too (LSP `DeleteFileOptions.recursive`).
        recursive: bool,
    },
}

fn pos(v: &Value, key: &str) -> Option<(u32, u32)> {
    let p = v.get(key)?;
    Some((p.get("line")?.as_u64()? as u32, p.get("character")?.as_u64()? as u32))
}

fn parse_text_edit(v: &Value) -> Option<RawEdit> {
    let range = v.get("range")?;
    let (start_line, start_char) = pos(range, "start")?;
    let (end_line, end_char) = pos(range, "end")?;
    Some(RawEdit {
        start_line,
        start_char,
        end_line,
        end_char,
        new_text: v.get("newText")?.as_str()?.to_string(),
    })
}

fn uri_path(v: Option<&Value>) -> Result<PathBuf> {
    let uri = v
        .and_then(Value::as_str)
        .ok_or_else(|| LspError::InvalidPath("workspace edit without uri".into()))?;
    uri_to_path(uri).ok_or_else(|| LspError::InvalidPath(format!("unsupported uri in workspace edit: {uri}")))
}

fn edits_of(arr: Option<&Value>) -> Vec<RawEdit> {
    arr.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_text_edit).collect())
        .unwrap_or_default()
}

/// Flatten a `WorkspaceEdit` (`documentChanges` or `changes`) into ordered changes.
pub fn plan_workspace_edit(edit: &Value) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    if let Some(doc_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for dc in doc_changes {
            let overwrite = dc
                .pointer("/options/overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match dc.get("kind").and_then(Value::as_str) {
                Some("create") => out.push(Change::Create {
                    file: uri_path(dc.get("uri"))?,
                    overwrite,
                }),
                Some("rename") => out.push(Change::Rename {
                    from: uri_path(dc.get("oldUri"))?,
                    to: uri_path(dc.get("newUri"))?,
                    overwrite,
                }),
                Some("delete") => out.push(Change::Delete {
                    file: uri_path(dc.get("uri"))?,
                    recursive: dc
                        .pointer("/options/recursive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }),
                _ => out.push(Change::Edit {
                    file: uri_path(dc.pointer("/textDocument/uri"))?,
                    edits: edits_of(dc.get("edits")),
                }),
            }
        }
        return Ok(out);
    }
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        // Deterministic order for agents and tests.
        let sorted: BTreeMap<&String, &Value> = changes.iter().collect();
        for (uri, edits) in sorted {
            out.push(Change::Edit {
                file: uri_path(Some(&Value::String(uri.clone())))?,
                edits: edits_of(Some(edits)),
            });
        }
    }
    Ok(out)
}

/// Byte offset of LSP position `(line, utf16_char)` in `text` (clamped to the line end).
fn byte_offset(text: &str, line_starts: &[usize], line: u32, character: u32) -> usize {
    let Some(&start) = line_starts.get(line as usize) else {
        return text.len();
    };
    // Past-the-end characters clamp to the line length, which excludes the `\r` of CRLF.
    let mut line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    if line_end > start && text.as_bytes()[line_end - 1] == b'\r' {
        line_end -= 1;
    }
    let mut units = 0u32;
    for (i, ch) in text[start..line_end].char_indices() {
        if units >= character {
            return start + i;
        }
        units += ch.len_utf16() as u32;
    }
    line_end
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

/// Apply LSP text edits to `text` (edits must not overlap).
///
/// Documents are synced without their UTF-8 BOM (as editors do), so positions are
/// relative to the text after it; a BOM present on disk is kept.
pub fn apply_text_edits(text: &str, edits: &[RawEdit]) -> Result<String> {
    if let Some(rest) = text.strip_prefix('\u{feff}') {
        return Ok(format!("\u{feff}{}", apply_text_edits(rest, edits)?));
    }
    let starts = line_starts(text);
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let a = byte_offset(text, &starts, e.start_line, e.start_char);
            let b = byte_offset(text, &starts, e.end_line, e.end_char);
            (a.min(b), a.max(b), e.new_text.as_str())
        })
        .collect();
    // Order zero-length insertions before non-empty replacements at the same start
    // position, while keeping the server's order among equal-span insertions.
    spans.sort_by_key(|s| (s.0, s.1));
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(LspError::Edit("overlapping text edits in workspace edit".into()));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (a, b, new_text) in spans {
        out.push_str(&text[cursor..a]);
        out.push_str(new_text);
        cursor = b;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

/// Byte ranges of `edits` in `text` (a leading BOM is not part of the coordinates).
pub(crate) fn edit_spans(text: &str, edits: &[RawEdit]) -> Vec<(usize, usize)> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = text.len() - body.len();
    let starts = line_starts(body);
    edits
        .iter()
        .map(|e| {
            let a = byte_offset(body, &starts, e.start_line, e.start_char);
            let b = byte_offset(body, &starts, e.end_line, e.end_char);
            (bom + a.min(b), bom + a.max(b))
        })
        .collect()
}

/// Merge edits that reach the same file through different paths (symbolic links): the server
/// lists such a file once per path, and applying both lists would edit it twice.
pub fn merge_aliases(changes: Vec<Change>) -> Vec<Change> {
    let mut out: Vec<Change> = Vec::new();
    // Canonical path -> index in `out`; valid until a structural change moves files around.
    let mut index: HashMap<String, usize> = HashMap::new();
    for change in changes {
        let Change::Edit { file, edits } = change else {
            index.clear();
            out.push(change);
            continue;
        };
        let key = comparable(&file);
        let earlier = key.as_ref().and_then(|k| index.get(k)).copied();
        match earlier.and_then(|i| out.get_mut(i)) {
            Some(Change::Edit {
                file: kept,
                edits: into,
            }) => {
                let known = into.len();
                for e in edits {
                    // Repeated insertions in one list are legitimate; across aliases they are copies.
                    if !into[..known].contains(&e) {
                        into.push(e);
                    }
                }
                // Prefer the real path over a link.
                if key.as_deref().is_some_and(|k| Path::new(k) == file) {
                    *kept = file;
                }
            }
            _ => {
                if let Some(k) = key {
                    index.insert(k, out.len());
                }
                out.push(Change::Edit { file, edits });
            }
        }
    }
    out
}

/// Proof required from every edit of a rename: the text it replaces on disk is the old name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameCheck {
    /// Old identifier, without `r#`.
    pub old: String,
}

impl RenameCheck {
    /// Check `edits` against `text`, the current content of `file`.
    fn verify(&self, file: &Path, text: &str, edits: &[RawEdit]) -> std::result::Result<(), String> {
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);
        let starts = line_starts(body);
        for e in edits {
            let found = match (
                exact_offset(body, &starts, e.start_line, e.start_char),
                exact_offset(body, &starts, e.end_line, e.end_char),
            ) {
                (Some(a), Some(b)) if a == b => {
                    // Rust field shorthand (`S { x }` -> `S { x: y }`) and `use a::X as Y`
                    // insert text right before or after the name.
                    let inside = body[..a].chars().next_back().is_some_and(is_ident_char)
                        && body[a..].chars().next().is_some_and(is_ident_char);
                    if !inside && identifier_around(body, a) == Some(self.old.as_str()) {
                        continue;
                    }
                    String::new()
                }
                (Some(a), Some(b)) if a < b => {
                    let whole = |i: usize| {
                        !body[..i].chars().next_back().is_some_and(is_ident_char)
                            && !body[i + self.old.len()..].chars().next().is_some_and(is_ident_char)
                    };
                    if body[a..b].match_indices(self.old.as_str()).any(|(i, _)| whole(a + i)) {
                        continue;
                    }
                    body[a..b].chars().take(40).collect()
                }
                _ => "<past the end>".to_string(),
            };
            return Err(format!(
                "the language server wants to replace `{found}` at {}:{}:{}, which is not `{}` (its view of the file is out of date)",
                file.display(),
                e.start_line.saturating_add(1),
                e.start_char.saturating_add(1),
                self.old
            ));
        }
        Ok(())
    }
}

/// Like [`byte_offset`], but `None` when the position does not exist.
fn exact_offset(text: &str, line_starts: &[usize], line: u32, character: u32) -> Option<usize> {
    let start = *line_starts.get(line as usize)?;
    let line_text = text[start..].split('\n').next()?;
    let mut units = 0u32;
    for (i, ch) in line_text.char_indices() {
        if units >= character {
            return (units == character).then_some(start + i);
        }
        units += ch.len_utf16() as u32;
    }
    (units == character).then_some(start + line_text.len())
}

/// Check a rename plan against the files on disk without writing anything.
pub fn verify_rename(changes: &[Change], check: &RenameCheck) -> Result<()> {
    // Files moved earlier in the plan are still at their old path.
    let mut moved: HashMap<&Path, &Path> = HashMap::new();
    for c in changes {
        match c {
            Change::Rename { from, to, .. } => {
                moved.insert(to, from);
            }
            Change::Edit { file, edits } => {
                let on_disk = moved.get(file.as_path()).copied().unwrap_or(file);
                check
                    .verify(file, &read_utf8(on_disk)?, edits)
                    .map_err(|e| LspError::Edit(format!("{e}; nothing was changed")))?;
            }
            Change::Create { .. } | Change::Delete { .. } => {}
        }
    }
    Ok(())
}

/// Files a plan edits in place.
pub fn edited_files(changes: &[Change]) -> impl Iterator<Item = &Path> {
    changes.iter().filter_map(|c| match c {
        Change::Edit { file, .. } => Some(file.as_path()),
        _ => None,
    })
}

fn read_utf8(file: &Path) -> Result<String> {
    let bytes = std::fs::read(file).map_err(|e| {
        LspError::Edit(if e.kind() == std::io::ErrorKind::NotFound {
            format!("cannot edit missing file: {} (nothing was changed)", file.display())
        } else {
            format!("cannot read {}: {e}; nothing was changed", file.display())
        })
    })?;
    String::from_utf8(bytes)
        .map_err(|_| LspError::Edit(format!("{} is not valid UTF-8; nothing was changed", file.display())))
}

/// 1-based, agent-facing view of a planned change's edits.
pub fn edit_items(changes: &[Change]) -> Vec<EditItem> {
    let mut items = Vec::new();
    for c in changes {
        if let Change::Edit { file, edits } = c {
            for e in edits {
                items.push(EditItem {
                    file: file.clone(),
                    line: e.start_line.saturating_add(1),
                    col: e.start_char.saturating_add(1),
                    end_line: e.end_line.saturating_add(1),
                    end_col: e.end_char.saturating_add(1),
                    new_text: e.new_text.clone(),
                });
            }
        }
    }
    items
}

/// Per-file summary of planned changes (also the result of [`apply_changes`]).
pub fn describe_changes(changes: &[Change]) -> Vec<FileChange> {
    changes
        .iter()
        .map(|c| match c {
            Change::Edit { file, edits } => FileChange {
                file: file.clone(),
                kind: "edit".into(),
                edits: edits.len(),
                new_file: None,
            },
            Change::Create { file, .. } => FileChange {
                file: file.clone(),
                kind: "create".into(),
                edits: 0,
                new_file: None,
            },
            Change::Rename { from, to, .. } => FileChange {
                file: from.clone(),
                kind: "rename".into(),
                edits: 0,
                new_file: Some(to.clone()),
            },
            Change::Delete { file, .. } => FileChange {
                file: file.clone(),
                kind: "delete".into(),
                edits: 0,
                new_file: None,
            },
        })
        .collect()
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// A real (not linked) directory with at least one entry.
fn is_non_empty_dir(path: &Path) -> bool {
    !is_link(path) && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
}

/// Where a workspace edit may write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditPolicy {
    /// Every file the edit creates, changes, renames or deletes must be inside one of
    /// these directories (see [`project_roots`]). Empty: nothing is allowed.
    pub roots: Vec<PathBuf>,
    /// Allow deleting non-empty directories when the edit asks for it (`recursive`).
    /// Off for edits the server pushes on its own (`workspace/applyEdit`).
    pub allow_recursive_delete: bool,
}

impl EditPolicy {
    /// Edits the agent asked for (rename, a picked code action).
    pub fn requested(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            allow_recursive_delete: true,
        }
    }

    /// Edits a language server pushes by itself (`workspace/applyEdit`).
    pub fn server_initiated(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            allow_recursive_delete: false,
        }
    }

    fn allows(&self, path: &Path) -> bool {
        let Some(p) = comparable(path) else {
            return false;
        };
        self.roots.iter().any(|r| {
            comparable(r).filter(|r| !r.is_empty()).is_some_and(|r| {
                if r == "/" {
                    p.starts_with('/') && p.len() > 1
                } else {
                    p.starts_with(&format!("{r}/"))
                }
            })
        })
    }

    fn check_path(&self, path: &Path) -> Result<()> {
        if self.allows(path) {
            return Ok(());
        }
        let roots: Vec<String> = self.roots.iter().map(|r| r.display().to_string()).collect();
        Err(LspError::Edit(format!(
            "refusing to modify {}: outside the workspace ({}); nothing was changed",
            path.display(),
            if roots.is_empty() {
                "no workspace root".to_string()
            } else {
                roots.join(", ")
            }
        )))
    }
}

/// The directories edits for a language server rooted at `root` may touch: `root` and
/// the enclosing Git work tree (headers next to a CMake subproject, other crates).
pub fn project_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf()];
    if let Some(repo) = root.ancestors().find(|a| a.join(".git").exists()) {
        if repo != root {
            roots.push(repo.to_path_buf());
        }
    }
    roots
}

/// Canonical, separator-normalized POSIX absolute form of `path` with symlinks in its
/// existing part resolved (so `..`, symlinks, dangling links, and `/` cannot sneak
/// out of a root). Returns `None` (fail closed) if the path cannot be safely resolved.
pub(crate) fn comparable(path: &Path) -> Option<String> {
    let abs = std::path::absolute(path).ok()?;
    let mut existing = abs.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => {
                // `canonicalize` resolves symlinks/junctions and fails on dangling links
                // (whose target cannot be proven to stay inside the workspace).
                let resolved = std::fs::canonicalize(existing).ok()?;
                return finish_comparable(resolved, &rest);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match (existing.file_name(), existing.parent()) {
                (Some(name), Some(parent)) => {
                    rest.push(name);
                    existing = parent;
                }
                _ => return None,
            },
            Err(_) => return None,
        }
    }
}

fn finish_comparable(mut resolved: PathBuf, rest: &[&std::ffi::OsStr]) -> Option<String> {
    for name in rest.iter().rev() {
        if *name == ".." || name.to_string_lossy().contains(['/', '\0']) {
            return None;
        }
        resolved.push(name);
    }
    let text = resolved.display().to_string();
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() && text.starts_with('/') {
        Some("/".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

/// Apply planned changes to disk, in order. Paths outside `policy.roots`, text edits
/// on files that already exist and directory deletions are validated before anything
/// is written, so a malformed or out-of-bounds edit (overlapping ranges, a file
/// outside the workspace, a delete of a non-empty directory not allowed) leaves all
/// files untouched. A failure while writing undoes what was already written.
pub fn apply_changes(changes: &[Change], policy: &EditPolicy) -> Result<Vec<FileChange>> {
    apply_checked(changes, policy, None)
}

/// [`apply_changes`], refusing text edits that do not replace the name given in `check`.
pub fn apply_checked(changes: &[Change], policy: &EditPolicy, check: Option<&RenameCheck>) -> Result<Vec<FileChange>> {
    for c in changes {
        match c {
            Change::Edit { file, .. } | Change::Create { file, .. } | Change::Delete { file, .. } => {
                policy.check_path(file)?
            }
            Change::Rename { from, to, .. } => {
                policy.check_path(from)?;
                policy.check_path(to)?;
            }
        }
    }
    let mut removed: HashSet<String> = HashSet::new();
    let mut created: HashSet<String> = HashSet::new();
    for c in changes {
        match c {
            Change::Edit { file, edits } => {
                let key = comparable(file);
                let created_earlier = key.as_deref().is_some_and(|k| created.contains(k));
                let removed_earlier = key.as_deref().is_some_and(|k| removed.contains(k));
                if created_earlier {
                    if let Ok(text) = std::fs::read_to_string(file) {
                        apply_text_edits(&text, edits)?;
                    } else {
                        apply_text_edits("", edits)?;
                    }
                } else {
                    if removed_earlier || !file.is_file() {
                        return Err(LspError::Edit(format!(
                            "cannot edit missing file: {} (nothing was changed)",
                            file.display()
                        )));
                    }
                    let text = read_utf8(file)?;
                    apply_text_edits(&text, edits)?;
                    // Opening for writing changes nothing, and fails now rather than halfway.
                    std::fs::File::options().write(true).open(file).map_err(|e| {
                        LspError::Edit(format!("cannot write {}: {e}; nothing was changed", file.display()))
                    })?;
                }
            }
            Change::Create { file, .. } => {
                if let Some(k) = comparable(file) {
                    removed.remove(&k);
                    created.insert(k);
                }
            }
            Change::Rename { from, to, overwrite } => {
                let from_key = comparable(from);
                let from_present = from_key
                    .as_deref()
                    .is_some_and(|k| created.contains(k) || (!removed.contains(k) && from.exists()));
                if !from_present {
                    return Err(LspError::Edit(format!(
                        "rename source does not exist: {} (nothing was changed)",
                        from.display()
                    )));
                }
                let to_key = comparable(to);
                let target_present = to_key
                    .as_deref()
                    .is_some_and(|k| created.contains(k) || (!removed.contains(k) && to.exists()));
                if target_present && !overwrite {
                    return Err(LspError::Edit(format!("rename target exists: {}", to.display())));
                }
                if let Some(k) = from_key {
                    created.remove(&k);
                    removed.insert(k);
                }
                if let Some(k) = to_key {
                    removed.remove(&k);
                    created.insert(k);
                }
            }
            Change::Delete { file, recursive: false } if is_non_empty_dir(file) => {
                return Err(LspError::Edit(format!(
                    "refusing to delete non-empty directory {} (the edit did not ask for a recursive delete)",
                    file.display()
                )));
            }
            Change::Delete { file, recursive: true } if !policy.allow_recursive_delete && is_non_empty_dir(file) => {
                return Err(LspError::Edit(format!(
                    "refusing a server-initiated recursive delete of {}",
                    file.display()
                )));
            }
            Change::Delete { file, .. } => {
                if let Some(k) = comparable(file) {
                    created.remove(&k);
                    removed.insert(k);
                }
            }
        }
    }
    let mut journal = Journal::default();
    match journal.run(changes, check) {
        Ok(()) => {
            journal.commit();
            Ok(describe_changes(changes))
        }
        Err(e) => Err(LspError::Edit(match journal.roll_back() {
            failed if failed.is_empty() => format!("{e}; nothing was changed"),
            failed => format!("{e}; these files could NOT be restored: {}", failed.join(", ")),
        })),
    }
}

/// How to take back one step of [`apply_changes`].
enum Undo {
    Content { file: PathBuf, bytes: Vec<u8> },
    Created(PathBuf),
    CreatedDir(PathBuf),
    Moved { from: PathBuf, to: PathBuf },
}

/// New content for an existing file, ready to be put in place.
struct Staged {
    target: PathBuf,
    old: Vec<u8>,
    new: Vec<u8>,
    /// `None`: the file must be written in place to keep its hard links or owner.
    temp: Option<tempfile::TempPath>,
}

/// Steps already done, so a failure halfway leaves the project as it was.
#[derive(Default)]
struct Journal {
    undo: Vec<Undo>,
    /// Deleted or overwritten files, kept aside until everything succeeded.
    trash: Vec<PathBuf>,
}

fn io_error(what: &str, path: &Path, e: &std::io::Error) -> String {
    format!("cannot {what} {}: {e}", path.display())
}

fn stage(file: &Path, edits: &[RawEdit], check: Option<&RenameCheck>) -> std::result::Result<Staged, String> {
    let write_error = |e: std::io::Error| io_error("write", file, &e);
    // The link stays a link: its target is replaced.
    let target = std::fs::canonicalize(file).map_err(write_error)?;
    let old = std::fs::read(&target).map_err(|e| io_error("read", file, &e))?;
    let text = std::str::from_utf8(&old).map_err(|_| format!("{} is not valid UTF-8", file.display()))?;
    if let Some(check) = check {
        check.verify(file, text, edits)?;
    }
    let new = apply_text_edits(text, edits).map_err(|e| e.to_string())?.into_bytes();
    std::fs::File::options()
        .write(true)
        .open(&target)
        .map_err(write_error)?;
    let meta = std::fs::metadata(&target).map_err(write_error)?;
    let dir = target.parent().unwrap_or(Path::new("/"));
    let mut temp = None;
    if meta.nlink() == 1 {
        // An unwritable directory with a writable file is fine: write in place.
        if let Ok(mut tmp) = tempfile::Builder::new().prefix(".anvil-tmp-").tempfile_in(dir) {
            tmp.write_all(&new).map_err(write_error)?;
            tmp.as_file().set_permissions(meta.permissions()).map_err(write_error)?;
            let same_owner = tmp
                .as_file()
                .metadata()
                .is_ok_and(|m| (m.uid(), m.gid()) == (meta.uid(), meta.gid()));
            if same_owner {
                temp = Some(tmp.into_temp_path());
            }
        }
    }
    Ok(Staged { target, old, new, temp })
}

impl Journal {
    fn run(&mut self, changes: &[Change], check: Option<&RenameCheck>) -> std::result::Result<(), String> {
        // Plain edits (every rename that moves no file) are all prepared before the first write.
        if changes.iter().all(|c| matches!(c, Change::Edit { .. })) {
            let mut staged = Vec::with_capacity(changes.len());
            for c in changes {
                if let Change::Edit { file, edits } = c {
                    staged.push(stage(file, edits, check)?);
                }
            }
            return staged.into_iter().try_for_each(|s| self.write(s));
        }
        for c in changes {
            match c {
                Change::Edit { file, edits } => self.write(stage(file, edits, check)?)?,
                Change::Create { file, overwrite } => {
                    if *overwrite || !file.exists() {
                        self.create_parent(file)?;
                        if file.exists() {
                            self.set_aside(file)?;
                        }
                        std::fs::write(file, "").map_err(|e| io_error("create", file, &e))?;
                        self.undo.push(Undo::Created(file.clone()));
                    }
                }
                Change::Rename { from, to, overwrite } => {
                    let same = comparable(from) == comparable(to);
                    if to.exists() && !same {
                        if !overwrite {
                            return Err(format!("rename target exists: {}", to.display()));
                        }
                        self.set_aside(to)?;
                    }
                    self.create_parent(to)?;
                    self.move_file(from, to)?;
                }
                Change::Delete { file, .. } => {
                    if std::fs::symlink_metadata(file).is_ok() {
                        self.set_aside(file)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn write(&mut self, staged: Staged) -> std::result::Result<(), String> {
        let Staged { target, old, new, temp } = staged;
        let result = match temp {
            Some(temp) => {
                let done = temp.persist(&target).map_err(|e| e.error);
                if done.is_ok() {
                    self.undo.push(Undo::Content {
                        file: target.clone(),
                        bytes: old,
                    });
                }
                done
            }
            None => {
                self.undo.push(Undo::Content {
                    file: target.clone(),
                    bytes: old,
                });
                std::fs::write(&target, new)
            }
        };
        result.map_err(|e| io_error("write", &target, &e))
    }

    fn create_parent(&mut self, file: &Path) -> std::result::Result<(), String> {
        let Some(parent) = file.parent() else { return Ok(()) };
        let mut missing: Vec<&Path> = parent.ancestors().take_while(|d| !d.exists()).collect();
        while let Some(dir) = missing.pop() {
            std::fs::create_dir(dir).map_err(|e| io_error("create", dir, &e))?;
            self.undo.push(Undo::CreatedDir(dir.to_path_buf()));
        }
        Ok(())
    }

    fn move_file(&mut self, from: &Path, to: &Path) -> std::result::Result<(), String> {
        std::fs::rename(from, to).map_err(|e| io_error("move", from, &e))?;
        self.undo.push(Undo::Moved {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        });
        Ok(())
    }

    /// Take `file` (or a directory, or a link itself) out of the way until [`Self::commit`].
    fn set_aside(&mut self, file: &Path) -> std::result::Result<(), String> {
        let dir = file.parent().unwrap_or(Path::new("/"));
        let slot = tempfile::Builder::new()
            .prefix(".anvil-old-")
            .tempdir_in(dir)
            .map_err(|e| io_error("remove", file, &e))?
            .keep();
        self.undo.push(Undo::CreatedDir(slot.clone()));
        let kept = slot.join("old");
        self.move_file(file, &kept)?;
        self.trash.push(slot);
        Ok(())
    }

    fn commit(self) {
        for dir in self.trash {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Undo every step, newest first; returns the paths that could not be restored.
    fn roll_back(self) -> Vec<String> {
        let mut failed = Vec::new();
        for step in self.undo.into_iter().rev() {
            let (result, path) = match step {
                Undo::Content { file, bytes } => (std::fs::write(&file, bytes), file),
                Undo::Created(file) => (std::fs::remove_file(&file), file),
                Undo::CreatedDir(dir) => (std::fs::remove_dir(&dir), dir),
                Undo::Moved { from, to } => (std::fs::rename(&to, &from), from),
            };
            if result.is_err() {
                failed.push(path.display().to_string());
            }
        }
        failed
    }
}

/// Plan + apply a raw `WorkspaceEdit`.
pub fn apply_workspace_edit(edit: &Value, policy: &EditPolicy) -> Result<Vec<FileChange>> {
    apply_changes(&merge_aliases(plan_workspace_edit(edit)?), policy)
}

/// Files whose content a set of changes touches (for re-syncing open documents).
pub fn touched_files(changes: &[FileChange]) -> Vec<&Path> {
    changes
        .iter()
        .flat_map(|c| std::iter::once(c.file.as_path()).chain(c.new_file.as_deref()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uri::path_to_uri;
    use serde_json::json;

    fn e(sl: u32, sc: u32, el: u32, ec: u32, t: &str) -> RawEdit {
        RawEdit {
            start_line: sl,
            start_char: sc,
            end_line: el,
            end_char: ec,
            new_text: t.into(),
        }
    }

    #[test]
    fn applies_edits_in_utf16_coordinates() {
        // 'é' is 1 UTF-16 unit / 2 bytes; '😀' is 2 units / 4 bytes.
        let text = "let é = 1;\r\nlet 😀x = é;\n";
        let out = apply_text_edits(text, &[e(0, 4, 0, 5, "a"), e(1, 6, 1, 7, "y"), e(1, 10, 1, 11, "a")]).unwrap();
        assert_eq!(out, "let a = 1;\r\nlet 😀y = a;\n");
        // Insertion and past-the-end clamping.
        let out = apply_text_edits("ab\ncd", &[e(0, 0, 0, 0, "// x\n"), e(1, 1, 1, 99, "")]).unwrap();
        assert_eq!(out, "// x\nab\nc");
        // A UTF-8 BOM is not part of the coordinates and survives the edit.
        let out = apply_text_edits("\u{feff}let a = 1;\n", &[e(0, 4, 0, 5, "b")]).unwrap();
        assert_eq!(out, "\u{feff}let b = 1;\n");
        // Past-the-end clamping stops before the `\r` of a CRLF line.
        let out = apply_text_edits("ab\r\ncd", &[e(0, 1, 0, 99, "")]).unwrap();
        assert_eq!(out, "a\r\ncd");
        // Insertion at the start of a replacement works regardless of edit order.
        let out = apply_text_edits("abc", &[e(0, 0, 0, 3, "rep"), e(0, 0, 0, 0, "pre")]).unwrap();
        assert_eq!(out, "prerep");
        assert!(apply_text_edits("abc", &[e(0, 0, 0, 2, "x"), e(0, 1, 0, 3, "y")]).is_err());
    }

    #[test]
    fn plans_and_applies_changes_and_document_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.rs");
        let b = tmp.path().join("b.rs");
        std::fs::write(&a, "fn old() {}\n").unwrap();
        std::fs::write(&b, "use crate::old;\nfn main() { old(); }\n").unwrap();
        let edit = json!({ "changes": {
            path_to_uri(&a).unwrap(): [{ "range": {"start":{"line":0,"character":3},"end":{"line":0,"character":6}}, "newText": "new" }],
            path_to_uri(&b).unwrap(): [
                { "range": {"start":{"line":0,"character":11},"end":{"line":0,"character":14}}, "newText": "new" },
                { "range": {"start":{"line":1,"character":12},"end":{"line":1,"character":15}}, "newText": "new" }
            ]
        }});
        let plan = plan_workspace_edit(&edit).unwrap();
        assert_eq!(edit_items(&plan).len(), 3);
        assert_eq!(edit_items(&plan)[0].col, 4, "1-based for agents");
        let policy = EditPolicy::requested(vec![tmp.path().to_path_buf()]);
        let changed = apply_changes(&plan, &policy).unwrap();
        assert_eq!(changed.iter().map(|c| c.edits).sum::<usize>(), 3);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn new() {}\n");
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            "use crate::new;\nfn main() { new(); }\n"
        );

        let c = tmp.path().join("sub").join("c.rs");
        let doc_changes = json!({ "documentChanges": [
            { "kind": "rename", "oldUri": path_to_uri(&a).unwrap(), "newUri": path_to_uri(&c).unwrap() },
            { "textDocument": { "uri": path_to_uri(&c).unwrap(), "version": null },
              "edits": [{ "range": {"start":{"line":0,"character":0},"end":{"line":0,"character":0}}, "newText": "// moved\n" }] }
        ]});
        let changed = apply_workspace_edit(&doc_changes, &policy).unwrap();
        assert_eq!(changed[0].kind, "rename");
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "// moved\nfn new() {}\n");
        assert_eq!(touched_files(&changed).len(), 3);
    }

    #[test]
    fn directory_deletes_honour_the_recursive_option() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("module");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep.rs"), "x").unwrap();
        let other = tmp.path().join("a.rs");
        std::fs::write(&other, "old").unwrap();
        let uri = path_to_uri(&dir).unwrap();
        let edit = |recursive: bool| {
            json!({ "documentChanges": [
                { "textDocument": { "uri": path_to_uri(&other).unwrap(), "version": null },
                  "edits": [{ "range": {"start":{"line":0,"character":0},"end":{"line":0,"character":3}}, "newText": "new" }] },
                { "kind": "delete", "uri": uri, "options": { "recursive": recursive } }
            ]})
        };
        let requested = EditPolicy::requested(vec![tmp.path().to_path_buf()]);
        // Non-recursive delete of a non-empty directory: rejected before any write.
        assert!(apply_workspace_edit(&edit(false), &requested).is_err());
        assert!(dir.join("keep.rs").is_file());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "old");
        // A server pushing a recursive delete on its own is refused, nothing written.
        let pushed = EditPolicy::server_initiated(vec![tmp.path().to_path_buf()]);
        assert!(apply_workspace_edit(&edit(true), &pushed).is_err());
        assert!(dir.join("keep.rs").is_file());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "old");
        apply_workspace_edit(&edit(true), &requested).unwrap();
        assert!(!dir.exists());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "new");
    }

    #[test]
    fn edits_outside_the_workspace_are_refused_before_any_write() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let inside = ws.join("src").join("a.c");
        let victim = outside.join("lib.h");
        std::fs::write(&inside, "int old;\n").unwrap();
        std::fs::write(&victim, "int old;\n").unwrap();
        let policy = EditPolicy::requested(vec![ws.clone()]);
        let replace = |p: &Path| {
            json!({ "textDocument": { "uri": path_to_uri(p).unwrap(), "version": null },
                    "edits": [{ "range": {"start":{"line":0,"character":4},"end":{"line":0,"character":7}}, "newText": "new" }] })
        };
        let edit = json!({ "documentChanges": [replace(&inside), replace(&victim)] });
        let err = apply_workspace_edit(&edit, &policy).unwrap_err().to_string();
        assert!(err.contains("outside the workspace"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&inside).unwrap(),
            "int old;\n",
            "all or nothing"
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "int old;\n");

        // `..` tricks, renames out, deletes out, and deleting/renaming the workspace root itself are refused.
        let sneaky = ws.join("src").join("..").join("..").join("outside").join("lib.h");
        for change in [
            json!({ "documentChanges": [replace(&sneaky)] }),
            json!({ "documentChanges": [{ "kind": "rename", "oldUri": path_to_uri(&inside).unwrap(), "newUri": path_to_uri(&outside.join("x.c")).unwrap() }] }),
            json!({ "documentChanges": [{ "kind": "delete", "uri": path_to_uri(&outside).unwrap(), "options": { "recursive": true } }] }),
            json!({ "documentChanges": [{ "kind": "delete", "uri": path_to_uri(&ws).unwrap(), "options": { "recursive": true } }] }),
            json!({ "documentChanges": [{ "kind": "rename", "oldUri": path_to_uri(&ws).unwrap(), "newUri": path_to_uri(&ws.join("moved")).unwrap() }] }),
        ] {
            assert!(apply_workspace_edit(&change, &policy).is_err(), "{change}");
        }
        assert!(victim.is_file());
        assert!(ws.is_dir());
        assert!(apply_workspace_edit(&edit, &EditPolicy::requested(Vec::new())).is_err());

        // A rename collision fails during pre-check before touching earlier files.
        let existing = ws.join("src").join("b.c");
        std::fs::write(&existing, "int keep;\n").unwrap();
        let colliding = json!({ "documentChanges": [
            replace(&inside),
            { "kind": "rename", "oldUri": path_to_uri(&inside).unwrap(), "newUri": path_to_uri(&existing).unwrap() }
        ]});
        assert!(apply_workspace_edit(&colliding, &policy).is_err());
        assert_eq!(
            std::fs::read_to_string(&inside).unwrap(),
            "int old;\n",
            "rename collision must not partially apply earlier edits"
        );

        // A dangling symlink inside the workspace pointing outside cannot be traversed.
        let dangling = ws.join("escape_link");
        if std::os::unix::fs::symlink(outside.join("future_dir"), &dangling).is_ok() {
            let through_link = json!({ "documentChanges": [
                { "kind": "create", "uri": path_to_uri(&dangling.join("pwn.txt")).unwrap() }
            ]});
            assert!(
                apply_workspace_edit(&through_link, &policy).is_err(),
                "dangling symlink outside workspace must be refused"
            );
            assert!(!outside.join("future_dir").exists());
        }

        // `edit_items` saturates at `u32::MAX` (common LSP end-of-line sentinel) without panicking.
        let max_items = edit_items(&[Change::Edit {
            file: inside.clone(),
            edits: vec![e(0, 0, 0, u32::MAX, "x")],
        }]);
        assert_eq!(max_items[0].end_col, u32::MAX);

        // Editing a missing file in a multi-file change fails during pre-check without touching earlier files.
        let missing = ws.join("src").join("nope.c");
        let with_missing = json!({ "documentChanges": [replace(&inside), replace(&missing)] });
        assert!(apply_workspace_edit(&with_missing, &policy).is_err());
        assert_eq!(
            std::fs::read_to_string(&inside).unwrap(),
            "int old;\n",
            "missing file in edit plan must not partially apply earlier edits"
        );

        // The same edit inside the workspace (root with trailing slash) applies.
        let trailing = PathBuf::from(format!("{}/", ws.display()));
        let ok = json!({ "documentChanges": [replace(&inside)] });
        apply_workspace_edit(&ok, &EditPolicy::requested(vec![trailing])).unwrap();
        assert_eq!(std::fs::read_to_string(&inside).unwrap(), "int new;\n");
    }

    #[test]
    fn project_roots_include_the_git_work_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("libs").join("core");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(project_roots(&sub), vec![sub.clone()]);
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        assert_eq!(project_roots(&sub), vec![sub.clone(), tmp.path().to_path_buf()]);
        assert_eq!(project_roots(tmp.path()), vec![tmp.path().to_path_buf()]);
    }

    fn replace(file: &Path, at: (u32, u32, u32), new: &str) -> Change {
        Change::Edit {
            file: file.to_path_buf(),
            edits: vec![e(at.0, at.1, at.0, at.2, new)],
        }
    }

    #[test]
    fn a_file_reached_through_a_link_is_edited_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("lib")).unwrap();
        let real = root.join("real/util.c");
        std::fs::write(&real, "int util(int a){return a;}\n").unwrap();
        let plan = merge_aliases(vec![
            replace(&root.join("lib/util.c"), (0, 4, 8), "utilidade"),
            replace(&real, (0, 4, 8), "utilidade"),
        ]);
        assert_eq!(plan.len(), 1);
        assert_eq!(edited_files(&plan).next(), Some(real.as_path()));
        let changes = apply_changes(&plan, &EditPolicy::requested(vec![root.clone()])).unwrap();
        assert_eq!((changes.len(), changes[0].edits), (1, 1));
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "int utilidade(int a){return a;}\n"
        );
    }

    #[test]
    fn rename_edits_must_replace_the_old_name() {
        let check = RenameCheck { old: "x".into() };
        let f = Path::new("a.rs");
        let text = "let é = S { x };\nr#x + x_y;\nfn m(&x) {}\n";
        // Plain use, both shorthand forms, raw identifier, `&self`-like span.
        for ok in [
            e(0, 12, 0, 13, "y"),
            e(0, 12, 0, 12, "y: "),
            e(0, 13, 0, 13, ": y"),
            e(1, 0, 1, 3, "y"),
            e(1, 2, 1, 3, "y"),
            e(2, 5, 2, 7, "this: &Self"),
        ] {
            check
                .verify(f, text, std::slice::from_ref(&ok))
                .unwrap_or_else(|err| panic!("{ok:?}: {err}"));
        }
        for bad in [
            e(0, 11, 0, 12, "y"),
            e(0, 4, 0, 4, "y"),
            e(1, 6, 1, 7, "y"),
            e(1, 6, 1, 9, "y"),
            e(0, 99, 0, 100, "y"),
            e(9, 0, 9, 1, "y"),
        ] {
            assert!(check.verify(f, text, std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        // One column off (a server that counts the byte order mark): inside the name.
        let long = RenameCheck { old: "nome".into() };
        assert!(long.verify(f, "P { nome }", &[e(0, 4, 0, 4, "y: ")]).is_ok());
        assert!(long.verify(f, "P { nome }", &[e(0, 5, 0, 5, "y: ")]).is_err());
    }

    #[test]
    fn stale_renames_are_refused_before_any_write() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a.rs"), tmp.path().join("b.rs"));
        std::fs::write(&a, "fn soma() {}\n").unwrap();
        std::fs::write(&b, "// new line\nsoma();\n").unwrap();
        let plan = [replace(&a, (0, 3, 7), "add"), replace(&b, (0, 0, 4), "add")];
        let check = RenameCheck { old: "soma".into() };
        assert!(verify_rename(&plan, &check).is_err());
        let policy = EditPolicy::requested(vec![tmp.path().to_path_buf()]);
        let err = apply_checked(&plan, &policy, Some(&check)).unwrap_err().to_string();
        assert!(err.contains("`// n`") && err.contains("nothing was changed"), "{err}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn soma() {}\n");
    }

    #[test]
    fn writes_are_all_or_nothing_and_keep_modes_and_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mode = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let read = |n: &str| std::fs::read_to_string(root.join(n)).unwrap();
        for n in ["a.c", "b.c", "c.c"] {
            std::fs::write(root.join(n), "old;\n").unwrap();
        }
        std::os::unix::fs::symlink("a.c", root.join("link.c")).unwrap();
        std::fs::hard_link(root.join("b.c"), root.join("hard.c")).unwrap();
        mode(&root.join("a.c"), 0o750);
        mode(&root.join("c.c"), 0o444);
        let policy = EditPolicy::requested(vec![root.to_path_buf()]);
        let edit = |n: &str| replace(&root.join(n), (0, 0, 3), "new");
        let is_root = std::fs::File::options().write(true).open(root.join("c.c")).is_ok();
        if !is_root {
            let err = apply_changes(&[edit("a.c"), edit("b.c"), edit("c.c")], &policy)
                .unwrap_err()
                .to_string();
            assert!(err.contains("c.c") && err.contains("nothing was changed"), "{err}");
            assert_eq!((read("a.c"), read("b.c")), ("old;\n".into(), "old;\n".into()));

            // A step that only fails halfway is undone, created directories and deletions included.
            std::fs::create_dir(root.join("ro")).unwrap();
            mode(&root.join("ro"), 0o555);
            let plan = [
                edit("a.c"),
                Change::Delete {
                    file: root.join("link.c"),
                    recursive: false,
                },
                Change::Create {
                    file: root.join("sub/new.c"),
                    overwrite: false,
                },
                Change::Rename {
                    from: root.join("b.c"),
                    to: root.join("ro/b.c"),
                    overwrite: false,
                },
            ];
            let err = apply_changes(&plan, &policy).unwrap_err().to_string();
            assert!(err.contains("b.c") && err.contains("nothing was changed"), "{err}");
            assert_eq!(read("a.c"), "old;\n");
            assert!(is_link(&root.join("link.c")) && !root.join("sub").exists());
        }

        apply_changes(&[edit("link.c"), edit("b.c")], &policy).unwrap();
        assert_eq!((read("a.c"), read("hard.c")), ("new;\n".into(), "new;\n".into()));
        assert!(is_link(&root.join("link.c")));
        assert_eq!(
            std::fs::metadata(root.join("a.c")).unwrap().permissions().mode() & 0o777,
            0o750
        );
        let stray = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .any(|f| f.file_name().to_string_lossy().starts_with(".anvil"));
        assert!(!stray, "temporary files are removed");
    }
}
