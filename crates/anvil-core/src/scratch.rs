//! Temporary directories for programs that leave files behind when they are killed.
//!
//! The owner holds a lock on the directory for as long as it lives. The kernel drops the lock
//! when the owner dies, SIGKILL included, so whoever needs such a directory next can tell the
//! abandoned ones apart from those in use and remove them.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A private directory, removed with everything in it when dropped.
#[derive(Debug)]
pub struct ScratchDir {
    path: PathBuf,
    /// Not inherited by child processes.
    _lock: File,
}

impl ScratchDir {
    /// Create a directory named after `prefix` in the system's temporary directory. Also removes
    /// those of the same prefix whose owner is gone.
    pub fn new(prefix: &str) -> io::Result<Self> {
        Self::new_in(&std::env::temp_dir(), prefix)
    }

    fn new_in(base: &Path, prefix: &str) -> io::Result<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let base = std::path::absolute(base)?;
        remove_abandoned(&base, prefix);
        let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
        for _ in 0..16 {
            let n = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("{prefix}{}-{n}", std::process::id()));
            // Fails if the name is taken, by a link too.
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
            match lock(&path) {
                Ok(lock) => return Ok(Self { path, _lock: lock }),
                // Another process took it for an abandoned one just before the lock.
                Err(e) => {
                    let _ = std::fs::remove_dir(&path);
                    last = e;
                }
            }
        }
        Err(last)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Lock the directory `path` unless someone else holds it.
fn lock(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    // SAFETY: plain system call on a descriptor we own.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The name may have been removed, and even used again, before the lock.
    let (ours, named) = (dir.metadata()?, std::fs::symlink_metadata(path)?);
    if (ours.dev(), ours.ino()) != (named.dev(), named.ino()) {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(dir)
}

fn remove_abandoned(base: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    // SAFETY: always succeeds.
    let me = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(prefix)) else {
            continue;
        };
        // Only names made by `new_in`: `PID-N`.
        let ours = rest.split_once('-').is_some_and(|(pid, n)| {
            [pid, n]
                .iter()
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        });
        let path = entry.path();
        if !ours || !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && m.uid() == me) {
            continue;
        }
        if let Ok(_held) = lock(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_abandoned_directories_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let first = ScratchDir::new_in(base, "x-").unwrap();
        std::fs::write(first.path().join("in-use"), "").unwrap();
        assert_eq!(std::fs::metadata(first.path()).unwrap().mode() & 0o777, 0o700);

        // Left by an owner that was killed; a user's own directory; a link to one.
        std::fs::create_dir(base.join("x-1-0")).unwrap();
        std::fs::write(base.join("x-1-0/preamble.pch"), "").unwrap();
        std::fs::create_dir(base.join("x-mine")).unwrap();
        std::os::unix::fs::symlink(base.join("x-mine"), base.join("x-2-0")).unwrap();

        let second = ScratchDir::new_in(base, "x-").unwrap();
        assert_ne!(first.path(), second.path());
        assert!(first.path().join("in-use").exists());
        assert!(!base.join("x-1-0").exists());
        assert!(base.join("x-mine").exists() && base.join("x-2-0").exists());

        let paths = [first.path().to_path_buf(), second.path().to_path_buf()];
        drop((first, second));
        assert!(paths.iter().all(|p| !p.exists()));
    }
}
