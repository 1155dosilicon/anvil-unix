//! Agent integration for `anvil-unix`: embedded skills and MCP/skill
//! configuration for AI coding agents on Unix/Linux.

pub mod agents;
pub mod config;
pub mod error;
pub mod fsutil;
pub mod paths;
pub mod skills;

pub use agents::{
    detect_agent, detect_all, parse_agent_list, remove_agent, setup_agent, Action, AgentContext, AgentId, AgentReport,
    AgentStatus, McpStatus, RemoveOptions, Selection, SetupOptions,
};
pub use config::{generic_snippet, ConfigFormat, McpEntry, SERVER_KEY};
pub use error::{AgentError, Result};
pub use paths::AgentPaths;
pub use skills::{embedded, embedded_skill, is_managed, managed_names, Skill, SkillLayout, MANAGED_MARKER};
