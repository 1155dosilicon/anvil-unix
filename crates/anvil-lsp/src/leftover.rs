//! Uses of a renamed identifier that the language server did not (or cannot) rename.
//!
//! rust-analyzer and clangd never touch macro bodies, documentation examples or code that is
//! not part of the build. A textual search finds what is left, so a rename is never
//! reported as complete when the project no longer compiles.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::edit::{comparable, edit_spans, Change, RawEdit};
use crate::scan::{walk, MAX_WALK_ENTRIES};
use crate::types::{clip_snippet, is_cpp_header, is_ident_char, LanguageKind};

const MAX_FILE_BYTES: u64 = 4 << 20;
const MAX_TOTAL_BYTES: u64 = 128 << 20;
/// Occurrences listed (all are counted).
const MAX_LISTED: usize = 5;

/// Where a leftover occurrence is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftoverKind {
    /// Inside a `#define` or `macro_rules!` body.
    Macro,
    /// In a source file that `compile_commands.json` does not list.
    NotInBuild,
    /// Rust documentation example (run by `cargo test`).
    DocTest,
    /// Plain code the server did not link to the symbol: another symbol with the same
    /// name, or code disabled by `cfg`/`#if`.
    Code,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leftover {
    pub file: PathBuf,
    pub line: u32,
    pub kind: LeftoverKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Remaining textual uses of the old name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Leftovers {
    pub total: usize,
    /// First occurrences, the ones most likely to break the build first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Leftover>,
    /// The project is too large to search completely.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub search_truncated: bool,
    /// Occurrences that are real uses unless another symbol shares the name.
    #[serde(skip)]
    pub likely: usize,
    /// Occurrences in files the rename does not edit.
    #[serde(skip)]
    pub in_other_files: usize,
    /// Files with occurrences the server might still link to the symbol if it reads them.
    #[serde(skip)]
    pub unread: Vec<PathBuf>,
    /// Every occurrence of kind [`LeftoverKind::Code`].
    #[serde(skip)]
    pub code: Vec<CodeUse>,
}

/// Where a plain-code occurrence starts, in LSP coordinates (0-based line, UTF-16 character).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodeUse {
    pub file: PathBuf,
    pub line: u32,
    pub character: u32,
    /// After `.`, `->` or `::`.
    pub qualified: bool,
}

/// What to search for, and where.
pub struct Search<'a> {
    pub kind: LanguageKind,
    pub roots: &'a [PathBuf],
    pub name: &'a str,
    /// Limit the search to this file (symbols with internal linkage).
    pub only: Option<&'a Path>,
    /// Canonical paths of the sources in `compile_commands.json`, when there is one.
    pub built: Option<&'a HashSet<PathBuf>>,
    /// The symbol is global in C/C++: the same name elsewhere most likely means it.
    pub global: bool,
    /// Plain-code occurrences that probably mean the symbol as well.
    pub suspects: &'a HashSet<CodeUse>,
}

