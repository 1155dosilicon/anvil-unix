//! System tool discovery and environment preparation for Unix/Linux.

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Returns `true` if `path` is a regular file executable by the current user (`access(X_OK)`).
pub fn is_executable(path: &Path) -> bool {
    if !path.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return false;
    }
    let Ok(cstr) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cstr` is a valid NUL-terminated path buffer.
    unsafe { libc::access(cstr.as_ptr(), libc::X_OK) == 0 }
}

/// Extra directories checked in addition to `$PATH` (so GUI/MCP hosts that don't
/// source `~/.bashrc` still find `rustup`/`cargo`/`rust-analyzer` and `~/.local/bin`).
pub fn extra_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        let bin = PathBuf::from(cargo_home).join("bin");
        if bin.is_dir() && !dirs.contains(&bin) {
            dirs.push(bin);
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        let cargo_bin = home.join(".cargo").join("bin");
        if cargo_bin.is_dir() && !dirs.contains(&cargo_bin) {
            dirs.push(cargo_bin);
        }
        let local_bin = home.join(".local").join("bin");
        if local_bin.is_dir() && !dirs.contains(&local_bin) {
            dirs.push(local_bin);
        }
    }
    dirs
}

/// Ordered list of directories searched when resolving a tool name.
pub fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path_var) {
            if !d.as_os_str().is_empty() && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    for d in extra_search_dirs() {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    for std_dir in ["/usr/local/bin", "/usr/bin", "/bin"] {
        let p = PathBuf::from(std_dir);
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

/// Locate an executable by name across `$PATH` and standard user tool dirs (`$CARGO_HOME/bin`, `~/.cargo/bin`, `~/.local/bin`).
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return is_executable(p).then(|| p.to_path_buf());
    }
    for dir in search_dirs() {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Locate the first available executable from `names`.
pub fn find_first_tool(names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|name| find_tool(name))
}

/// Build an effective `PATH` value that guarantees `$CARGO_HOME/bin`, `~/.cargo/bin`,
/// `~/.local/bin`, and standard Unix system bin directories are included.
pub fn augmented_path() -> OsString {
    let dirs = search_dirs();
    std::env::join_paths(&dirs).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

/// Environment variables applied to spawned compiler/LSP/build processes.
pub fn tool_env_vars() -> Vec<(String, String)> {
    let mut vars = Vec::new();
    let path = augmented_path();
    if let Some(s) = path.to_str() {
        vars.push(("PATH".to_string(), s.to_string()));
    }
    // Keep legacy CMakeLists.txt (< 3.5) working under CMake 4 unless caller overrides it.
    if std::env::var_os("CMAKE_POLICY_VERSION_MINIMUM").is_none() {
        vars.push(("CMAKE_POLICY_VERSION_MINIMUM".to_string(), "3.5".to_string()));
    }
    vars
}

/// Returns `true` if `output` looks like a transient network failure from Cargo.
pub fn is_network_failure(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    [
        "could not resolve host",
        "failed to resolve host",
        "failed to download",
        "failed to fetch",
        "network is unreachable",
        "temporary failure in name resolution",
        "connection timed out",
        "spurious network error",
        "couldn't connect to server",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn finds_sh_on_unix_and_checks_execute_access() {
        assert!(find_tool("sh").is_some());
        assert!(find_tool("definitely-not-a-real-binary-xyz123").is_none());

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("script");
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable(&file));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&file));
    }

    #[test]
    fn augmented_path_contains_standard_system_dirs() {
        let p = augmented_path();
        let dirs: Vec<PathBuf> = std::env::split_paths(&p).collect();
        if Path::new("/usr/bin").is_dir() {
            assert!(dirs.contains(&PathBuf::from("/usr/bin")));
        }
    }
}
