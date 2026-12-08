//! Where AI agent configurations live on Unix/Linux (real home or sandbox).

use std::path::{Path, PathBuf};

use anvil_core::EnvMode;

use crate::error::{AgentError, Result};

/// User directories relevant to agent configuration on Unix/Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPaths {
    /// `$HOME`.
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME` or `$HOME/.config`.
    pub config_home: PathBuf,
    /// `$SILICONFLOWER_DATA_DIR` override.
    pub siliconflower_data_dir: Option<PathBuf>,
    /// `$CODEX_HOME` override.
    pub codex_home: Option<PathBuf>,
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

impl AgentPaths {
    pub fn from_mode(mode: &EnvMode) -> Result<Self> {
        match mode {
            EnvMode::Sandbox(root) => Ok(Self::sandbox(root)),
            EnvMode::Real => Self::real(),
        }
    }

    pub fn sandbox(root: &Path) -> Self {
        let home = root.join("home");
        Self {
            config_home: home.join(".config"),
            siliconflower_data_dir: None,
            codex_home: None,
            home,
        }
    }

    pub fn real() -> Result<Self> {
        let home = env_dir("HOME")
            .ok_or_else(|| AgentError::Environment("the user home directory ($HOME)".into()))?;
        let config_home = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        Ok(Self {
            config_home,
            siliconflower_data_dir: env_dir("SILICONFLOWER_DATA_DIR"),
            codex_home: env_dir("CODEX_HOME"),
            home,
        })
    }

    pub fn siliconflower_dir(&self) -> PathBuf {
        self.siliconflower_data_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".siliconflower"))
    }

    pub fn claude_cli_config(&self) -> PathBuf {
        self.home.join(".claude.json")
    }

    pub fn claude_dir(&self) -> PathBuf {
        self.home.join(".claude")
    }

    /// `$XDG_CONFIG_HOME/Claude` on Linux/BSD, or `~/Library/Application Support/Claude` on macOS.
    pub fn claude_desktop_dir(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            self.home.join("Library").join("Application Support").join("Claude")
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.config_home.join("Claude")
        }
    }

    pub fn codex_dir(&self) -> PathBuf {
        self.codex_home.clone().unwrap_or_else(|| self.home.join(".codex"))
    }

    /// `~/.agents` (shared skills directory read by Codex).
    pub fn shared_agents_dir(&self) -> PathBuf {
        self.home.join(".agents")
    }

    /// `~/.gemini/antigravity` (legacy Antigravity directory).
    pub fn antigravity_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("antigravity")
    }

    /// `~/.gemini/antigravity-cli` (Antigravity CLI app data directory).
    pub fn antigravity_cli_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("antigravity-cli")
    }

    /// `~/.gemini/config` (official Antigravity global customization discovery root).
    pub fn gemini_config_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("config")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_paths_stay_inside_the_sandbox() {
        let root = Path::new("/sandbox");
        let p = AgentPaths::from_mode(&EnvMode::Sandbox(root.into())).unwrap();
        for path in [
            p.siliconflower_dir(),
            p.claude_cli_config(),
            p.claude_desktop_dir(),
            p.codex_dir(),
            p.antigravity_dir(),
            p.antigravity_cli_dir(),
            p.gemini_config_dir(),
            p.shared_agents_dir(),
        ] {
            assert!(path.starts_with(root), "{}", path.display());
        }
        #[cfg(target_os = "macos")]
        assert_eq!(
            p.claude_desktop_dir(),
            root.join("home/Library/Application Support/Claude")
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(p.claude_desktop_dir(), root.join("home/.config/Claude"));
    }
}