/// Search the project for whole-word uses of the old name outside `changes` (not yet applied).
/// Ordinary comments and string literals do not count.
pub fn find(search: &Search<'_>, changes: &[Change]) -> Leftovers {
    let mut out = Leftovers::default();
    let mut hits: Vec<(bool, Leftover)> = Vec::new();
    let mut read = 0u64;
    let files = match search.only {
        Some(f) => vec![f.to_path_buf()],
        None => {
            let kind = search.kind;
            let found = walk(
                search.roots,
                &|p| LanguageKind::from_path(p) == Some(kind),
                MAX_WALK_ENTRIES,
            );
            out.search_truncated = found.truncated;
            found.files.into_iter().map(|(p, _)| p).collect()
        }
    };
    let mut edits_of: HashMap<String, Vec<RawEdit>> = HashMap::new();
    for c in changes {
        if let Change::Edit { file, edits } = c {
            if let Some(key) = comparable(file) {
                edits_of.entry(key).or_default().extend(edits.iter().cloned());
            }
        }
    }
    let mut seen = HashSet::new();
    for file in files {
        let Some(key) = comparable(&file) else { continue };
        if !seen.insert(key.clone()) {
            continue;
        }
        let size = std::fs::metadata(&file).map_or(0, |m| m.len());
        if size > MAX_FILE_BYTES || read + size > MAX_TOTAL_BYTES {
            out.search_truncated = true;
            continue;
        }
        read += size;
        let Ok(bytes) = std::fs::read(&file) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        if !text.contains(search.name) {
            continue;
        }
        let edits = edits_of.get(&key);
        let edited = edits.is_some();
        let covered = edits.map_or_else(Vec::new, |e| edit_spans(&text, e));
        let not_built = search
            .built
            .is_some_and(|b| !is_cpp_header(&file) && !b.contains(Path::new(&key)));
        let regions = Regions::of(&text, search.kind);
        for at in word_offsets(&text, search.name) {
            let end = at + search.name.len();
            // Zero-length insertions next to the name (field shorthand) cover it as well.
            if covered.iter().any(|&(a, b)| a <= end && b >= at) {
                continue;
            }
            let Some(kind) = regions.classify(at) else { continue };
            let kind = if kind == LeftoverKind::Code && not_built {
                LeftoverKind::NotInBuild
            } else {
                kind
            };
            let readable = kind == LeftoverKind::NotInBuild || (search.global && kind == LeftoverKind::Code);
            if readable && out.unread.last() != Some(&file) {
                out.unread.push(file.clone());
            }
            let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
            let line_number = text[..at].matches('\n').count() as u32;
            let mut suspect = false;
            if kind == LeftoverKind::Code {
                let before = text[start..at].trim_start_matches('\u{feff}');
                let found = CodeUse {
                    file: file.clone(),
                    line: line_number,
                    character: before.encode_utf16().count() as u32,
                    qualified: ["::", ".", "->"].iter().any(|q| before.trim_end().ends_with(q)),
                };
                suspect = search.suspects.contains(&found);
                out.code.push(found);
            }
            out.total += 1;
            out.likely += usize::from(search.global || suspect || kind != LeftoverKind::Code);
            out.in_other_files += usize::from(!edited);
            let line = text[start..].lines().next().unwrap_or("");
            hits.push((
                !suspect,
                Leftover {
                    file: file.clone(),
                    line: line_number + 1,
                    kind,
                    snippet: clip_snippet(line),
                },
            ));
        }
    }
    hits.sort_by(|(a_rest, a), (b_rest, b)| (a.kind, a_rest, &a.file, a.line).cmp(&(b.kind, b_rest, &b.file, b.line)));
    hits.truncate(MAX_LISTED);
    out.items = hits.into_iter().map(|(_, l)| l).collect();
    out
}

/// Files named by `#[path = "..."]` on the `mod` declarations that `edits` rename, without
/// the leading `./` and `../`.
pub(crate) fn module_paths(text: &str, edits: &[crate::edit::RawEdit]) -> Vec<PathBuf> {
    let inert = inert_spans(text, LanguageKind::Rust);
    let mut paths = Vec::new();
    for (start, _) in edit_spans(text, edits) {
        let before = text[..start].trim_end();
        if !before.strip_suffix("mod").is_some_and(|b| !b.ends_with(is_ident_char)) {
            continue;
        }
        let from = text[..start]
            .match_indices([';', '{', '}'])
            .map(|(i, _)| i)
            .rfind(|&i| !within(&inert, i))
            .map_or(0, |i| i + 1);
        for at in word_offsets(&text[from..start], "path") {
            let at = from + at;
            let value = text[at + 4..start].trim_start().strip_prefix('=').map(str::trim_start);
            let Some(quoted) = value.filter(|_| !within(&inert, at)) else {
                continue;
            };
            let literal = quoted.trim_start_matches(['r', '#']).strip_prefix('"');
            if let Some((name, _)) = literal.and_then(|l| l.split_once('"')) {
                let mut file = PathBuf::new();
                for part in Path::new(name).components() {
                    match part {
                        std::path::Component::Normal(p) => file.push(p),
                        std::path::Component::CurDir => {}
                        _ => file = PathBuf::new(),
                    }
                }
                if !file.as_os_str().is_empty() {
                    paths.push(file);
                }
            }
        }
    }
    paths
}

/// Those of `edits` that rename the name a declaration such as `using ns::Name;` brings in.
pub(crate) fn using_declaration_edits<'a>(text: &str, edits: &'a [RawEdit]) -> Vec<&'a RawEdit> {
    if word_offsets(text, "using").is_empty() {
        return Vec::new();
    }
    let inert = inert_spans(text, LanguageKind::Cpp);
    let renames_using = |(start, end): (usize, usize)| {
        let from = text[..start]
            .match_indices([';', '{', '}'])
            .map(|(i, _)| i)
            .rfind(|&i| !within(&inert, i))
            .map_or(0, |i| i + 1);
        let statement = &text[from..start];
        let using = word_offsets(statement, "using")
            .into_iter()
            .rfind(|&i| !within(&inert, from + i));
        using.is_some_and(|i| {
            let head = statement[i..].trim_end();
            // `using X = ns::Name;` declares another name.
            head.ends_with("::") && !head.contains('=') && text[end..].trim_start().starts_with([';', ',', '.'])
        })
    };
    let spans = edit_spans(text, edits);
    edits
        .iter()
        .zip(spans)
        .filter(|(_, s)| renames_using(*s))
        .map(|(e, _)| e)
        .collect()
}

