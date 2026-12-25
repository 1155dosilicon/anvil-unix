//! Agent-friendly (1-based line/column) LSP result types and language helpers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

const MAX_SNIPPET_CHARS: usize = 120;

/// Supported LSP server families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguageKind {
    Rust,
    Cpp,
}

impl LanguageKind {
    /// Detect language family from a source file extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "hh" | "m" | "mm" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// Parse explicit language hint (`"rust"`, `"c"`, `"cpp"`, `"c++"`).
    pub fn parse_hint(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rs" | "rust" | "rust-analyzer" => Some(Self::Rust),
            "c" | "cc" | "cpp" | "c++" | "cxx" | "clangd" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// LSP `languageId` for a specific file.
    pub fn lsp_language_id(self, path: &Path) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Cpp => match path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("c") => "c",
                Some("m") => "objective-c",
                Some("mm") => "objective-cpp",
                _ => "cpp",
            },
        }
    }

    /// Managed Anvil tool name for the server binary.
    pub fn server_tool(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::Cpp => "clangd",
        }
    }
}

/// C/C++ files that are normally included rather than compiled.
pub(crate) fn is_cpp_header(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "h" | "hh" | "hpp" | "hxx" | "inc" | "inl" | "ipp" | "tpp" | "txx" | "def"
        )
    })
}

/// `true` when no `Cargo.toml` (or `rust-project.json`) covers a `.rs` file: rust-analyzer
/// opens it, but answers nothing about it.
pub fn outside_cargo_project(file: &Path) -> bool {
    LanguageKind::from_path(file) == Some(LanguageKind::Rust)
        && !file.ancestors().skip(1).any(|a| {
            ["Cargo.toml", "rust-project.json", ".rust-project.json"]
                .iter()
                .any(|m| a.join(m).is_file())
        })
}

/// Returns `true` if `toml_text` defines a `[workspace]` table header (ignoring comments).
fn has_cargo_workspace_section(toml_text: &str) -> bool {
    toml_text.lines().any(|line| {
        let t = line.trim();
        if t.starts_with('#') {
            return false;
        }
        let code = t.split('#').next().unwrap_or("").trim();
        code == "[workspace]" || code.starts_with("[workspace.")
    })
}

/// Climb an unbroken chain of `CMakeLists.txt` parents (for `add_subdirectory()` projects).
fn topmost_cmake_root(ancestor: &Path) -> PathBuf {
    let mut best = ancestor;
    for higher in ancestor.ancestors().skip(1) {
        if !higher.join("CMakeLists.txt").is_file() {
            break;
        }
        best = higher;
    }
    best.to_path_buf()
}

