//! Parsers that turn raw compiler, linker, test-runner and debugger output into
//! structured, agent-friendly data (1-based lines and columns everywhere).

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

mod clang;
mod debugger;
mod rustc;
mod rustfmt;
mod sanitizer;
#[cfg(test)]
mod tests;
mod tests_out;
mod trace;

pub use clang::*;
pub use debugger::*;
pub use rustc::*;
pub use rustfmt::*;
pub use sanitizer::*;
pub use tests_out::*;
pub use trace::*;

/// Notes kept while parsing; reports trim them further with [`CompilerDiagnostic::trim_notes`].
const MAX_PARSED_NOTES: usize = 200;
const MAX_FAILURE_MESSAGE: usize = 1_500;

type DiagKey = (Option<String>, Option<u32>, Option<u32>, String, String);

/// Collects every distinct diagnostic of a run. Nothing is dropped here: whoever shows the
/// list cuts it and reports how many were left out, so totals are always the real ones.
#[derive(Default)]
struct DiagSink {
    out: Vec<CompilerDiagnostic>,
    seen: HashMap<DiagKey, usize>,
}

impl DiagSink {
    /// Add `diag` unless the same one is already there; returns its index either way.
    fn push(&mut self, diag: CompilerDiagnostic) -> usize {
        let key = (
            diag.file.clone(),
            diag.line,
            diag.col,
            diag.level.clone(),
            diag.message.clone(),
        );
        *self.seen.entry(key).or_insert_with(|| {
            self.out.push(diag);
            self.out.len() - 1
        })
    }
}

/// Append `diag` unless the same one is already in `out` (short lists; parsers of compiler
/// output use [`DiagSink`]).
fn push_diagnostic(out: &mut Vec<CompilerDiagnostic>, diag: CompilerDiagnostic) -> Option<usize> {
    let same = |o: &CompilerDiagnostic| {
        (&o.file, o.line, o.col, &o.level, &o.message) == (&diag.file, diag.line, diag.col, &diag.level, &diag.message)
    };
    if let Some(idx) = out.iter().position(same) {
        return Some(idx);
    }
    out.push(diag);
    Some(out.len() - 1)
}

/// Headers and sources that belong to the toolchain or a dependency, not to the project.
pub(crate) fn is_system_path(path: &str) -> bool {
    ["/usr/", "/lib/", "/lib64/", "/opt/", "/nix/store/", "/rustc/"]
        .iter()
        .any(|p| path.starts_with(p))
        || path.contains("/rustlib/src/")
        || path.contains("/.cargo/registry/")
}

/// Location at the end of a note: `note: text (file:line:col)`.
fn note_location(note: &str) -> Option<&str> {
    let inner = note.strip_suffix(')')?;
    let (_, loc) = inner.rsplit_once(" (")?;
    split_location(loc).map(|_| loc)
}

/// A machine-applicable edit suggested by the compiler (`rustc` suggestion or Clang fix-it).
///
/// Lines and columns are 1-based; `end_col` is exclusive (an insertion has
/// `line == end_line && col == end_col`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fix {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applicability: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompilerDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_col: Option<u32>,
    /// `error` or `warning` (notes are folded into `notes`).
    pub level: String,
    /// Error code (`E0308`), lint (`unused_variables`), warning flag
    /// (`-Wunused-variable`), clang-tidy check, `linker`, `driver` or `cmake`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    /// Label of the primary span (rustc), e.g. "expected `String`, found `i32`".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Project line (`file:line:col`) that led to an error reported inside a template or a
    /// system header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_location: Option<String>,
    /// `help:` / `note:` lines attached to this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub notes_omitted: usize,
    /// Suggested edits that fix this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<Fix>,
}

impl CompilerDiagnostic {
    fn new(level: &str, message: impl Into<String>) -> Self {
        Self {
            file: None,
            line: None,
            col: None,
            end_line: None,
            end_col: None,
            level: level.to_string(),
            code: None,
            message: message.into(),
            label: None,
            user_location: None,
            notes: Vec::new(),
            notes_omitted: 0,
            fixes: Vec::new(),
        }
    }

    pub(crate) fn push_note(&mut self, note: String) {
        if self.notes.contains(&note) {
            return;
        }
        if self.notes.len() < MAX_PARSED_NOTES {
            self.notes.push(note);
        } else {
            self.notes_omitted += 1;
        }
    }

