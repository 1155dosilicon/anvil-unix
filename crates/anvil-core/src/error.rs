use std::io;
use std::path::{Path, PathBuf};

/// Errors produced by `anvil-core`.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("I/O error at '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid JSON in '{}': {message}", path.display())]
    Json { path: PathBuf, message: String },

    #[error("cannot determine {0}")]
    Environment(String),
}

pub type Result<T, E = CoreError> = std::result::Result<T, E>;

/// Attach a path to an [`io::Error`].
pub trait IoContext<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|source| CoreError::Io {
            path: path.as_ref().to_path_buf(),
            source,
        })
    }
}