/// Find the best workspace root for a source file (nearest Cargo.toml / CMakeLists.txt / compile_commands.json / .git).
pub fn discover_workspace_root(file: &Path, fallback: Option<&Path>) -> PathBuf {
    let start = if file.is_dir() {
        file
    } else {
        file.parent().unwrap_or(file)
    };
    match LanguageKind::from_path(file) {
        Some(LanguageKind::Rust) => {
            for ancestor in start.ancestors() {
                let cargo = ancestor.join("Cargo.toml");
                if cargo.is_file() {
                    // If this Cargo.toml itself defines `[workspace]`, it is already a standalone workspace root.
                    let is_own_workspace = std::fs::read_to_string(&cargo)
                        .map(|t| has_cargo_workspace_section(&t))
                        .unwrap_or(false);
                    if is_own_workspace {
                        return ancestor.to_path_buf();
                    }
                    // Otherwise prefer the nearest enclosing ancestor with a `[workspace]` table.
                    for higher in ancestor.ancestors().skip(1) {
                        let higher_cargo = higher.join("Cargo.toml");
                        if higher_cargo.is_file() {
                            if let Ok(text) = std::fs::read_to_string(&higher_cargo) {
                                if has_cargo_workspace_section(&text) {
                                    return higher.to_path_buf();
                                }
                            }
                        }
                    }
                    return ancestor.to_path_buf();
                }
            }
            for ancestor in start.ancestors() {
                if ancestor.join(".git").exists() {
                    return ancestor.to_path_buf();
                }
            }
        }
        Some(LanguageKind::Cpp) => {
            // Ancestor-first search for project markers so a subproject's own CMakeLists.txt
            // is never shadowed by an unrelated parent compile_commands.json.
            for ancestor in start.ancestors() {
                if ancestor.join("CMakeLists.txt").is_file() {
                    return topmost_cmake_root(ancestor);
                }
                if ancestor.join("compile_commands.json").is_file()
                    || ancestor.join(".clangd").is_file()
                    || ancestor.join("build").join("compile_commands.json").is_file()
                {
                    return ancestor.to_path_buf();
                }
            }
            for ancestor in start.ancestors() {
                if ancestor.join(".git").exists() {
                    return ancestor.to_path_buf();
                }
            }
        }
        None => {
            for ancestor in start.ancestors() {
                if ancestor.join("Cargo.toml").is_file() {
                    return ancestor.to_path_buf();
                }
                if ancestor.join("CMakeLists.txt").is_file() {
                    return topmost_cmake_root(ancestor);
                }
                if ancestor.join("compile_commands.json").is_file() {
                    return ancestor.to_path_buf();
                }
            }
            for ancestor in start.ancestors() {
                if ancestor.join(".git").exists() {
                    return ancestor.to_path_buf();
                }
            }
        }
    }

    fallback.map(Path::to_path_buf).unwrap_or_else(|| start.to_path_buf())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticItem {
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub col: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_col: u32,
    /// `"error"`, `"warning"`, `"info"`, or `"hint"`.
    pub severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
    /// Related locations (`relatedInformation`): "file:line:col: message".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<String>,
    /// Titles of quick fixes the server offers for this diagnostic
    /// (apply them with `lsp_code_actions`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HoverInfo {
    pub contents: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
}

/// Result of `rust-analyzer/expandMacro` at a Rust macro call/derive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpandedMacro {
    pub name: String,
    pub expansion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocationItem {
    pub file: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub col: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_col: u32,
    /// Trimmed source line at `line`, capped for compact agent responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Direction for `lsp_call_hierarchy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDirection {
    Incoming,
    Outgoing,
    Both,
}

impl CallDirection {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "incoming" | "in" | "callers" => Some(Self::Incoming),
            "outgoing" | "out" | "callees" => Some(Self::Outgoing),
            "both" | "all" => Some(Self::Both),
            _ => None,
        }
    }
}

/// A function/method node returned by LSP `callHierarchy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallHierarchyItem {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub file: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub col: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// One incoming caller or outgoing callee with its 1-based call sites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallHierarchyEntry {
    pub item: CallHierarchyItem,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub call_sites: Vec<LocationItem>,
}

/// Result of an LSP call hierarchy query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallHierarchyResult {
    pub target: CallHierarchyItem,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incoming: Vec<CallHierarchyEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outgoing: Vec<CallHierarchyEntry>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub external_omitted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn read_text_lossy(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let raw = String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Some(raw.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(raw))
}

pub(crate) fn clip_snippet(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim_end_matches('\r').trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        Some(trimmed.to_string())
    } else {
        let head: String = trimmed.chars().take(MAX_SNIPPET_CHARS.saturating_sub(1)).collect();
        Some(format!("{head}…"))
    }
}

/// Populate `snippet` for each location using cached per-file reads.
pub fn attach_location_snippets(locations: &mut [LocationItem]) {
    let mut cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    for loc in locations {
        if loc.snippet.is_some() || loc.line == 0 {
            continue;
        }
        let lines = cache
            .entry(loc.file.clone())
            .or_insert_with(|| read_text_lossy(&loc.file).map(|t| t.lines().map(str::to_string).collect()));
        if let Some(lines) = lines {
            if let Some(raw) = lines.get((loc.line - 1) as usize) {
                loc.snippet = clip_snippet(raw);
            }
        }
    }
}

/// Read a single trimmed 1-based line snippet from `file`.
pub fn read_line_snippet(file: &Path, line: u32) -> Option<String> {
    if line == 0 {
        return None;
    }
    let text = read_text_lossy(file)?;
    let raw = text.lines().nth((line - 1) as usize)?;
    clip_snippet(raw)
}

pub(crate) fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Matches of `symbol` in a line; `whole` is `false` when it only occurs inside longer identifiers.
struct SymbolMatches {
    offsets: Vec<usize>,
    whole: bool,
}

