//! Which files of a C/C++ project may not find one of their headers.
//!
//! clangd's index has no links for names whose declaration a file never saw. Reading the
//! `#include` lines tells which files to ask about without parsing the whole project. It does
//! not evaluate `#if`, so a file named here may still be fine.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::types::is_cpp_header;

/// One command of `compile_commands.json`: its source and what it says about headers.
#[derive(Debug, Clone, Default)]
pub(crate) struct Unit {
    /// Canonical path.
    pub source: PathBuf,
    dirs: Rc<SearchDirs>,
    /// Arguments of `-include`.
    forced: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq, Hash)]
struct SearchDirs {
    /// For `"name"` only.
    quote: Vec<PathBuf>,
    all: Vec<PathBuf>,
}

impl Unit {
    pub(crate) fn new(source: PathBuf, directory: &Path, args: &[&str]) -> Self {
        let mut dirs = SearchDirs {
            quote: vec![],
            all: vec![],
        };
        let mut forced = Vec::new();
        let mut args = args.iter().map(|a| a.trim_matches(['"', '\'']));
        while let Some(arg) = args.next() {
            let mut value = |flag: &str| match arg.strip_prefix(flag)? {
                "" => args.next(),
                joined => Some(joined.trim_matches(['"', '\''])),
            };
            if let Some(dir) = value("-iquote") {
                dirs.quote.push(directory.join(dir));
            } else if let Some(dir) = value("-I")
                .or_else(|| value("-isystem"))
                .or_else(|| value("-idirafter"))
            {
                dirs.all.push(directory.join(dir));
            } else if let Some(file) = (arg != "-include-pch").then(|| value("-include")).flatten() {
                // Relative to the working directory first.
                forced.push(file.to_string());
                if !dirs.quote.iter().any(|d| d == directory) {
                    dirs.quote.push(directory.to_path_buf());
                }
            }
        }
        Self {
            source,
            dirs: Rc::new(dirs),
            forced,
        }
    }
}

/// Those of the `wanted` files (canonical paths) that are sources with a header that cannot be
/// found, or headers that only such sources include. Each one comes with the sources in doubt it
/// belongs to: itself, or the ones that include it.
pub(crate) fn doubtful(units: &[Unit], wanted: &HashSet<PathBuf>) -> HashMap<PathBuf, Vec<PathBuf>> {
    let mut out: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let any_header = wanted.iter().any(|f| is_cpp_header(f));
    let mut reader = Reader {
        system: system_dirs(),
        ..Reader::default()
    };
    // Headers a source without doubts includes: the index has their uses.
    let mut sound: HashSet<PathBuf> = HashSet::new();
    for unit in units {
        if !any_header && !wanted.contains(&unit.source) {
            continue;
        }
        let (headers, missing) = reader.closure(unit);
        for file in std::iter::once(&unit.source).chain(&headers) {
            if !wanted.contains(file) {
                continue;
            }
            if missing {
                let sources = out.entry(file.clone()).or_default();
                if !sources.contains(&unit.source) {
                    sources.push(unit.source.clone());
                }
            } else if *file != unit.source {
                sound.insert(file.clone());
            }
        }
    }
    out.retain(|f, _| !sound.contains(f));
    out
}

/// `#include` names of a file: `(name, in quotes)`; `None` for one given by a macro.
type Names = Rc<Vec<Option<(String, bool)>>>;
/// Project headers a file includes, and whether it includes one that cannot be found.
type Found = Rc<(Vec<PathBuf>, bool)>;

#[derive(Default)]
struct Reader {
    system: Vec<PathBuf>,
    names: HashMap<PathBuf, Names>,
    found: HashMap<(Rc<SearchDirs>, PathBuf), Found>,
}

impl Reader {
    fn closure(&mut self, unit: &Unit) -> (HashSet<PathBuf>, bool) {
        let mut missing = false;
        let mut headers = HashSet::new();
        let mut stack = vec![unit.source.clone()];
        for name in &unit.forced {
            match self.find(&unit.dirs, None, name, true) {
                Some(Some(header)) => stack.push(header),
                Some(None) => {}
                None => missing = true,
            }
        }
        let mut seen: HashSet<PathBuf> = stack.iter().cloned().collect();
        while let Some(file) = stack.pop() {
            let found = self.includes_of(&unit.dirs, &file);
            missing |= found.1;
            for header in &found.0 {
                if seen.insert(header.clone()) {
                    stack.push(header.clone());
                }
            }
            if file != unit.source {
                headers.insert(file);
            }
        }
        (headers, missing)
    }

    fn includes_of(&mut self, dirs: &Rc<SearchDirs>, file: &Path) -> Found {
        let key = (Rc::clone(dirs), file.to_path_buf());
        if let Some(found) = self.found.get(&key) {
            return Rc::clone(found);
        }
        let names = Rc::clone(
            self.names
                .entry(file.to_path_buf())
                .or_insert_with(|| Rc::new(include_names(file))),
        );
        let mut out = (Vec::new(), false);
        for name in names.iter() {
            match name
                .as_ref()
                .and_then(|(n, quoted)| self.find(dirs, file.parent(), n, *quoted))
            {
                Some(header) => out.0.extend(header),
                None => out.1 = true,
            }
        }
        let out = Rc::new(out);
        self.found.insert(key, Rc::clone(&out));
        out
    }