    /// Keep at most `max` notes, counting the rest in `notes_omitted`. Both ends of an
    /// instantiation chain survive (the last one is where the project started it), while
    /// repeated locations, system headers and overload candidates go first.
    pub(crate) fn trim_notes(&mut self, max: usize) {
        if self.notes.len() <= max {
            return;
        }
        let mut useful: Vec<usize> = Vec::new();
        let mut rest: Vec<usize> = Vec::new();
        for (i, note) in self.notes.iter().enumerate() {
            let loc = note_location(note);
            let repeated = loc.is_some() && useful.last().is_some_and(|&p| note_location(&self.notes[p]) == loc);
            if repeated || note.starts_with("note: candidate") || loc.is_some_and(is_system_path) {
                rest.push(i);
            } else {
                useful.push(i);
            }
        }
        let mut keep = useful;
        if keep.len() > max {
            let tail = keep.split_off(keep.len() - max / 2);
            keep.truncate(max - max / 2);
            keep.extend(tail);
        } else {
            let room = (max - keep.len()).min(2);
            keep.extend(rest.into_iter().take(room));
            keep.sort_unstable();
        }
        self.notes_omitted += self.notes.len() - keep.len();
        self.notes = keep.iter().map(|&i| std::mem::take(&mut self.notes[i])).collect();
    }

    /// Cut very long text (C++ type names, mostly); every cut leaves a `…`.
    pub(crate) fn clip_text(&mut self, max_message: usize, max_note: usize) {
        if self.message.len() > max_message {
            self.message = clip(&self.message, max_message);
        }
        for n in &mut self.notes {
            if n.len() > max_note {
                // The location ends the note and is worth more than the middle of a type name.
                let loc = note_location(n).map(|l| format!(" ({l})")).unwrap_or_default();
                let body = &n[..n.len() - loc.len()];
                *n = format!("{}{loc}", clip(body, max_note));
            }
        }
    }

    /// `file:line:col: message` (used in summaries).
    pub fn short(&self) -> String {
        self.short_rel(None)
    }

    /// [`Self::short`] with `file` relative to `base` when it lies inside it.
    pub fn short_rel(&self, base: Option<&Path>) -> String {
        let mut s = String::new();
        if let Some(f) = &self.file {
            let rel = base
                .and_then(|b| Path::new(f).strip_prefix(b).ok())
                .filter(|r| !r.as_os_str().is_empty())
                .map(|r| r.display().to_string());
            s.push_str(rel.as_deref().unwrap_or(f));
            if let Some(l) = self.line {
                s.push_str(&format!(":{l}"));
                if let Some(c) = self.col {
                    s.push_str(&format!(":{c}"));
                }
            }
            s.push_str(": ");
        }
        s.push_str(&self.message);
        if let Some(label) = &self.label {
            s.push_str(&format!(" ({label})"));
        }
        if let Some(from) = self
            .user_location
            .as_ref()
            .filter(|_| self.file.as_deref().is_some_and(is_system_path))
        {
            s.push_str(&format!(" (from {from})"));
        }
        s
    }
}

/// Native POSIX spelling of a path. Clang names GCC's headers through chains like
/// `/usr/bin/../lib64/gcc/.../../../../include`: shorten them when that finds the same file.
pub fn native_path(p: &str) -> String {
    if !p.starts_with('/') || !p.contains("/../") {
        return p.to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    let short = format!("/{}", parts.join("/"));
    let same = matches!((std::fs::canonicalize(&short), std::fs::canonicalize(p)), (Ok(a), Ok(b)) if a == b);
    if same {
        short
    } else {
        p.to_string()
    }
}

/// Make a diagnostic path absolute: try each base directory and its ancestors
/// (Cargo reports paths relative to the *workspace* root, Ninja relative to the
/// build directory). Falls back to the first base when nothing exists on disk.
pub fn absolutize(name: &str, bases: &[&Path]) -> String {
    let p = Path::new(name);
    if p.is_absolute() || name.starts_with('<') {
        return native_path(name);
    }
    for base in bases {
        for anc in base.ancestors() {
            let candidate = anc.join(p);
            if candidate.exists() {
                return native_path(&candidate.display().to_string());
            }
        }
    }
    match bases.first() {
        Some(b) => native_path(&b.join(p).display().to_string()),
        None => native_path(name),
    }
}

/// [`absolutize`] for `file:line[:col]`.
pub(crate) fn absolutize_location(loc: &str, bases: &[&Path]) -> String {
    match split_location(loc) {
        Some((file, line, col)) => {
            let col = col.map(|c| format!(":{c}")).unwrap_or_default();
            format!("{}:{line}{col}", absolutize(&file, bases))
        }
        None => loc.to_string(),
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Apply [`absolutize`] to every path in `diags`.
pub fn absolutize_diagnostics(diags: &mut [CompilerDiagnostic], bases: &[&Path]) {
    for d in diags {
        if let Some(f) = &d.file {
            d.file = Some(absolutize(f, bases));
        }
        if let Some(loc) = &d.user_location {
            d.user_location = Some(absolutize_location(loc, bases));
        }
        for fix in &mut d.fixes {
            fix.file = absolutize(&fix.file, bases);
        }
    }
}

// ---------------------------------------------------------------------------
// Cargo / rustc JSON
// ---------------------------------------------------------------------------