fn find_symbol(line_text: &str, symbol: &str) -> SymbolMatches {
    let check_left = symbol.chars().next().is_some_and(is_ident_char);
    let check_right = symbol.chars().next_back().is_some_and(is_ident_char);
    let mut whole = Vec::new();
    let mut any = Vec::new();
    let mut start = 0;
    while let Some(idx) = line_text[start..].find(symbol).map(|rel| start + rel) {
        let end = idx + symbol.len();
        any.push(idx);
        let left_ok = !check_left || !line_text[..idx].chars().next_back().is_some_and(is_ident_char);
        let right_ok = !check_right || !line_text[end..].chars().next().is_some_and(is_ident_char);
        if left_ok && right_ok {
            whole.push(idx);
        }
        // Advance by one char to avoid infinite loop and allow overlapping checks.
        start = idx + line_text[idx..].chars().next().map_or(1, char::len_utf8);
    }
    if whole.is_empty() {
        SymbolMatches {
            offsets: any,
            whole: false,
        }
    } else {
        SymbolMatches {
            offsets: whole,
            whole: true,
        }
    }
}

/// The identifier covering byte `at` of `line` (or ending right before it), without `r#`.
pub(crate) fn identifier_around(line: &str, at: usize) -> Option<&str> {
    let at = (0..=at.min(line.len())).rev().find(|&i| line.is_char_boundary(i))?;
    // `~Foo`, `'a` and `r#type`: the name follows the marker.
    let rest = &line[at..];
    let at = at
        + ["r#", "~", "'"]
            .iter()
            .find(|m| rest.starts_with(**m) && rest[m.len()..].starts_with(is_ident_char))
            .map_or(0, |m| m.len());
    let start = line[..at]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_ident_char(c))
        .last()
        .map_or(at, |(i, _)| i);
    let end = line[at..].find(|c| !is_ident_char(c)).map_or(line.len(), |n| at + n);
    (start < end).then(|| &line[start..end])
}

/// Identifier at a 1-based UTF-16 position of a file on disk.
pub fn identifier_at(file: &Path, line: u32, col: u32) -> Option<String> {
    let text = read_text_lossy(file)?;
    let line_text = text.lines().nth(line.checked_sub(1)? as usize)?;
    let mut units = 1u32;
    let mut at = line_text.len();
    for (i, ch) in line_text.char_indices() {
        if units >= col {
            at = i;
            break;
        }
        units += ch.len_utf16() as u32;
    }
    identifier_around(line_text, at).map(str::to_string)
}

/// Column of a symbol, from [`resolve_symbol`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSymbol {
    /// 1-based UTF-16 column.
    pub col: u32,
    /// Set when the symbol only occurs as part of this longer identifier.
    pub part_of: Option<String>,
}

/// [`resolve_symbol`], column only.
pub fn resolve_symbol_column(
    file: &Path,
    line: u32,
    symbol: &str,
    occurrence: Option<u32>,
    hint_col: Option<u32>,
) -> std::result::Result<u32, String> {
    resolve_symbol(file, line, symbol, occurrence, hint_col).map(|r| r.col)
}

