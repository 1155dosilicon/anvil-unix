//! Data directory layout for `anvil-unix` (backups, metadata).

use std::path::{Path, PathBuf};

use crate::envmode::EnvMode;
use crate::error::{CoreError, Result};

/// Optional environment variable overriding `anvil-unix`'s data directory.
pub const ANVIL_HOME_ENV: &str = "ANVIL_HOME";

/// Minimal Unix layout for `anvil-unix` (only used for config backups and metadata;
/// compilers and tools come directly from the host Unix system).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnvilLayout {
    root: PathBuf,
}

impl AnvilLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve data directory respecting [`EnvMode`]:
    /// in [`EnvMode::Sandbox`], everything stays under `<sandbox>/anvil-unix`
    /// unless `$ANVIL_HOME` explicitly points inside/elsewhere.
    pub fn for_env_mode(mode: &EnvMode) -> Result<Self> {
        match mode {
            EnvMode::Sandbox(dir) => Ok(Self::new(dir.join("anvil-unix"))),
            EnvMode::Real => Self::default_user(),
        }
    }

    /// Resolve default data directory:
    /// `$ANVIL_HOME` -> `$XDG_DATA_HOME/anvil-unix` -> `$HOME/.local/share/anvil-unix`.
    pub fn default_user() -> Result<Self> {
        if let Some(v) = std::env::var_os(ANVIL_HOME_ENV).filter(|v| !v.is_empty()) {
            return Ok(Self::new(PathBuf::from(v)));
        }
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Ok(Self::new(xdg.join("anvil-unix")));
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| CoreError::Environment("user home directory ($HOME)".into()))?;
        Ok(Self::new(home.join(".local").join("share").join("anvil-unix")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.root.join("backups")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_paths() {
        let l = AnvilLayout::new("/tmp/anvil-unix-test");
        assert_eq!(l.root(), Path::new("/tmp/anvil-unix-test"));
        assert_eq!(l.backups_dir(), PathBuf::from("/tmp/anvil-unix-test/backups"));
    }

    #[test]
    fn sandbox_env_mode_stays_inside_sandbox() {
        let sb = PathBuf::from("/tmp/my-sandbox");
        let l = AnvilLayout::for_env_mode(&EnvMode::Sandbox(sb.clone())).unwrap();
        assert!(l.root().starts_with(&sb), "{}", l.root().display());
        assert!(l.backups_dir().starts_with(&sb), "{}", l.backups_dir().display());
    }
}
