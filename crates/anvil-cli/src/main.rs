//! `anvil-unix`: lean Unix/Linux CLI & MCP server for AI coding agents.

use std::io::{self, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anvil_agents::{
    detect_all, embedded, embedded_skill, generic_snippet, parse_agent_list, remove_agent, setup_agent, Action,
    AgentContext, AgentReport, ConfigFormat, RemoveOptions, Selection, SetupOptions,
};
use anvil_core::doctor::{run_system_doctor, SmokeStatus};
use anvil_core::process::cancel_active_calls;
use anvil_core::{AnvilLayout, EnvMode};
use anvil_mcp::{serve_stdio, ToolRegistry};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

/// Write end of the POSIX self-pipe used by the termination signal handler.
static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
static SIGNAL_SEEN: AtomicBool = AtomicBool::new(false);
/// How long running calls may take to clean up after a termination signal. MCP clients send
/// SIGKILL a few seconds after SIGTERM.
const SIGNAL_CLEANUP: Duration = Duration::from_secs(2);

extern "C" fn handle_termination_signal(sig: libc::c_int) {
    if SIGNAL_SEEN.swap(true, Ordering::Relaxed) {
        // Asked twice: leave now. Supervisors still kill what the running calls started.
        // SAFETY: `_exit(2)` is async-signal-safe.
        unsafe { libc::_exit(128 + sig) };
    }
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = (sig & 0xff) as u8;
        // SAFETY: `write(2)` is async-signal-safe per POSIX `signal-safety(7)`.
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
        }
    }
}

/// Install a POSIX self-pipe watcher for `SIGTERM`/`SIGINT`/`SIGHUP` that cancels the running
/// calls (killing what they started and removing their temporary files) and shuts down the
/// language servers before exiting.
fn install_mcp_signal_guard(registry: Arc<ToolRegistry>) {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        // SAFETY: setting `FD_CLOEXEC` prevents child compilers/LSPs from inheriting the pipe.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    SIGNAL_PIPE_WR.store(fds[1], Ordering::Release);

    // SAFETY: `handle_termination_signal` only touches an atomic and calls async-signal-safe `write`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_termination_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            // Started with `nohup`: stay deaf to it.
            let mut old: libc::sigaction = std::mem::zeroed();
            if sig == libc::SIGHUP
                && libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let _ = libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }

    let read_fd = fds[0];
    let _ = std::thread::Builder::new()
        .name("anvil-signal-guard".into())
        .spawn(move || {
            let mut sig_byte = 0u8;
            loop {
                // SAFETY: `read_fd` is owned exclusively by this thread.
                let n = unsafe { libc::read(read_fd, (&mut sig_byte as *mut u8).cast::<libc::c_void>(), 1) };
                if n > 0 {
                    cancel_active_calls(SIGNAL_CLEANUP);
                    registry.shutdown();
                    std::process::exit(128 + i32::from(sig_byte));
                }
                if n == 0 {
                    break;
                }
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
            // SAFETY: closing our owned read end when finished.
            unsafe {
                let _ = libc::close(read_fd);
            }
        });
}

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
        /// Replace an `anvil` MCP entry that belongs to another program.
        #[arg(long)]
        force: bool,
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
        /// Also remove an `anvil` MCP entry that belongs to another program.
        #[arg(long)]
        force: bool,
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

fn print_backups(report: &AgentReport) {
    for path in report.backups() {
        println!("    backup: {}", path.display());
    }
}

/// A client may start us with SIGCHLD ignored. That is inherited, and the kernel then discards the
/// exit status of every child.
fn restore_child_status() {
    // SAFETY: restores a default disposition, before any thread or child exists.
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
}

