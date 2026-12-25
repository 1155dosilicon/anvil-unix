//! Parsers that turn raw compiler, linker, test-runner and debugger output into
//! structured, agent-friendly data (1-based lines and columns everywhere).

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

/// Upper bound of diagnostics kept per run (the first ones matter most).
pub const MAX_DIAGNOSTICS: usize = 60;
const MAX_NOTES: usize = 8;
const MAX_FAILURE_MESSAGE: usize = 1_500;

/// Push a diagnostic while deduplicating and ensuring errors are never dropped
/// just because `MAX_DIAGNOSTICS` was already filled by warnings.
fn push_diagnostic(out: &mut Vec<CompilerDiagnostic>, diag: CompilerDiagnostic) -> Option<usize> {
    if let Some(idx) = out.iter().position(|o| o.same_place(&diag)) {
        return Some(idx);
    }
    if out.len() < MAX_DIAGNOSTICS {
        out.push(diag);
        return Some(out.len() - 1);
    }
    if diag.level == "error" {
        if let Some(evict) = out.iter().rposition(|o| o.level != "error") {
            out.remove(evict);
            out.push(diag);
            return Some(out.len() - 1);
        }
    }
    None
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
    /// `help:` / `note:` lines attached to this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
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
            notes: Vec::new(),
            fixes: Vec::new(),
        }
    }

    fn same_place(&self, other: &Self) -> bool {
        self.file == other.file
            && self.line == other.line
            && self.col == other.col
            && self.level == other.level
            && self.message == other.message
    }

    pub(crate) fn push_note(&mut self, note: String) {
        if self.notes.len() < MAX_NOTES && !self.notes.contains(&note) {
            self.notes.push(note);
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
        s
    }
}

/// Native POSIX spelling of a path.
pub fn native_path(p: &str) -> String {
    p.to_string()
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

/// Apply [`absolutize`] to every path in `diags`.
pub fn absolutize_diagnostics(diags: &mut [CompilerDiagnostic], bases: &[&Path]) {
    for d in diags {
        if let Some(f) = &d.file {
            d.file = Some(absolutize(f, bases));
        }
        for fix in &mut d.fixes {
            fix.file = absolutize(&fix.file, bases);
        }
    }
}

// ---------------------------------------------------------------------------
// Cargo / rustc JSON
// ---------------------------------------------------------------------------
