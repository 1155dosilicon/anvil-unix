//! Cheap detection of files that changed on disk, and bounded walks of a project tree.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Directory entries visited by one [`walk`] before it gives up (and says so).
pub const MAX_WALK_ENTRIES: usize = 40_000;

/// A file written this recently may be written again within the same clock tick, so its
/// stamp alone does not prove that the content is unchanged.
const RACY_WINDOW: Duration = Duration::from_millis(50);

/// Identity of one version of a file, without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i128,
    ctime: i128,
}

fn nanos(secs: i64, nsecs: i64) -> i128 {
    i128::from(secs) * 1_000_000_000 + i128::from(nsecs)
}

/// `t` in nanoseconds since the Unix epoch (comparable to [`Stamp::changed_since`]).
pub fn epoch_nanos(t: SystemTime) -> i128 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128)
}

impl Stamp {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: nanos(meta.mtime(), meta.mtime_nsec()),
            ctime: nanos(meta.ctime(), meta.ctime_nsec()),
        }
    }

    /// Content or metadata changed at or after `since` (`ctime` cannot be set back, unlike `mtime`).
    pub fn changed_since(&self, since: i128) -> bool {
        self.ctime.max(self.mtime) >= since
    }

    /// `self`, unless the file is so fresh that a later write could go unnoticed.
    pub fn settled(self) -> Option<Self> {
        let now = epoch_nanos(SystemTime::now());
        (now - self.ctime.max(self.mtime) >= RACY_WINDOW.as_nanos() as i128).then_some(self)
    }
}

pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Files found by [`walk`].
#[derive(Debug, Default)]
pub struct Walk {
    pub files: Vec<(PathBuf, Stamp)>,
    /// The entry limit was reached: some files were not visited.
    pub truncated: bool,
}

/// Directories that never hold sources written by hand (or are huge).
fn skip_dir(path: &Path, name: &str) -> bool {
    name.starts_with('.')
        || matches!(name, "node_modules" | "CMakeFiles" | "__pycache__")
        // Cargo's `target` and other caches mark themselves.
        || path.join("CACHEDIR.TAG").is_file()
}

/// Files under `roots` accepted by `want`. Hidden and cache directories are skipped and
/// linked directories are not followed (their target is visited if it is in the tree).
pub fn walk(roots: &[PathBuf], want: &dyn Fn(&Path) -> bool, max_entries: usize) -> Walk {
    let mut out = Walk::default();
    let mut canonical: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<PathBuf> = Vec::new();
    for root in roots {
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        canonical.push(canon);
    }
    for (i, root) in roots.iter().enumerate() {
        let nested = canonical
            .iter()
            .enumerate()
            .any(|(j, c)| j != i && canonical[i].starts_with(c) && (*c != canonical[i] || j < i));
        if !nested {
            stack.push(root.clone());
        }
    }
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > max_entries {
                out.truncated = true;
                return out;
            }
            let Ok(ty) = entry.file_type() else { continue };
            let path = entry.path();
            if ty.is_dir() {
                if !skip_dir(&path, &entry.file_name().to_string_lossy()) {
                    stack.push(path);
                }
            } else if want(&path) {
                // Follows links, so an edited link target is noticed through the link too.
                if let Ok(meta) = std::fs::metadata(&path) {
                    if meta.is_file() {
                        out.files.push((path, Stamp::of(&meta)));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_skips_caches_and_reports_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        for d in ["src", "target", ".git"] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
            std::fs::write(tmp.path().join(d).join("a.rs"), "").unwrap();
        }
        std::fs::write(tmp.path().join("target/CACHEDIR.TAG"), "").unwrap();
        let rs = |p: &Path| p.extension().is_some_and(|e| e == "rs");
        // A nested root is not visited twice.
        let roots = [tmp.path().to_path_buf(), tmp.path().join("src")];
        let all = walk(&roots, &rs, 100);
        assert_eq!(all.files.len(), 1, "{all:?}");
        assert!(!all.truncated);
        assert!(walk(&roots, &rs, 1).truncated);
    }

    #[test]
    fn stamps_tell_versions_apart_even_with_a_restored_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.c");
        std::fs::write(&f, "int a;").unwrap();
        let meta = std::fs::metadata(&f).unwrap();
        let first = Stamp::of(&meta);
        assert_eq!(first.settled(), None, "just written");
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(first.settled(), Some(first));
        std::fs::write(&f, "int b;").unwrap();
        let file = std::fs::File::options().write(true).open(&f).unwrap();
        file.set_modified(meta.modified().unwrap()).unwrap();
        assert_ne!(Stamp::of(&std::fs::metadata(&f).unwrap()), first);
    }
}