fn main() -> ExitCode {
    restore_child_status();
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
    let layout = AnvilLayout::for_env_mode(&env_mode)?;
    let exe = current_exe_resolved(None)?;

    match cli.command {
        Commands::Mcp { workspace } => {
            let ws = match workspace {
                Some(w) => std::path::absolute(&w).unwrap_or(w),
                None => std::env::current_dir().context("cannot determine current directory")?,
            };
            let registry = Arc::new(ToolRegistry::new(layout, exe, ws, env_mode));
            install_mcp_signal_guard(Arc::clone(&registry));
            let mut reader = BufReader::new(io::stdin());
            let mut writer = io::stdout();
            let res = serve_stdio(&mut reader, &mut writer, &registry);
            registry.shutdown();
            if SIGNAL_SEEN.load(Ordering::Relaxed) {
                // The signal also ended the calls; its thread is about to exit with the right status.
                std::thread::sleep(SIGNAL_CLEANUP);
            }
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
                    let (mark, detail) = if t.found {
                        ("OK", t.version.as_deref().unwrap_or(""))
                    } else if let Some(err) = t.error.as_deref() {
                        ("BROKEN", err)
                    } else if t.required {
                        ("MISSING (required)", "")
                    } else {
                        ("missing (optional)", "")
                    };
                    println!("  [{mark:<18}] {:<14} {detail}", t.name);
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
                for a in &agents {
                    for p in a.problems() {
                        eprintln!("  warning: {p}");
                    }
                }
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
                        println!("{:<14} detected={:<5} configured={:<5}", a.id, a.detected, a.configured);
                        for p in a.problems() {
                            eprintln!("  warning: {p}");
                        }
                    }
                }
                Ok(true)
            }
            AgentAction::Setup {
                only,
                all,
                yes: _,
                force,
                exe: exe_override,
            } => {
                let exe = current_exe_resolved(exe_override)?;
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let selection = Selection::from_flags(parse_agent_list(&only)?, all);
                let opts = SetupOptions {
                    force_all_targets: all,
                    skip_skills: false,
                    skip_mcp: false,
                    force,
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
                    if reports.is_empty() {
                        println!(
                            "No supported agents detected (pass `--all` or `--only <agent>` to configure anyway)."
                        );
                    } else {
                        println!("Configured {} agent(s):", reports.len());
                        for r in &reports {
                            let status = if r.ok { "ok" } else { "FAILED" };
                            println!(
                                "  - {} [{}]: {} MCP file(s), {} skill dir(s)",
                                r.id,
                                status,
                                r.mcp.iter().filter(|m| m.is_configured()).count(),
                                r.skills.iter().filter(|s| !s.skipped && s.error.is_none()).count()
                            );
                            print_backups(r);
                            for err in &r.errors {
                                eprintln!("    error ({}): {err}", r.id);
                            }
                        }
                    }
                }
                Ok(all_ok)
            }
            AgentAction::Remove {
                only,
                all,
                yes: _,
                force,
            } => {
                let actx = AgentContext::new(&env_mode, layout, exe)?;
                let selection = Selection::from_flags(parse_agent_list(&only)?, all);
                let reports: Vec<_> = selection
                    .resolve(&actx)
                    .into_iter()
                    .map(|id| {
                        let opts = RemoveOptions {
                            only_this_install: false,
                            force,
                        };
                        remove_agent(&actx, id, opts)
                    })
                    .collect();
                let all_ok = reports.iter().all(|r| r.ok);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                } else {
                    println!("Cleaned {} agent(s).", reports.len());
                    for r in &reports {
                        for m in r.mcp.iter().filter(|m| m.action == Action::Kept) {
                            println!(
                                "  kept: the `anvil` MCP entry in {} is another program (--force removes it)",
                                m.path.display()
                            );
                        }
                        print_backups(r);
                        for err in &r.errors {
                            eprintln!("  error ({}): {err}", r.id);
                        }
                    }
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
                    force: false,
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
                    for r in &reports {
                        print_backups(r);
                        for err in &r.errors {
                            eprintln!("  error ({}): {err}", r.id);
                        }
                    }
                }
                Ok(all_ok)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_subcommands() {
        assert!(Cli::try_parse_from(["anvil-unix", "doctor", "--smoke-test", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["anvil-unix", "mcp", "--workspace", "/tmp"]).is_ok());
        assert!(Cli::try_parse_from(["anvil-unix", "agents", "setup", "--only", "claude", "--yes"]).is_ok());
        assert!(Cli::try_parse_from(["anvil-unix", "skills", "sync", "--json"]).is_ok());
    }

    #[test]
    fn sandbox_layout_never_escapes_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let mode = EnvMode::Sandbox(tmp.path().to_path_buf());
        let layout = AnvilLayout::for_env_mode(&mode).unwrap();
        assert!(layout.root().starts_with(tmp.path()));
        let actx = AgentContext::new(&mode, layout, tmp.path().join("anvil-unix")).unwrap();
        let entry = actx.entry().unwrap();
        let anvil_home = entry.env.get("ANVIL_HOME").unwrap();
        assert!(
            PathBuf::from(anvil_home).starts_with(tmp.path()),
            "ANVIL_HOME leaked outside sandbox: {anvil_home}"
        );
    }
}