/// Resolve a 1-based UTF-16 column for `symbol` on 1-based `line` of `file`.
///
/// Prefers identifier-boundary matches before falling back to substring matches.
/// When `occurrence` is given (1-based), selects that match; otherwise, if `hint_col`
/// is given, picks the match closest to `hint_col`; otherwise selects the first match.
pub fn resolve_symbol(
    file: &Path,
    line: u32,
    symbol: &str,
    occurrence: Option<u32>,
    hint_col: Option<u32>,
) -> std::result::Result<ResolvedSymbol, String> {
    if line == 0 {
        return Err("invalid 1-based parameter `line`: must be >= 1".into());
    }
    if symbol.is_empty() {
        return Err("parameter `symbol` cannot be empty".into());
    }
    let text = read_text_lossy(file).ok_or_else(|| format!("cannot read file: {}", file.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    let Some(raw_line) = lines.get((line - 1) as usize) else {
        return Err(format!(
            "line {line} is out of range for {} ({} line(s))",
            file.display(),
            lines.len()
        ));
    };
    let line_text = raw_line.trim_end_matches('\r');
    let SymbolMatches { offsets, whole } = find_symbol(line_text, symbol);
    if offsets.is_empty() {
        let preview = clip_snippet(line_text).unwrap_or_else(|| "<empty line>".into());
        let mut nearby: Vec<u32> = Vec::new();
        for delta in 1..=5u32 {
            for cand in [line.checked_sub(delta), line.checked_add(delta)].into_iter().flatten() {
                if cand >= 1 {
                    if let Some(cand_line) = lines.get((cand - 1) as usize) {
                        if find_symbol(cand_line.trim_end_matches('\r'), symbol).whole {
                            nearby.push(cand);
                        }
                    }
                }
            }
        }
        nearby.sort_unstable();
        nearby.dedup();
        let hint = if nearby.is_empty() {
            String::new()
        } else {
            let list = nearby.iter().take(3).map(u32::to_string).collect::<Vec<_>>().join(", ");
            format!("; found on nearby line(s): {list}")
        };
        return Err(format!(
            "symbol `{symbol}` not found on {}:{line} (`{preview}`){hint}",
            file.display()
        ));
    }
    let cols: Vec<u32> = offsets
        .iter()
        .map(|&b| line_text[..b].encode_utf16().count() as u32 + 1)
        .collect();
    let idx = if let Some(occ) = occurrence {
        let idx = occ.saturating_sub(1) as usize;
        if idx >= cols.len() {
            return Err(format!(
                "occurrence {occ} of `{symbol}` out of range on {}:{line} (found {} match(es))",
                file.display(),
                cols.len()
            ));
        }
        idx
    } else if let Some(hint) = hint_col {
        (0..cols.len()).min_by_key(|&i| cols[i].abs_diff(hint)).unwrap_or(0)
    } else {
        0
    };
    Ok(ResolvedSymbol {
        col: cols[idx],
        part_of: (!whole)
            .then(|| identifier_around(line_text, offsets[idx]).map(str::to_string))
            .flatten(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolItem {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub col: u32,
}

/// Convert LSP `SymbolKind` integer into a readable name.
pub fn symbol_kind_name(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum_member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type_parameter",
        _ => "symbol",
    }
}

pub fn severity_name(severity: Option<u64>) -> String {
    match severity {
        Some(1) => "error".into(),
        Some(2) => "warning".into(),
        Some(3) => "info".into(),
        Some(4) => "hint".into(),
        _ => "info".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_detection_covers_rust_and_cpp() {
        assert_eq!(LanguageKind::from_path(Path::new("main.rs")), Some(LanguageKind::Rust));
        assert_eq!(LanguageKind::from_path(Path::new("foo.c")), Some(LanguageKind::Cpp));
        assert_eq!(LanguageKind::from_path(Path::new("foo.HPP")), Some(LanguageKind::Cpp));
        assert_eq!(LanguageKind::from_path(Path::new("notes.md")), None);
        assert_eq!(LanguageKind::Cpp.lsp_language_id(Path::new("a.c")), "c");
        assert_eq!(LanguageKind::Cpp.lsp_language_id(Path::new("a.cpp")), "cpp");
    }

    #[test]
    fn workspace_root_prefers_cargo_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();
        let member = dir.path().join("a").join("src");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(dir.path().join("a").join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        let file = member.join("lib.rs");
        std::fs::write(&file, "pub fn hi() {}\n").unwrap();
        assert_eq!(discover_workspace_root(&file, None), dir.path());
    }

    #[test]
    fn workspace_root_climbs_nested_cmake_projects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let lib = root.join("libs").join("core");
        std::fs::create_dir_all(lib.join("src")).unwrap();
        std::fs::write(root.join("CMakeLists.txt"), "add_subdirectory(libs)\n").unwrap();
        std::fs::write(root.join("libs").join("CMakeLists.txt"), "add_subdirectory(core)\n").unwrap();
        std::fs::write(lib.join("CMakeLists.txt"), "add_library(core src/a.c)\n").unwrap();
        let file = lib.join("src").join("a.c");
        std::fs::write(&file, "int a;\n").unwrap();
        assert_eq!(discover_workspace_root(&file, None), root);

        // A gap in the chain stops the climb.
        std::fs::remove_file(root.join("libs").join("CMakeLists.txt")).unwrap();
        assert_eq!(discover_workspace_root(&file, None), lib);
    }

    #[test]
    fn workspace_root_ignores_commented_workspace_and_respects_local_cmake() {
        // Commented `# [workspace]` in parent Cargo.toml must not hijack child crate.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "# [workspace]\n[package]\nname = \"outer\"\n",
        )
        .unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        std::fs::write(inner.join("Cargo.toml"), "[package]\nname = \"inner\"\n").unwrap();
        let rs = inner.join("src/lib.rs");
        std::fs::write(&rs, "pub fn x() {}\n").unwrap();
        assert_eq!(discover_workspace_root(&rs, None), inner);

        // Standalone nested workspace (`[workspace]` in inner) stops at inner.
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        std::fs::write(inner.join("Cargo.toml"), "[workspace]\n[package]\nname = \"inner\"\n").unwrap();
        assert_eq!(discover_workspace_root(&rs, None), inner);

        // Unrelated parent compile_commands.json must not shadow subproject CMakeLists.txt.
        std::fs::write(dir.path().join("compile_commands.json"), "[]").unwrap();
        let sub_cpp = dir.path().join("sub_cpp");
        std::fs::create_dir_all(sub_cpp.join("src")).unwrap();
        std::fs::write(sub_cpp.join("CMakeLists.txt"), "project(sub)\n").unwrap();
        let cpp = sub_cpp.join("src/main.cpp");
        std::fs::write(&cpp, "int main() {}\n").unwrap();
        assert_eq!(discover_workspace_root(&cpp, None), sub_cpp);
    }

    #[test]
    fn resolve_symbol_column_handles_boundaries_occurrences_hint_and_utf16() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        std::fs::write(
            &file,
            "let foo_bar = foo(1) + foo(2);\n// 😀 emoji\nlet x = \"😀\"; let target = 42;\n",
        )
        .unwrap();

        // Prefers whole identifier `foo` over prefix of `foo_bar`.
        assert_eq!(resolve_symbol_column(&file, 1, "foo", None, None).unwrap(), 15);
        assert_eq!(resolve_symbol_column(&file, 1, "foo", Some(2), None).unwrap(), 24);
        // Hint column chooses closest occurrence.
        assert_eq!(resolve_symbol_column(&file, 1, "foo", None, Some(26)).unwrap(), 24);
        // Astral emoji occupies 2 UTF-16 code units before `target`.
        // `let x = "` (9) + `😀` (2 UTF-16) + `"; let ` (7) = 18 => 1-based col 19.
        assert_eq!(resolve_symbol_column(&file, 3, "target", None, None).unwrap(), 19);

        // Missing symbol and out-of-range line produce helpful errors (plus nearby-line hint).
        let err = resolve_symbol_column(&file, 1, "missing", None, None).unwrap_err();
        assert!(err.contains("not found") && err.contains("foo_bar"), "{err}");
        let near = resolve_symbol_column(&file, 1, "target", None, None).unwrap_err();
        assert!(near.contains("nearby line(s): 3"), "{near}");
        let oob = resolve_symbol_column(&file, 99, "foo", None, None).unwrap_err();
        assert!(oob.contains("out of range"), "{oob}");
    }

    #[test]
    fn partial_symbols_and_identifiers_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.rs");
        std::fs::write(&file, "pub fn soma(r#type: u8, ação: u8) {}\n~Foo<'a>\n").unwrap();
        let part = resolve_symbol(&file, 1, "som", None, None).unwrap();
        assert_eq!((part.col, part.part_of.as_deref()), (8, Some("soma")));
        assert_eq!(resolve_symbol(&file, 1, "soma", None, None).unwrap().part_of, None);
        // Non-ASCII letters are part of the identifier.
        let part = resolve_symbol(&file, 1, "a", Some(2), None).unwrap();
        assert_eq!(part.part_of.as_deref(), Some("ação"));
        for (line, col, want) in [
            (1, 8, "soma"),
            (1, 12, "soma"),
            (1, 13, "type"),
            (1, 26, "ação"),
            (2, 1, "Foo"),
            (2, 6, "a"),
        ] {
            assert_eq!(identifier_at(&file, line, col).as_deref(), Some(want), "{line}:{col}");
        }
        assert_eq!(identifier_at(&file, 9, 1), None);
    }

    #[test]
    fn loose_rust_files_are_recognised() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/s.rs");
        if dir.path().ancestors().any(|a| a.join("Cargo.toml").is_file()) {
            eprintln!("skipped: the temporary directory is inside a Cargo project");
            return;
        }
        assert!(outside_cargo_project(&file));
        assert!(!outside_cargo_project(&dir.path().join("a.c")));
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert!(!outside_cargo_project(&file));
    }

    #[test]
    fn attach_location_snippets_populates_and_clips_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let long = format!("    let v = \"{}\";\n", "x".repeat(200));
        std::fs::write(&file, format!("fn main() {{\n{long}}}\n")).unwrap();

        let mut locs = vec![
            LocationItem {
                file: file.clone(),
                line: 1,
                col: 4,
                end_line: 1,
                end_col: 8,
                snippet: None,
            },
            LocationItem {
                file: file.clone(),
                line: 2,
                col: 5,
                end_line: 2,
                end_col: 6,
                snippet: None,
            },
        ];
        attach_location_snippets(&mut locs);
        assert_eq!(locs[0].snippet.as_deref(), Some("fn main() {"));
        let s = locs[1].snippet.as_deref().unwrap();
        assert!(s.ends_with('…') && s.chars().count() == MAX_SNIPPET_CHARS, "{s}");
    }
}