/// The `ns` of `ns::Name` for the name at `edit`; empty if there is none.
pub(crate) fn qualifier<'a>(text: &'a str, edit: &RawEdit) -> &'a str {
    let start = edit_spans(text, std::slice::from_ref(edit))[0].0;
    let Some(owner) = text[..start].trim_end().strip_suffix("::") else {
        return "";
    };
    let owner = owner.trim_end();
    let name = owner.trim_end_matches(is_ident_char);
    &owner[name.len()..]
}

/// Byte offsets of `word` as a whole identifier.
pub(crate) fn word_offsets(text: &str, word: &str) -> Vec<usize> {
    if word.is_empty() {
        return Vec::new();
    }
    text.match_indices(word)
        .map(|(i, _)| i)
        .filter(|&i| {
            !text[..i].chars().next_back().is_some_and(is_ident_char)
                && !text[i + word.len()..].chars().next().is_some_and(is_ident_char)
        })
        .collect()
}

/// Parts of a source file that are not plain code.
#[derive(Default)]
struct Regions {
    /// Comments and string/char literals.
    inert: Vec<(usize, usize)>,
    /// `#include` lines: file names, not identifiers.
    includes: Vec<(usize, usize)>,
    macros: Vec<(usize, usize)>,
    doc_tests: Vec<(usize, usize)>,
}

fn within(spans: &[(usize, usize)], at: usize) -> bool {
    let next = spans.partition_point(|&(a, _)| a <= at);
    next > 0 && at < spans[next - 1].1
}

impl Regions {
    fn classify(&self, at: usize) -> Option<LeftoverKind> {
        if within(&self.doc_tests, at) {
            Some(LeftoverKind::DocTest)
        } else if within(&self.inert, at) || within(&self.includes, at) {
            None
        } else if within(&self.macros, at) {
            Some(LeftoverKind::Macro)
        } else {
            Some(LeftoverKind::Code)
        }
    }

    fn of(text: &str, kind: LanguageKind) -> Self {
        let mut r = Self {
            inert: inert_spans(text, kind),
            ..Self::default()
        };
        match kind {
            LanguageKind::Rust => {
                r.doc_tests = doc_test_spans(text);
                for (at, _) in text.match_indices("macro_rules!") {
                    if !within(&r.inert, at) {
                        if let Some(end) = r.block_end(text, at) {
                            r.macros.push((at, end));
                        }
                    }
                }
            }
            LanguageKind::Cpp => {
                let mut start = 0;
                let mut open: Option<usize> = None;
                for line in text.split_inclusive('\n') {
                    let end = start + line.len();
                    let directive = line.trim_start().strip_prefix('#').map(str::trim_start);
                    if directive.is_some_and(|d| d.starts_with("include")) {
                        r.includes.push((start, end));
                    }
                    if open.is_none() && directive.is_some_and(|d| d.starts_with("define")) && !within(&r.inert, start)
                    {
                        open = Some(start);
                    }
                    if let Some(from) = open {
                        if !line.trim_end_matches(['\n', '\r']).ends_with('\\') {
                            r.macros.push((from, end));
                            open = None;
                        }
                    }
                    start = end;
                }
            }
        }
        r
    }

    /// End of the first bracketed block after `from`.
    fn block_end(&self, text: &str, from: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (i, b) in text.bytes().enumerate().skip(from) {
            if !matches!(b, b'{' | b'(' | b'[' | b'}' | b')' | b']') || within(&self.inert, i) {
                continue;
            }
            if matches!(b, b'{' | b'(' | b'[') {
                depth += 1;
            } else {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i + 1);
                }
            }
        }
        None
    }
}

/// Fenced code in `///` and `//!` comments, one span per line.
fn doc_test_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    let mut in_code = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        match t.strip_prefix("///").or_else(|| t.strip_prefix("//!")) {
            Some(doc) => {
                if let Some(info) = doc.trim().strip_prefix("```") {
                    // Only fences rustdoc compiles; ```text, ```c and the like are prose.
                    in_code = !in_code
                        && info.split(',').map(str::trim).all(|w| {
                            w.is_empty()
                                || w.starts_with("edition")
                                || matches!(w, "rust" | "no_run" | "should_panic" | "compile_fail")
                        });
                } else if in_code {
                    spans.push((start, start + line.len()));
                }
            }
            None => in_code = false,
        }
        start += line.len();
    }
    spans
}

