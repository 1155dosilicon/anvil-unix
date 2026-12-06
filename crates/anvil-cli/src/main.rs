//! `anvil-unix`: lean Unix/Linux CLI & MCP server for AI coding agents.

use std::io::{self, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;

use anvil_agents::{
    detect_all, embedded, embedded_skill, generic_snippet, parse_agent_list, remove_agent, setup_agent, AgentContext,
    ConfigFormat, RemoveOptions, Selection, SetupOptions,
};
use anvil_core::doctor::{run_system_doctor, SmokeStatus};
use anvil_core::{AnvilLayout, EnvMode};
use anvil_mcp::{serve_stdio, ToolRegistry};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

#[derive(Parser)]
#[command(
    name = "anvil-unix",
    version,
    about = "Native Unix/Linux MCP server, LSP bridge, system doctor and agent setup for AI coding agents"
)]
struct Cli {
    /// Emit machine-readable JSON on stdout.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the unified MCP stdio server (JSON-RPC 2.0).
    Mcp {
        /// Default workspace directory (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Inspect system compilers/tools, agents, and optionally run compile+run smoke tests.
    Doctor {
        /// Compile and execute C, C++, Rust, Rust+C, and NASM smoke tests.
        #[arg(long)]
        smoke_test: bool,
    },
    /// Detect, configure, or clean up AI coding agents (Antigravity, Claude, Codex, SiliconFlower).
    Agents {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// List, read, or sync embedded engineering skills.
    Skills {
        #[command(subcommand)]
        action: SkillAction,
    },
}

#[derive(Subcommand)]
enum AgentAction {
    /// Detect installed agents and check their MCP / skill configuration.
    Detect,
    /// Configure `anvil-unix mcp` and sync skills into detected (or selected) agents.
    Setup {
        /// Configure specific agent(s) (comma-separated: antigravity,claude,codex,siliconflower).
        #[arg(long)]
        only: Vec<String>,
        /// Configure all supported agents even if not yet detected.
        #[arg(long)]
        all: bool,
        /// Non-interactive flag (accepted for parity with scripts/agents).
        #[arg(long)]
        yes: bool,
        /// Override the binary path written to agent configs (defaults to current executable).
        #[arg(long)]
        exe: Option<PathBuf>,
    },
    /// Remove only `anvil` MCP entries and managed skills from agents.
    Remove {
        #[arg(long)]
        only: Vec<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Print an MCP client configuration snippet for any other client.
    PrintConfig {
        #[arg(long, value_enum, default_value_t = FormatArg::Json)]
        format: FormatArg,
        #[arg(long)]
        exe: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum FormatArg {
    Json,
    Toml,
}

#[derive(Subcommand)]
enum SkillAction {
    /// List embedded skills.
    List,
    /// Print the full Markdown content of one skill.
    Read { name: String },
    /// Refresh managed skills across detected (or selected) agents.
    Sync {
        #[arg(long)]
        only: Vec<String>,
        #[arg(long)]
        all: bool,
    },
}

fn current_exe_resolved(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(std::path::absolute(&p).unwrap_or(p));
    }
    let exe = std::env::current_exe().context("cannot determine current executable path")?;
    Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_out = cli.json;
    match run(cli) {
        Ok(ok) => {
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            if json_out {
                println!("{}", json!({ "ok": false, "error": format!("{e:#}") }));
            } else {
                eprintln!("error: {e:#}");
            }
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> Result<bool> {
    let env_mode = EnvMode::from_process_env();
    let layout = AnvilLayout::default_user()?;
    let exe = current_exe_resolved(None)?;

    match cli.command {
        Commands::Mcp { workspace } => {
            let ws = match workspace {
                Some(w) => std::path::absolute(&w).unwrap_or(w),
                None => std::env::current_dir().context("cannot determine current directory")?,
            };
            let registry = ToolRegistry::new(layout, exe, ws, env_mode);
            let mut reader = BufReader::new(io::stdin());
            let mut writer = io::stdout();
            let res = serve_stdio(&mut reader, &mut writer, &registry);
            registry.shutdown();
            res.context("MCP stdio transport error")?;
            Ok(true)
        }

        Commands::Doctor { smoke_test } => {
            let sys = run_system_doctor(smoke_test);
            let actx = AgentContext::new(&env_mode, layout, exe)?;
            let agents = detect_all(&actx);
            let detected: Vec<String> = agents.iter().filter(|a| a.detected).map(|a| a.id.to_string()).collect();
            let configured: Vec<String> = agents
                .iter()
                .filter(|a| a.configured)
                .map(|a| a.id.to_string())
                .collect();
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": sys.ok,
                        "anvil_version": anvil_core::ANVIL_VERSION,
                        "platform": sys.platform,
                        "tools": sys.tools,
                        "missing_required": sys.missing_required,
                        "missing_optional": sys.missing_optional,
                        "smoke_tests": sys.smoke_tests,
                        "agents": {
                            "detected": detected,
                            "configured": configured,
                            "details": agents,
                        },
                    }))?
                );
            } else {
                println!(
                    "anvil-unix {} ({}) — {}",
                    anvil_core::ANVIL_VERSION,
                    sys.platform,
                    if sys.ok { "OK" } else { "ISSUES FOUND" }
                );
                println!("\nTools:");
                for t in &sys.tools {
                    let mark = if t.found {
                        "OK"
                    } else if t.required {
                        "MISSING (required)"
                    } else {
                        "missing (optional)"
                    };
                    let ver = t.version.as_deref().unwrap_or("");
                    println!("  [{mark:<18}] {:<14} {ver}", t.name);
                }
                if !sys.smoke_tests.is_empty() {
                    println!("\nSmoke tests:");
                    for s in &sys.smoke_tests {
                        let mark = match s.status {
                            SmokeStatus::Passed => "PASS",
                            SmokeStatus::Failed => "FAIL",
                            SmokeStatus::Skipped => "SKIP",
                        };
                        println!("  [{mark}] {:<16} ({} ms) {}", s.name, s.elapsed_ms, s.detail);
                    }
                }
                println!("\nAgents: detected={detected:?}, configured={configured:?}");
            }
            Ok(sys.ok)
        }

        Commands::Agents { action } => match action {
            AgentAction::Detect => {
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let agents = detect_all(&actx);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&agents)?);
                } else {
                    for a in &agents {
                        println!(
                            "{:<14} detected={:<5} configured={:<5}",
                            a.id, a.detected, a.configured
                        );
                    }
                }
                Ok(true)
            }
            AgentAction::Setup {
                only,
                all,
                yes: _,
                exe: exe_override,
            } => {
                let exe = current_exe_resolved(exe_override)?;
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let selection = Selection::from_flags(parse_agent_list(&only)?, all);
                let opts = SetupOptions {
                    force_all_targets: all,
                    skip_skills: false,
                    skip_mcp: false,
                };
                let reports: Vec<_> = selection
                    .resolve(&actx)
                    .into_iter()
                    .map(|id| setup_agent(&actx, id, opts))
                    .collect();
                let all_ok = reports.iter().all(|r| r.ok);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                } else {
                    println!("Configured {} agent(s):", reports.len());
                    for r in &reports {
                        println!("  - {}: {} MCP file(s), {} skill dir(s)", r.id, r.mcp.len(), r.skills.len());
                    }
                }
                Ok(all_ok)
            }
            AgentAction::Remove { only, all, yes: _ } => {
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let selection = Selection::from_flags(parse_agent_list(&only)?, all);
                let reports: Vec<_> = selection
                    .resolve(&actx)
                    .into_iter()
                    .map(|id| remove_agent(&actx, id, RemoveOptions::default()))
                    .collect();
                let all_ok = reports.iter().all(|r| r.ok);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                } else {
                    println!("Cleaned {} agent(s).", reports.len());
                }
                Ok(all_ok)
            }
            AgentAction::PrintConfig {
                format,
                exe: exe_override,
            } => {
                let exe = current_exe_resolved(exe_override)?;
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let entry = actx.entry()?;
                let fmt = match format {
                    FormatArg::Json => ConfigFormat::Json,
                    FormatArg::Toml => ConfigFormat::Toml,
                };
                println!("{}", generic_snippet(fmt, &entry));
                Ok(true)
            }
        },

        Commands::Skills { action } => match action {
            SkillAction::List => {
                let list = embedded();
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(list)?);
                } else {
                    for s in list {
                        println!("{:<20} — {}", s.name, s.description);
                    }
                }
                Ok(true)
            }
            SkillAction::Read { name } => {
                let Some(skill) = embedded_skill(&name) else {
                    bail!("unknown skill '{name}'");
                };
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "name": skill.name,
                            "title": skill.title,
                            "description": skill.description,
                            "content": skill.body,
                        }))?
                    );
                } else {
                    println!("{}", skill.canonical());
                }
                Ok(true)
            }
            SkillAction::Sync { only, all } => {
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let selection = Selection::from_flags(parse_agent_list(&only)?, all);
                let opts = SetupOptions {
                    force_all_targets: all,
                    skip_skills: false,
                    skip_mcp: true,
                };
                let reports: Vec<_> = selection
                    .resolve(&actx)
                    .into_iter()
                    .map(|id| setup_agent(&actx, id, opts))
                    .collect();
                let all_ok = reports.iter().all(|r| r.ok);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                } else {
                    println!("Synced skills for {} agent(s).", reports.len());
                }
                Ok(all_ok)
            }
        },
    }
}
