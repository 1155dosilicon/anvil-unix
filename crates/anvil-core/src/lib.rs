//! Core Unix/Linux primitives for `anvil-unix`.

pub mod doctor;
pub mod envmode;
pub mod error;
pub mod paths;
pub mod process;
pub mod scratch;
mod supervisor;
pub mod tools;

pub use envmode::{EnvMode, ENV_SANDBOX_VAR};
pub use error::{CoreError, IoContext, Result};
pub use paths::{AnvilLayout, ANVIL_HOME_ENV};

/// Package version shared across crates and reported by MCP/CLI.
pub const ANVIL_VERSION: &str = env!("CARGO_PKG_VERSION");