    /// `None`: not found; `Some(None)`: a header of the system.
    fn find(&self, dirs: &SearchDirs, own: Option<&Path>, name: &str, quoted: bool) -> Option<Option<PathBuf>> {
        let near = own.into_iter().chain(dirs.quote.iter().map(PathBuf::as_path));
        let found = near
            .filter(|_| quoted)
            .chain(dirs.all.iter().map(PathBuf::as_path))
            .map(|d| d.join(name))
            .find(|p| p.is_file());
        match found {
            Some(p) => {
                let p = std::fs::canonicalize(p).ok()?;
                Some((!p.starts_with("/usr")).then_some(p))
            }
            None => self.system.iter().any(|d| d.join(name).is_file()).then_some(None),
        }
    }
}

fn include_names(file: &Path) -> Vec<Option<(String, bool)>> {
    let bytes = std::fs::read(file).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let mut names = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some(rest) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix("include") else {
            continue;
        };
        // `#include_next` continues a search that found the header it is in.
        if rest.starts_with("_next") {
            continue;
        }
        let rest = rest.trim_start();
        names.push(match rest.strip_prefix('"') {
            Some(r) => r.split_once('"').map(|(n, _)| (n.to_string(), true)),
            None => rest
                .strip_prefix('<')
                .and_then(|r| r.split_once('>'))
                .map(|(n, _)| (n.to_string(), false)),
        });
    }
    names
}

/// Where the installed compilers look for headers by themselves.
fn system_dirs() -> Vec<PathBuf> {
    fn below(dir: &str) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|e| e.path()).filter(|p| p.is_dir()).collect()
    }
    let mut dirs: Vec<PathBuf> = vec!["/usr/local/include".into(), "/usr/include".into()];
    let is_target = |p: &PathBuf| p.join("bits").is_dir() || p.join("asm").is_dir();
    dirs.extend(below("/usr/include").into_iter().filter(is_target));
    dirs.extend(below("/usr/include/c++"));
    let gcc = below("/usr/lib/gcc")
        .into_iter()
        .flat_map(|t| below(&t.to_string_lossy()));
    dirs.extend(gcc.map(|v| v.join("include")));
    let mut clang = below("/usr/lib/clang");
    for llvm in below("/usr/lib") {
        if llvm
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("llvm-"))
        {
            clang.extend(below(&llvm.join("lib/clang").to_string_lossy()));
        }
    }
    dirs.extend(clang.into_iter().map(|v| v.join("include")));
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_headers_are_found_through_other_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in [
            ("inc/ok.hpp", "#pragma once\n#include \"both.hpp\"\n"),
            ("inc/lost.hpp", "#  include <gone/x.h>\n"),
            ("inc/both.hpp", ""),
            ("inc/only.hpp", "#include \"lost.hpp\"\n"),
            ("src/near.hpp", ""),
            (
                "a.cpp",
                "#include <stdio.h>\n#include \"src/near.hpp\"\n#include <ok.hpp>\n",
            ),
            ("b.cpp", "#include \"only.hpp\"\n#include \"both.hpp\"\n"),
            ("c.cpp", "#include HEADER\n"),
            ("d.cpp", ""),
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let unit = |name: &str, args: &[&str]| Unit::new(root.join(name), &root, args);
        let units = [
            unit("a.cpp", &["cc", "-Iinc", "-c", "a.cpp"]),
            unit("b.cpp", &["cc", "-I", "inc", "-c", "b.cpp"]),
            unit("c.cpp", &["cc", "c.cpp"]),
            unit("d.cpp", &["cc", "-include", "none.h", "d.cpp"]),
            unit("d.cpp", &["cc", "-include", "inc/both.hpp", "d.cpp"]),
        ];
        let files = [
            "a.cpp",
            "b.cpp",
            "c.cpp",
            "inc/only.hpp",
            "inc/both.hpp",
            "src/near.hpp",
        ];
        let wanted: HashSet<PathBuf> = files.iter().map(|f| root.join(f)).collect();
        let found = doubtful(&units, &wanted);
        let mut names: Vec<_> = found.keys().map(|p| p.strip_prefix(&root).unwrap()).collect();
        names.sort();
        assert_eq!(names, ["b.cpp", "c.cpp", "inc/only.hpp"].map(Path::new));
        assert_eq!(found[&root.join("inc/only.hpp")], [root.join("b.cpp")]);

        let forced = |unit: &Unit| !doubtful(std::slice::from_ref(unit), &[root.join("d.cpp")].into()).is_empty();
        assert!(forced(&units[3]) && !forced(&units[4]));
    }
}