/// Comments and string/char literals, in order.
fn inert_spans(text: &str, kind: LanguageKind) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let rust = kind == LanguageKind::Rust;
    let mut spans = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let ident_before = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                i = text[i..].find('\n').map_or(b.len(), |n| i + n);
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut depth = 1;
                i += 2;
                while i < b.len() && depth > 0 {
                    if b[i..].starts_with(b"*/") {
                        depth -= 1;
                        i += 2;
                    } else if rust && b[i..].starts_with(b"/*") {
                        depth += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => i = quoted_end(b, i, b'"'),
            b'r' if rust
                && (!ident_before || b[i - 1] == b'b' || b[i - 1] == b'c')
                && raw_hashes(b, i + 1).is_some() =>
            {
                let hashes = raw_hashes(b, i + 1).unwrap_or(0);
                let close = format!("\"{}", "#".repeat(hashes));
                let body = i + 2 + hashes;
                i = text
                    .get(body..)
                    .and_then(|t| t.find(&close))
                    .map_or(b.len(), |n| body + n + close.len());
            }
            b'R' if !rust && b.get(i + 1) == Some(&b'"') => match text[i + 2..].find('(') {
                Some(n) if n <= 16 => {
                    let close = format!("){}\"", &text[i + 2..i + 2 + n]);
                    let body = i + 3 + n;
                    i = text[body..].find(&close).map_or(b.len(), |m| body + m + close.len());
                }
                _ => {
                    i += 1;
                    continue;
                }
            },
            // C++ digit separators (1'000) and Rust lifetimes are not literals.
            b'\'' if !ident_before || matches!(b[i - 1], b'b' | b'L' | b'u' | b'U') => {
                let lifetime = rust && b.get(i + 1) != Some(&b'\\') && text[i + 1..].chars().nth(1) != Some('\'');
                if lifetime {
                    i += 1;
                    continue;
                }
                i = quoted_end(b, i, b'\'');
            }
            _ => {
                i += 1;
                continue;
            }
        }
        spans.push((start, i));
    }
    spans
}

/// Number of `#` before the opening quote of a raw string starting at `i`.
fn raw_hashes(b: &[u8], i: usize) -> Option<usize> {
    let n = b[i.min(b.len())..].iter().take_while(|&&c| c == b'#').count();
    (b.get(i + n) == Some(&b'"')).then_some(n)
}

fn quoted_end(b: &[u8], open: usize, quote: u8) -> usize {
    let mut i = open + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            c if c == quote => return i + 1,
            _ => {}
        }
        i += 1;
    }
    b.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str, name: &str, kind: LanguageKind) -> Vec<LeftoverKind> {
        let r = Regions::of(text, kind);
        word_offsets(text, name)
            .into_iter()
            .filter_map(|i| r.classify(i))
            .collect()
    }

    #[test]
    fn classifies_rust_and_c_occurrences() {
        use LeftoverKind::*;
        let rs = "/// soma is prose\n/// ```\n/// soma(1);\n/// ```\n/// ```text\n/// soma\n/// ```\nfn f<'a>(x: &'a str) { soma(); r#\"soma \" \"#; 'x'; \"soma\"; /* /* soma */ soma */ }\nmacro_rules! m { ($x:expr) => { soma($x) }; }\nfn g() { soma_b(); soma(); }\n";
        assert_eq!(kinds(rs, "soma", LanguageKind::Rust), [DocTest, Code, Macro, Code]);
        let c =
            "// f\n#define D(x) \\\n  f((x), 1'000)\nint a = f(1, 'f', \"f\", R\"x(f)\")x\");\n#include <f>\nint f2;\n";
        assert_eq!(kinds(c, "f", LanguageKind::Cpp), [Macro, Code]);
    }

    #[test]
    fn finds_uses_outside_the_edits_and_counts_all() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.c");
        let b = tmp.path().join("b.c");
        std::fs::write(&a, "int f(void);\n#define G f()\n").unwrap();
        std::fs::write(&b, "int x(void) { return f(); }\n".repeat(9)).unwrap();
        let changes = [Change::Edit {
            file: a.clone(),
            edits: vec![crate::edit::RawEdit {
                start_line: 0,
                start_char: 4,
                end_line: 0,
                end_char: 5,
                new_text: "g".into(),
            }],
        }];
        let built: HashSet<PathBuf> = [std::fs::canonicalize(&a).unwrap()].into();
        let search = Search {
            kind: LanguageKind::Cpp,
            roots: &[tmp.path().to_path_buf()],
            name: "f",
            only: None,
            built: Some(&built),
            global: false,
            suspects: &HashSet::new(),
        };
        let l = find(&search, &changes);
        assert_eq!(
            (l.total, l.likely, l.in_other_files, l.items.len()),
            (10, 10, 9, MAX_LISTED)
        );
        assert_eq!((l.items[0].kind, l.items[0].line), (LeftoverKind::Macro, 2));
        assert_eq!(l.items[1].kind, LeftoverKind::NotInBuild);
        let only = find(
            &Search {
                only: Some(&a),
                ..search
            },
            &changes,
        );
        assert_eq!(only.total, 1);
    }
}
