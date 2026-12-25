//! Agent adapters: detection, setup (MCP + skills) and surgical removal.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anvil_core::error::IoContext;
use anvil_core::{AnvilLayout, EnvMode, ANVIL_HOME_ENV};
use serde::Serialize;

use crate::config::{self, ConfigFormat, McpEntry};
use crate::error::{AgentError, Result};
use crate::fsutil::{backup, read_optional, remove_dir_if_empty, write_atomic, write_atomic_with_mode};
use crate::paths::AgentPaths;
use crate::skills::{embedded, is_managed, is_pristine, Skill, SkillLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentId {
    SiliconFlower,
    Claude,
    Codex,
    Antigravity,
}

impl AgentId {
    pub const ALL: [AgentId; 4] = [
        AgentId::SiliconFlower,
        AgentId::Claude,
        AgentId::Codex,
        AgentId::Antigravity,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentId::SiliconFlower => "siliconflower",
            AgentId::Claude => "claude",
            AgentId::Codex => "codex",
            AgentId::Antigravity => "antigravity",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            AgentId::SiliconFlower => "SiliconFlower",
            AgentId::Claude => "Claude Code / Claude Desktop",
            AgentId::Codex => "Codex",
            AgentId::Antigravity => "Antigravity",
        }
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentId {
    type Err = AgentError;
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim().to_ascii_lowercase();
        AgentId::ALL
            .into_iter()
            .find(|a| a.as_str() == s)
            .ok_or(AgentError::UnknownAgent(s))
    }
}

/// Parse `--only a,b` values (each element may itself contain commas). Deduplicated.
pub fn parse_agent_list<S: AsRef<str>>(items: &[S]) -> Result<Vec<AgentId>> {
    let mut out = Vec::new();
    for part in items.iter().flat_map(|s| s.as_ref().split(',')) {
        if part.trim().is_empty() {
            continue;
        }
        let id: AgentId = part.parse()?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// When an optional target is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Condition {
    Always,
    /// Only when the parent directory exists, unless every target is forced (`--all`).
    ParentExistsOrForced,
    /// Only when the given directory already exists (never created by anvil).
    DirExists,
}

#[derive(Debug, Clone)]
struct McpTarget {
    label: &'static str,
    path: PathBuf,
    format: ConfigFormat,
    stdio_type: bool,
    condition: Condition,
}

#[derive(Debug, Clone)]
struct SkillTarget {
    dir: PathBuf,
    layout: SkillLayout,
    condition: Condition,
    /// Directory whose existence enables a [`Condition::DirExists`] target.
    gate: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct AgentSpec {
    /// Any of these existing means the agent is installed / has been used.
    detect: Vec<PathBuf>,
    mcp: Vec<McpTarget>,
    skills: Vec<SkillTarget>,
}

fn spec(paths: &AgentPaths, id: AgentId) -> AgentSpec {
    let folder = |dir: PathBuf| SkillTarget {
        dir,
        layout: SkillLayout::Folder,
        condition: Condition::Always,
        gate: None,
    };
    let json = |label, path, stdio_type, condition| McpTarget {
        label,
        path,
        format: ConfigFormat::Json,
        stdio_type,
        condition,
    };
    match id {
        AgentId::SiliconFlower => {
            let dir = paths.siliconflower_dir();
            AgentSpec {
                detect: vec![dir.clone()],
                mcp: vec![json("config", dir.join("config.json"), false, Condition::Always)],
                skills: vec![SkillTarget {
                    dir: dir.join("skills"),
                    layout: SkillLayout::Flat,
                    condition: Condition::Always,
                    gate: None,
                }],
            }
        }
        AgentId::Claude => {
            let desktop = paths.claude_desktop_dir();
            AgentSpec {
                detect: vec![paths.claude_cli_config(), paths.claude_dir(), desktop.clone()],
                mcp: vec![
                    json("cli", paths.claude_cli_config(), true, Condition::Always),
                    json(
                        "desktop",
                        desktop.join("claude_desktop_config.json"),
                        false,
                        Condition::ParentExistsOrForced,
                    ),
                ],
                skills: vec![folder(paths.claude_dir().join("skills"))],
            }
        }
        AgentId::Codex => {
            let dir = paths.codex_dir();
            let shared = paths.shared_agents_dir();
            AgentSpec {
                detect: vec![dir.clone()],
                mcp: vec![McpTarget {
                    label: "config",
                    path: dir.join("config.toml"),
                    format: ConfigFormat::Toml,
                    stdio_type: false,
                    condition: Condition::Always,
                }],
                skills: vec![
                    folder(dir.join("skills")),
                    SkillTarget {
                        dir: shared.join("skills"),
                        layout: SkillLayout::Folder,
                        condition: Condition::DirExists,
                        gate: Some(shared),
                    },
                ],
            }
        }
        AgentId::Antigravity => {
            let global = paths.gemini_config_dir();
            let cli = paths.antigravity_cli_dir();
            let legacy = paths.antigravity_dir();
            AgentSpec {
                detect: vec![global.clone(), cli, legacy.clone()],
                mcp: vec![
                    json("global", global.join("mcp_config.json"), false, Condition::Always),
                    json(
                        "legacy",
                        legacy.join("mcp_config.json"),
                        false,
                        Condition::ParentExistsOrForced,
                    ),
                ],
                skills: vec![
                    folder(global.join("skills")),
                    SkillTarget {
                        dir: legacy.join("skills"),
                        layout: SkillLayout::Folder,
                        condition: Condition::DirExists,
                        gate: Some(legacy),
                    },
                ],
            }
        }
    }
}

fn mcp_applies(t: &McpTarget, force_all: bool) -> bool {
    match t.condition {
        Condition::Always => true,
        Condition::ParentExistsOrForced => force_all || t.path.parent().is_some_and(Path::is_dir),
        Condition::DirExists => t.path.parent().is_some_and(Path::is_dir),
    }
}

fn skills_apply(t: &SkillTarget, force_all: bool) -> bool {
    match t.condition {
        Condition::Always => true,
        Condition::ParentExistsOrForced => force_all || t.dir.parent().is_some_and(Path::is_dir),
        Condition::DirExists => t.gate.as_deref().unwrap_or(&t.dir).is_dir(),
    }
}

/// Compare two POSIX paths (handling trailing slashes and symlinks via canonicalize).
pub fn same_path(a: &str, b: &Path) -> bool {
    let b_str = b.to_string_lossy();
    let norm = |s: &str| {
        let trimmed = s.trim_end_matches('/');
        if trimmed.is_empty() && s.starts_with('/') {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    };
    norm(a) == norm(&b_str)
        || matches!(
            (fs::canonicalize(a), fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

/// Everything an agent operation needs: where agents live and which `anvil-unix` binary to register.
#[derive(Debug, Clone)]
pub struct AgentContext {
    pub paths: AgentPaths,
    pub layout: AnvilLayout,
    pub exe_path: PathBuf,
    pub sandbox: bool,
    /// Where config files are copied before every change.
    pub backups_dir: PathBuf,
}

impl AgentContext {
    pub fn new(mode: &EnvMode, layout: AnvilLayout, exe_path: PathBuf) -> Result<Self> {
        Ok(Self {
            paths: AgentPaths::from_mode(mode)?,
            backups_dir: layout.backups_dir(),
            layout,
            exe_path,
            sandbox: mode.is_sandbox(),
        })
    }

    pub fn with_paths(paths: AgentPaths, layout: AnvilLayout, exe_path: PathBuf) -> Self {
        Self {
            paths,
            backups_dir: layout.backups_dir(),
            layout,
            exe_path,
            sandbox: true,
        }
    }

    /// Absolute path of the `anvil-unix` binary to register in agent MCP configs.
    pub fn anvil_exe(&self) -> Result<PathBuf> {
        let exe = if self.exe_path.is_absolute() {
            self.exe_path.clone()
        } else {
            std::path::absolute(&self.exe_path).at(&self.exe_path)?
        };
        Ok(exe)
    }

    /// Absolute path of `ANVIL_HOME` (data/backups dir).
    pub fn install_dir(&self) -> Result<PathBuf> {
        let root = self.layout.root();
        if root.is_absolute() {
            Ok(root.to_path_buf())
        } else {
            Ok(std::path::absolute(root).at(root)?)
        }
    }

    pub fn entry(&self) -> Result<McpEntry> {
        let home = self.install_dir()?.display().to_string();
        Ok(McpEntry::new(self.anvil_exe()?.display().to_string()).with_env(ANVIL_HOME_ENV, home))
    }

    pub fn is_detected(&self, id: AgentId) -> bool {
        spec(&self.paths, id).detect.iter().any(|p| p.exists())
    }

    pub fn detected(&self) -> Vec<AgentId> {
        AgentId::ALL.into_iter().filter(|a| self.is_detected(*a)).collect()
    }
}

/// Which agents a command applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Detected,
    All,
    Only(Vec<AgentId>),
}

impl Selection {
    pub fn from_flags(only: Vec<AgentId>, all: bool) -> Self {
        if !only.is_empty() {
            Selection::Only(only)
        } else if all {
            Selection::All
        } else {
            Selection::Detected
        }
    }

    pub fn resolve(&self, ctx: &AgentContext) -> Vec<AgentId> {
        match self {
            Selection::Detected => ctx.detected(),
            Selection::All => AgentId::ALL.to_vec(),
            Selection::Only(ids) => ids.clone(),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Selection::Detected => "detected",
            Selection::All => "all",
            Selection::Only(_) => "only",
        }
    }
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Created,
    Updated,
    Unchanged,
    Removed,
    /// Nothing to do (file or entry not present).
    Absent,
    /// Target not applicable (e.g. Claude Desktop not installed).
    Skipped,
    /// An `anvil` entry of another program (or installation) was left alone.
    Kept,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpFileReport {
    pub label: &'static str,
    pub path: PathBuf,
    pub format: ConfigFormat,
    pub action: Action,
    pub backup: Option<PathBuf>,
    pub error: Option<String>,
}

impl McpFileReport {
    /// This file now registers anvil-unix.
    pub fn is_configured(&self) -> bool {
        matches!(self.action, Action::Created | Action::Updated | Action::Unchanged)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SkillDirReport {
    pub dir: PathBuf,
    pub layout: Option<SkillLayout>,
    pub skipped: bool,
    pub written: Vec<String>,
    pub unchanged: Vec<String>,
    pub removed: Vec<String>,
    /// Same-name skills authored by the user (no anvil marker): never touched.
    pub user_owned: Vec<String>,
    /// Copies of managed skills that had local edits, made before replacing or removing them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub backups: Vec<PathBuf>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentReport {
    pub id: AgentId,
    pub name: &'static str,
    pub detected: bool,
    pub ok: bool,
    pub mcp: Vec<McpFileReport>,
    pub skills: Vec<SkillDirReport>,
    pub errors: Vec<String>,
}

impl AgentReport {
    fn new(ctx: &AgentContext, id: AgentId) -> Self {
        Self {
            id,
            name: id.display_name(),
            detected: ctx.is_detected(id),
            ok: true,
            mcp: Vec::new(),
            skills: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn finish(mut self) -> Self {
        self.errors.extend(self.mcp.iter().filter_map(|m| m.error.clone()));
        self.errors.extend(self.skills.iter().filter_map(|s| s.error.clone()));
        self.ok = self.errors.is_empty();
        self
    }

    /// Whether anything on disk changed.
    pub fn changed(&self) -> bool {
        self.mcp
            .iter()
            .any(|m| matches!(m.action, Action::Created | Action::Updated | Action::Removed))
            || self
                .skills
                .iter()
                .any(|s| !s.written.is_empty() || !s.removed.is_empty())
    }

    /// At least one MCP config now registers anvil.
    pub fn mcp_configured(&self) -> bool {
        self.mcp.iter().any(McpFileReport::is_configured)
    }

    /// Every backup made before changing a file.
    pub fn backups(&self) -> impl Iterator<Item = &Path> {
        let configs = self.mcp.iter().filter_map(|m| m.backup.as_deref());
        configs.chain(self.skills.iter().flat_map(|s| s.backups.iter().map(PathBuf::as_path)))
    }

    pub fn skills_written(&self) -> usize {
        self.skills.iter().map(|s| s.written.len() + s.unchanged.len()).sum()
    }
}

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetupOptions {
    /// Also configure optional targets whose parent directory does not exist (`--all`).
    pub force_all_targets: bool,
    pub skip_skills: bool,
    pub skip_mcp: bool,
    /// Replace an `anvil` MCP entry that belongs to another program.
    pub force: bool,
}

/// Configure one agent: register the MCP server and write the skills. Every
/// target is processed independently; failures are collected in the report.
pub fn setup_agent(ctx: &AgentContext, id: AgentId, opts: SetupOptions) -> AgentReport {
    let spec = spec(&ctx.paths, id);
    let mut report = AgentReport::new(ctx, id);
    if !opts.skip_mcp {
        match ctx.entry() {
            Ok(base) => {
                for target in &spec.mcp {
                    let entry = if target.stdio_type {
                        base.clone().with_stdio_type()
                    } else {
                        base.clone()
                    };
                    report.mcp.push(if mcp_applies(target, opts.force_all_targets) {
                        upsert_mcp(ctx, id, target, &entry, opts.force)
                    } else {
                        mcp_report(target, Action::Skipped)
                    });
                }
            }
            Err(e) => report.errors.push(e.to_string()),
        }
    }
    if !opts.skip_skills {
        for target in &spec.skills {
            report.skills.push(if skills_apply(target, opts.force_all_targets) {
                write_skills(ctx, id, target, embedded())
            } else {
                SkillDirReport {
                    dir: target.dir.clone(),
                    layout: Some(target.layout),
                    skipped: true,
                    ..SkillDirReport::default()
                }
            });
        }
    }
    report.finish()
}

fn mcp_report(target: &McpTarget, action: Action) -> McpFileReport {
    McpFileReport {
        label: target.label,
        path: target.path.clone(),
        format: target.format,
        action,
        backup: None,
        error: None,
    }
}

fn failed(target: &McpTarget, err: AgentError) -> McpFileReport {
    McpFileReport {
        error: Some(err.to_string()),
        ..mcp_report(target, Action::Failed)
    }
}

/// Does this entry start anvil-unix (any copy of it, or the binary being registered)?
fn is_ours(command: &str, exe: Option<&Path>) -> bool {
    config::is_anvil_command(command) || exe.is_some_and(|exe| same_path(command, exe))
}

fn upsert_mcp(ctx: &AgentContext, id: AgentId, target: &McpTarget, entry: &McpEntry, force: bool) -> McpFileReport {
    let run = || -> Result<McpFileReport> {
        let old = read_optional(&target.path)?;
        let existing = match &old {
            Some(text) => config::inspect(target.format, &target.path, text)?,
            None => None,
        };
        let mut base = old.clone();
        if let Some(command) = existing.filter(|c| !is_ours(c, Some(Path::new(&entry.command)))) {
            if !force {
                let error = AgentError::ForeignEntry {
                    path: target.path.clone(),
                    command: if command.is_empty() {
                        "no `command`".into()
                    } else {
                        format!("command '{command}'")
                    },
                };
                return Ok(McpFileReport {
                    error: Some(error.to_string()),
                    ..mcp_report(target, Action::Kept)
                });
            }
            // Start clean: merging would leave the other server's `url`, `args` or `env` behind.
            if let Some(text) = &old {
                base = config::remove(target.format, &target.path, text)?;
            }
        }
        let Some(new) = config::upsert(target.format, &target.path, base.as_deref(), entry)? else {
            return Ok(mcp_report(target, Action::Unchanged));
        };
        let backup = match &old {
            Some(_) => Some(backup(&ctx.backups_dir, id.as_str(), &target.path)?),
            None => None,
        };
        write_atomic_with_mode(&target.path, new.as_bytes(), 0o600)?;
        Ok(McpFileReport {
            backup,
            ..mcp_report(
                target,
                if old.is_some() {
                    Action::Updated
                } else {
                    Action::Created
                },
            )
        })
    };
    run().unwrap_or_else(|e| failed(target, e))
}

fn skill_file(dir: &Path, layout: SkillLayout, name: &str) -> PathBuf {
    match layout {
        SkillLayout::Folder => dir.join(name).join("SKILL.md"),
        SkillLayout::Flat => dir.join(format!("{name}.md")),
    }
}

/// Copy a managed skill that has local edits (or may have) before it is replaced or removed.
fn backup_edited(ctx: &AgentContext, id: AgentId, name: &str, path: &Path, current: &str) -> Result<Option<PathBuf>> {
    if is_pristine(current) {
        return Ok(None);
    }
    backup(&ctx.backups_dir, &format!("{id}-{name}"), path).map(Some)
}

fn write_skills(ctx: &AgentContext, id: AgentId, target: &SkillTarget, skills: &[Skill]) -> SkillDirReport {
    let mut report = SkillDirReport {
        dir: target.dir.clone(),
        layout: Some(target.layout),
        ..SkillDirReport::default()
    };
    for skill in skills {
        let path = skill_file(&target.dir, target.layout, &skill.name);
        let expected = skill.render(target.layout);
        let result = (|| -> Result<()> {
            match read_optional(&path)? {
                Some(current) if current == expected => report.unchanged.push(skill.name.clone()),
                Some(current) if !is_managed(&current) => report.user_owned.push(skill.name.clone()),
                current => {
                    if let Some(current) = current {
                        report
                            .backups
                            .extend(backup_edited(ctx, id, &skill.name, &path, &current)?);
                    }
                    write_atomic(&path, expected.as_bytes())?;
                    report.written.push(skill.name.clone());
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            report.error.get_or_insert_with(|| e.to_string());
        }
    }
    report
}

// ---------------------------------------------------------------------------
// Removal
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoveOptions {
    /// Only remove MCP entries whose `command` is this installation's anvil
    /// (used by `anvil uninstall`); skills are then kept for agents whose
    /// entry belongs to another installation.
    pub only_this_install: bool,
    /// Also remove an `anvil` entry that belongs to another program.
    pub force: bool,
}

/// Remove `mcpServers.anvil` / `mcp_servers.anvil` and anvil's own skills.
pub fn remove_agent(ctx: &AgentContext, id: AgentId, opts: RemoveOptions) -> AgentReport {
    let spec = spec(&ctx.paths, id);
    let mut report = AgentReport::new(ctx, id);
    let exe = ctx.anvil_exe().ok();
    for target in &spec.mcp {
        report.mcp.push(remove_mcp(ctx, id, target, opts, exe.as_deref()));
    }
    // Another installation still needs the skills; another program never did.
    let shared = opts.only_this_install && report.mcp.iter().any(|m| m.action == Action::Kept);
    for target in &spec.skills {
        report.skills.push(if shared {
            SkillDirReport {
                dir: target.dir.clone(),
                layout: Some(target.layout),
                skipped: true,
                ..SkillDirReport::default()
            }
        } else {
            remove_skills(ctx, id, target)
        });
    }
    report.finish()
}

fn remove_mcp(
    ctx: &AgentContext,
    id: AgentId,
    target: &McpTarget,
    opts: RemoveOptions,
    exe: Option<&Path>,
) -> McpFileReport {
    let run = || -> Result<McpFileReport> {
        let Some(old) = read_optional(&target.path)? else {
            return Ok(mcp_report(target, Action::Absent));
        };
        let Some(command) = config::inspect(target.format, &target.path, &old)? else {
            return Ok(mcp_report(target, Action::Absent));
        };
        let removable = if opts.only_this_install {
            exe.is_some_and(|exe| same_path(&command, exe))
        } else {
            opts.force || is_ours(&command, exe)
        };
        if !removable {
            return Ok(mcp_report(target, Action::Kept));
        }
        let Some(new) = config::remove(target.format, &target.path, &old)? else {
            return Ok(mcp_report(target, Action::Absent));
        };
        let backup = backup(&ctx.backups_dir, id.as_str(), &target.path)?;
        write_atomic_with_mode(&target.path, new.as_bytes(), 0o600)?;
        Ok(McpFileReport {
            backup: Some(backup),
            ..mcp_report(target, Action::Removed)
        })
    };
    run().unwrap_or_else(|e| failed(target, e))
}

fn remove_skills(ctx: &AgentContext, id: AgentId, target: &SkillTarget) -> SkillDirReport {
    let mut report = SkillDirReport {
        dir: target.dir.clone(),
        layout: Some(target.layout),
        ..SkillDirReport::default()
    };
    for skill in embedded() {
        let path = skill_file(&target.dir, target.layout, &skill.name);
        let result = (|| -> Result<()> {
            match read_optional(&path)? {
                Some(current) if is_managed(&current) => {
                    report
                        .backups
                        .extend(backup_edited(ctx, id, &skill.name, &path, &current)?);
                    fs::remove_file(&path).at(&path)?;
                    if target.layout == SkillLayout::Folder {
                        if let Some(folder) = path.parent() {
                            remove_dir_if_empty(folder);
                        }
                    }
                    report.removed.push(skill.name.clone());
                }
                Some(_) => report.user_owned.push(skill.name.clone()),
                None => {}
            }
            Ok(())
        })();
        if let Err(e) = result {
            report.error.get_or_insert_with(|| e.to_string());
        }
    }
    report
}

// ---------------------------------------------------------------------------
// Detection / status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct PathState {
    pub path: PathBuf,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpStatus {
    pub label: &'static str,
    pub path: PathBuf,
    pub format: ConfigFormat,
    pub exists: bool,
    /// An `anvil` entry is present.
    pub configured: bool,
    pub command: Option<String>,
    /// The entry points to this installation's `bin/anvil`.
    pub points_to_this_install: bool,
    /// The configured command exists on disk.
    pub command_exists: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillsStatus {
    pub dir: PathBuf,
    pub layout: SkillLayout,
    pub applicable: bool,
    /// Managed skills whose content is up to date.
    pub synced: usize,
    pub total: usize,
    /// Managed skills present but out of date.
    pub outdated: Vec<String>,
    pub missing: Vec<String>,
    pub user_owned: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentStatus {
    pub id: AgentId,
    pub name: &'static str,
    pub detected: bool,
    pub detection: Vec<PathState>,
    /// Every applicable MCP config registers this installation.
    pub configured: bool,
    pub mcp: Vec<McpStatus>,
    pub skills: Vec<SkillsStatus>,
}

impl AgentStatus {
    pub fn skills_synced(&self) -> usize {
        self.skills.iter().filter(|s| s.applicable).map(|s| s.synced).sum()
    }

    /// Problems worth a warning (broken or foreign MCP entries, unreadable files).
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for m in &self.mcp {
            if let Some(e) = &m.error {
                out.push(format!("{}: {e}", self.id));
            } else if m.configured && !is_ours(m.command.as_deref().unwrap_or(""), None) && !m.points_to_this_install {
                out.push(format!(
                    "{}: the `anvil` MCP entry in {} is another program ('{}'); `anvil-unix agents setup --force` replaces it",
                    self.id,
                    m.path.display(),
                    m.command.as_deref().unwrap_or("")
                ));
            } else if m.configured && !m.command_exists {
                out.push(format!(
                    "{}: MCP entry in {} points to a missing executable '{}' (run `anvil-unix agents setup`)",
                    self.id,
                    m.path.display(),
                    m.command.as_deref().unwrap_or("")
                ));
            } else if m.configured && !m.points_to_this_install {
                out.push(format!(
                    "{}: MCP entry in {} points to another anvil installation ('{}')",
                    self.id,
                    m.path.display(),
                    m.command.as_deref().unwrap_or("")
                ));
            }
        }
        out
    }
}

pub fn detect_agent(ctx: &AgentContext, id: AgentId) -> AgentStatus {
    let spec = spec(&ctx.paths, id);
    let exe = ctx.anvil_exe().ok();
    let mcp: Vec<McpStatus> = spec.mcp.iter().map(|t| mcp_status(t, exe.as_deref())).collect();
    let applicable: Vec<&McpStatus> = spec
        .mcp
        .iter()
        .zip(&mcp)
        .filter(|(t, s)| mcp_applies(t, false) || s.exists)
        .map(|(_, s)| s)
        .collect();
    let configured = !applicable.is_empty() && applicable.iter().all(|s| s.points_to_this_install);
    AgentStatus {
        id,
        name: id.display_name(),
        detected: ctx.is_detected(id),
        detection: spec
            .detect
            .iter()
            .map(|p| PathState {
                path: p.clone(),
                exists: p.exists(),
            })
            .collect(),
        configured,
        mcp,
        skills: spec.skills.iter().map(skills_status).collect(),
    }
}

pub fn detect_all(ctx: &AgentContext) -> Vec<AgentStatus> {
    AgentId::ALL.into_iter().map(|id| detect_agent(ctx, id)).collect()
}

fn mcp_status(target: &McpTarget, exe: Option<&Path>) -> McpStatus {
    let mut status = McpStatus {
        label: target.label,
        path: target.path.clone(),
        format: target.format,
        exists: target.path.is_file(),
        configured: false,
        command: None,
        points_to_this_install: false,
        command_exists: false,
        error: None,
    };
    let inspected = read_optional(&target.path).and_then(|text| match text {
        Some(text) => config::inspect(target.format, &target.path, &text),
        None => Ok(None),
    });
    match inspected {
        Ok(Some(cmd)) => {
            status.configured = true;
            status.command_exists = !cmd.is_empty() && Path::new(&cmd).is_file();
            status.points_to_this_install = exe.is_some_and(|exe| same_path(&cmd, exe));
            status.command = Some(cmd);
        }
        Ok(None) => {}
        Err(e) => status.error = Some(e.to_string()),
    }
    status
}

fn skills_status(target: &SkillTarget) -> SkillsStatus {
    let mut status = SkillsStatus {
        dir: target.dir.clone(),
        layout: target.layout,
        applicable: skills_apply(target, false),
        synced: 0,
        total: embedded().len(),
        outdated: Vec::new(),
        missing: Vec::new(),
        user_owned: Vec::new(),
    };
    for skill in embedded() {
        let path = skill_file(&target.dir, target.layout, &skill.name);
        match read_optional(&path).ok().flatten() {
            Some(c) if c == skill.render(target.layout) => status.synced += 1,
            Some(c) if is_managed(&c) => status.outdated.push(skill.name.clone()),
            Some(_) => status.user_owned.push(skill.name.clone()),
            None => status.missing.push(skill.name.clone()),
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_ids_parse() {
        assert_eq!(
            parse_agent_list(&["claude, codex", "claude", "", "SiliconFlower"]).unwrap(),
            vec![AgentId::Claude, AgentId::Codex, AgentId::SiliconFlower]
        );
        assert!(matches!(
            parse_agent_list(&["cursor"]),
            Err(AgentError::UnknownAgent(_))
        ));
        assert_eq!(
            AgentId::ALL.map(|a| a.to_string()),
            ["siliconflower", "claude", "codex", "antigravity"]
        );
    }

    #[test]
    fn selection_from_flags() {
        assert_eq!(Selection::from_flags(vec![], false), Selection::Detected);
        assert_eq!(Selection::from_flags(vec![], true), Selection::All);
        assert_eq!(
            Selection::from_flags(vec![AgentId::Codex], true),
            Selection::Only(vec![AgentId::Codex])
        );
    }

    #[test]
    fn path_comparison() {
        assert!(same_path("/a/b/", Path::new("/a/b")));
        assert!(!same_path("/a/b", Path::new("/a/c")));
        assert!(!same_path("/a/B", Path::new("/a/b")));
    }

    #[test]
    fn end_to_end_setup_detect_and_remove_in_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let sb = tmp.path().join("sandbox");
        let exe = tmp.path().join("anvil-unix");
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        let mode = EnvMode::Sandbox(sb.clone());
        let layout = AnvilLayout::for_env_mode(&mode).unwrap();
        let ctx = AgentContext::new(&mode, layout.clone(), exe.clone()).unwrap();

        // Pre-seed Antigravity & Claude configs and a user-owned skill.
        let ag_cfg = ctx.paths.gemini_config_dir().join("mcp_config.json");
        fs::create_dir_all(ag_cfg.parent().unwrap()).unwrap();
        fs::write(&ag_cfg, r#"{"mcpServers":{"other":{"command":"echo"}}}"#).unwrap();
        let user_skill = ctx.paths.gemini_config_dir().join("skills/rust-systems/SKILL.md");
        fs::create_dir_all(user_skill.parent().unwrap()).unwrap();
        fs::write(&user_skill, "# My custom rust skill\n").unwrap();

        let rep = setup_agent(&ctx, AgentId::Antigravity, SetupOptions::default());
        assert!(rep.ok, "{rep:?}");
        assert!(rep.mcp_configured());
        assert!(rep.mcp[0].backup.as_ref().unwrap().starts_with(&sb));
        assert_eq!(rep.skills[0].user_owned, vec!["rust-systems".to_string()]);
        assert_eq!(rep.skills[0].written.len(), embedded().len() - 1);

        // Idempotent second run changes nothing.
        let rep2 = setup_agent(&ctx, AgentId::Antigravity, SetupOptions::default());
        assert!(rep2.ok);
        assert!(!rep2.changed());

        // Detection sees configured == true and preserves user skill.
        let status = detect_agent(&ctx, AgentId::Antigravity);
        assert!(status.detected);
        assert!(status.configured);
        assert!(status.problems().is_empty(), "{:?}", status.problems());
        assert_eq!(fs::read_to_string(&user_skill).unwrap(), "# My custom rust skill\n");

        // Removal cleans only anvil's entry and managed skills, leaving `other` and user skill intact.
        let rem = remove_agent(
            &ctx,
            AgentId::Antigravity,
            RemoveOptions {
                only_this_install: true,
                ..RemoveOptions::default()
            },
        );
        assert!(rem.ok, "{rem:?}");
        assert_eq!(rem.mcp[0].action, Action::Removed);
        let after = fs::read_to_string(&ag_cfg).unwrap();
        assert!(after.contains("\"other\"") && !after.contains("\"anvil\""), "{after}");
        assert_eq!(fs::read_to_string(&user_skill).unwrap(), "# My custom rust skill\n");

        // Corrupt JSON config is never modified and reports an error.
        let claude_cfg = ctx.paths.claude_cli_config();
        fs::write(&claude_cfg, "{corrupt json").unwrap();
        let bad = setup_agent(&ctx, AgentId::Claude, SetupOptions::default());
        assert!(!bad.ok);
        assert!(!bad.errors.is_empty());
        assert_eq!(fs::read_to_string(&claude_cfg).unwrap(), "{corrupt json");
    }

    fn sandbox(tmp: &tempfile::TempDir) -> AgentContext {
        let mode = EnvMode::Sandbox(tmp.path().join("home"));
        let layout = AnvilLayout::for_env_mode(&mode).unwrap();
        AgentContext::new(&mode, layout, tmp.path().join("anvil-unix")).unwrap()
    }

    #[test]
    fn another_programs_anvil_entry_is_only_replaced_with_force() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = sandbox(&tmp);
        let json = ctx.paths.claude_cli_config();
        let toml = ctx.paths.codex_dir().join("config.toml");
        let cases = [
            (
                AgentId::Claude,
                &json,
                r#"{"mcpServers":{"anvil":{"command":"npx","args":["other"],"env":{"K":"1"},"url":"http://x"}}}"#,
            ),
            (
                AgentId::Codex,
                &toml,
                "[mcp_servers.anvil]\nurl = \"http://x\"\n\n[mcp_servers.b]\ncommand = \"b\"\n",
            ),
        ];
        for (id, path, text) in cases {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();

            let kept = setup_agent(&ctx, id, SetupOptions::default());
            assert!(!kept.ok && !kept.mcp_configured(), "{kept:?}");
            assert_eq!(kept.mcp[0].action, Action::Kept);
            assert!(kept.errors[0].contains("--force"), "{:?}", kept.errors);
            assert!(detect_agent(&ctx, id).problems()[0].contains("another program"));
            let removed = remove_agent(&ctx, id, RemoveOptions::default());
            assert_eq!(removed.mcp[0].action, Action::Kept);
            assert!(!removed.skills[0].removed.is_empty(), "our own skills still go");
            assert_eq!(fs::read_to_string(path).unwrap(), text, "untouched");

            let force = SetupOptions {
                force: true,
                ..SetupOptions::default()
            };
            let forced = setup_agent(&ctx, id, force);
            assert!(forced.ok, "{forced:?}");
            assert_eq!(
                fs::read_to_string(forced.mcp[0].backup.as_ref().unwrap()).unwrap(),
                text
            );
            let now = fs::read_to_string(path).unwrap();
            assert!(
                !now.contains("http://x") && !now.contains("npx"),
                "nothing left over: {now}"
            );
            assert!(detect_agent(&ctx, id).configured);
            assert_eq!(
                remove_agent(&ctx, id, RemoveOptions::default()).mcp[0].action,
                Action::Removed
            );
        }
    }

    #[test]
    fn an_entry_of_another_anvil_unix_copy_is_still_updated() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = sandbox(&tmp);
        let path = ctx.paths.claude_cli_config();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"mcpServers":{"anvil":{"command":"/old/anvil-unix-linux-x86_64","args":["mcp"]}}}"#,
        )
        .unwrap();
        let rep = setup_agent(&ctx, AgentId::Claude, SetupOptions::default());
        assert!(rep.ok, "{rep:?}");
        assert_eq!(rep.mcp[0].action, Action::Updated);
    }

    #[test]
    fn edited_managed_skills_are_backed_up_before_being_replaced_or_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = sandbox(&tmp);
        assert!(setup_agent(&ctx, AgentId::Claude, SetupOptions::default()).ok);
        let skill = ctx.paths.claude_dir().join("skills/c-modern/SKILL.md");
        let edited = format!("{}MY NOTE\n", fs::read_to_string(&skill).unwrap());

        fs::write(&skill, &edited).unwrap();
        let rep = setup_agent(&ctx, AgentId::Claude, SetupOptions::default());
        assert_eq!(rep.skills[0].written, ["c-modern"]);
        assert_eq!(rep.skills[0].backups.len(), 1, "{rep:?}");
        assert_eq!(fs::read_to_string(&rep.skills[0].backups[0]).unwrap(), edited);
        assert!(!fs::read_to_string(&skill).unwrap().contains("MY NOTE"));

        fs::write(&skill, &edited).unwrap();
        let removed = remove_agent(&ctx, AgentId::Claude, RemoveOptions::default());
        assert_eq!(removed.skills[0].removed.len(), embedded().len());
        assert_eq!(removed.skills[0].backups.len(), 1, "only the edited one: {removed:?}");
    }
}
