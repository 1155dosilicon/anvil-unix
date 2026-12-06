//! Unified stdio MCP server exposing Unix/Linux toolchains, LSP bridge and skills.

pub mod diag;
pub mod protocol;
pub mod toolchain;
pub mod tools;

pub use protocol::{handle_line, serve_stdio, DEFAULT_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
pub use tools::{ToolCallOutcome, ToolRegistry};
