//! LSP client bridge (`rust-analyzer` and `clangd`) for Anvil.
//!
//! Translates stateful LSP JSON-RPC into simple, 1-based line/column queries
//! suitable for AI agents and smaller open-weights models.

pub mod client;
pub mod edit;
pub mod error;
mod includes;
pub mod leftover;
pub mod pool;
pub mod protocol;
pub mod scan;
pub mod types;
pub mod uri;
mod uses;

pub use client::{untrusted_mode, DiagnosticsResult, LspClient, ServerCommand};
pub use edit::{EditItem, FileChange};
pub use error::{LspError, Result};
pub use leftover::{Leftover, LeftoverKind, Leftovers};
pub use pool::{CodeActionItem, CodeActionOutcome, LspPool, RenameOutcome, SymbolSearch};
pub use types::{
    attach_location_snippets, discover_workspace_root, outside_cargo_project, read_line_snippet, resolve_symbol,
    resolve_symbol_column, CallDirection, CallHierarchyEntry, CallHierarchyItem, CallHierarchyResult, DiagnosticItem,
    ExpandedMacro, HoverInfo, LanguageKind, LocationItem, ResolvedSymbol, SymbolItem,
};
pub use uri::{clean_posix_path, normalize_uri, path_to_uri, uri_to_path};
