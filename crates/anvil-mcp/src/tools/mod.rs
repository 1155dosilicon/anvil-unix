//! MCP tool catalogue and execution dispatcher.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anvil_agents::{detect_all, skills as agent_skills, AgentContext};
use anvil_core::doctor::run_system_doctor_cancellable;
use anvil_core::{AnvilLayout, EnvMode};
use anvil_lsp::{
    attach_location_snippets, clean_posix_path, resolve_symbol_column, untrusted_mode, CallDirection,
    CallHierarchyEntry, LanguageKind, LocationItem, LspPool, SymbolItem,
};
use serde_json::{json, Value};

use crate::toolchain::{
    configured_cmake_build_type, run_cargo, run_cc_build, run_cc_lint_format, run_cc_test, run_debug, run_program,
    CallContext, CargoRequest, CcBuildRequest, CcLintFormatRequest, CcTestRequest, DebugRequest, ProgramRequest,
};

mod args;
mod limit;
mod lsp;
mod schema;
#[cfg(test)]
mod tests;
mod validate;

use args::*;
use limit::cap_payload;
#[cfg(test)]
use lsp::*;
use validate::normalize_args;

/// Default location results kept for `lsp_references` and `lsp_implementation`.
const DEFAULT_REFS_LIMIT: usize = 50;
/// Default workspace symbol search results kept (ranked best first).
const DEFAULT_WORKSPACE_SYMBOLS_LIMIT: usize = 50;
/// Default document symbol results kept.
const DEFAULT_DOC_SYMBOLS_LIMIT: usize = 50;
/// Hard ceiling for user-supplied `limit` parameters on list-returning LSP tools.
const MAX_LIST_LIMIT: usize = 200;
/// Maximum characters kept for a single symbol's `detail` signature in document symbols.
const MAX_SYMBOL_DETAIL_CHARS: usize = 100;
/// Default byte cap on `rust-analyzer/expandMacro` output (full output with `verbose: true`).
const MAX_MACRO_EXPANSION_BYTES: usize = 16_000;

/// How a call may be ordered against the others in flight (see `protocol`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallClass {
    /// Depends on nothing in the workspace: guides and the doctor.
    Independent,
    /// Reads sources or language server state.
    Read,
    /// Builds or runs something. It does not edit sources itself, but the code it runs might.
    Execute,
    /// Edits sources.
    Write,
}

pub struct ToolCallOutcome {
    pub payload: Value,
    pub is_error: bool,
}

impl ToolCallOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            payload,
            is_error: false,
        }
    }

    pub(crate) fn err(message: impl Into<String>) -> Self {
        Self {
            payload: json!({ "ok": false, "error": message.into() }),
            is_error: true,
        }
    }

    fn report<T: serde::Serialize>(ok: bool, report: &T) -> Self {
        Self {
            is_error: !ok,
            payload: serde_json::to_value(report).expect("report serializes"),
        }
    }
}

/// Holds Anvil Unix layout, workspace default, and the live LSP pool shared across MCP calls.
pub struct ToolRegistry {
    layout: AnvilLayout,
    exe_path: PathBuf,
    default_workspace: PathBuf,
    env_mode: EnvMode,
    lsp: LspPool,
    /// Bumped whenever language servers are restarted because the build changed.
    lsp_restarts: AtomicU64,
}

impl ToolRegistry {
    pub fn new(layout: AnvilLayout, exe_path: PathBuf, default_workspace: PathBuf, env_mode: EnvMode) -> Self {
        let lsp = LspPool::new(Some(default_workspace.clone()));
        Self {
            layout,
            exe_path,
            default_workspace,
            env_mode,
            lsp,
            lsp_restarts: AtomicU64::new(0),
        }
    }

    pub fn shutdown(&self) {
        self.lsp.shutdown_all();
    }

    /// Evict language servers idle past the pool's timeout. Called periodically
    /// by the stdio loop so idle servers exit even when no new LSP request
    /// arrives (the pool's own eviction only runs on the next request).
    pub fn evict_idle_lsp(&self) {
        self.lsp.evict_stale();
    }

    /// How the MCP transport may schedule this call.
    pub fn call_class(&self, name: &str, args: &Value) -> CallClass {
        let normalized = normalize_args(name, args);
        // Invalid arguments fail before doing anything, but classify them conservatively.
        let args = normalized.as_ref().unwrap_or(args);
        let write_if = |edits: bool, otherwise: CallClass| if edits { CallClass::Write } else { otherwise };
        match name {
            "lsp_diagnostics"
            | "lsp_hover"
            | "lsp_definition"
            | "lsp_implementation"
            | "lsp_type_definition"
            | "lsp_references"
            | "lsp_symbols"
            | "lsp_call_hierarchy" => CallClass::Read,
            "lsp_rename" => write_if(bool_arg(args, "apply") != Some(false), CallClass::Read),
            "lsp_code_actions" => {
                let applies = ["action_index", "apply", "title"]
                    .iter()
                    .any(|k| args.get(*k).is_some_and(|v| !v.is_null()));
                write_if(applies, CallClass::Read)
            }
            "cc_lint_format" => write_if(str_arg(args, "mode") == Some("fix"), CallClass::Execute),
            "rust_cargo" => {
                let fixes = args["extra_args"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "--fix"));
                write_if(fixes || str_arg(args, "action") == Some("fmt"), CallClass::Execute)
            }
            "cc_build" | "cc_test" | "run_program" | "debug_run" => CallClass::Execute,
            // `anvil_doctor`, `skill_*` and unknown names.
            _ => CallClass::Independent,
        }
    }

    /// True when this call only reads.
    pub fn is_concurrent_read_only(&self, name: &str, args: &Value) -> bool {
        matches!(self.call_class(name, args), CallClass::Independent | CallClass::Read)
    }

    /// Restart the C/C++ language server after the build configuration changed.
    fn refresh_clangd(&self, workspace: &Path) {
        self.lsp_restarts.fetch_add(1, Ordering::SeqCst);
        self.lsp.invalidate(LanguageKind::Cpp, workspace);
    }

    /// Execute a tool without cancellation or progress reporting.
    pub fn call_tool(&self, name: &str, args: &Value) -> ToolCallOutcome {
        self.call_tool_with(name, args, &CallContext::default())
    }

    /// Execute a tool; `ctx` carries cancellation and progress from the MCP request.
    ///
    /// Every call passes here, so this is where arguments are validated and the size of
    /// the response is capped.
    pub fn call_tool_with(&self, name: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let args = match normalize_args(name, args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let mut ctx = ctx.clone();
        ctx.verbose = bool_arg(&args, "verbose").unwrap_or(false);

        let restarts = self.lsp_restarts.load(Ordering::SeqCst);
        let mut outcome = self.dispatch(name, &args, &ctx);
        // Reads may run while a build does. If that build restarted the language server
        // under this read, the failure says nothing about the code: ask the new server.
        if outcome.is_error
            && self.lsp_restarts.load(Ordering::SeqCst) != restarts
            && !ctx.cancel.load(Ordering::Relaxed)
            && self.call_class(name, &args) == CallClass::Read
        {
            outcome = self.dispatch(name, &args, &ctx);
        }
        let rust_file = || str_arg(&args, "file").is_some_and(|f| f.ends_with(".rs"));
        if name == "lsp_diagnostics" && !outcome.is_error && rust_file() && untrusted_mode() {
            outcome.payload["complete"] = json!(false);
            outcome.payload["untrusted"] = json!(
                "ANVIL_UNTRUSTED turns off cargo check, build scripts and proc-macros: some compiler errors are missing, and calling again will not add them"
            );
        }
        cap_payload(&mut outcome.payload, ctx.verbose);
        outcome
    }

    fn dispatch(&self, name: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        match name {
            "anvil_doctor" => self.call_doctor(args, ctx),
            "rust_cargo" => self.call_rust_cargo(args, ctx),
            "cc_build" => self.call_cc_build(args, ctx),
            "cc_test" => self.call_cc_test(args, ctx),
            "cc_lint_format" => self.call_cc_lint_format(args, ctx),
            "run_program" => self.call_run_program(args, ctx),
            "debug_run" => self.call_debug_run(args, ctx),
            "lsp_diagnostics" => self.call_lsp_diagnostics(args, ctx),
            "lsp_hover" => self.call_lsp_hover(args, ctx),
            "lsp_definition" => self.call_lsp_definition(args, ctx),
            "lsp_implementation" => self.call_lsp_implementation(args, ctx),
            "lsp_type_definition" => self.call_lsp_type_definition(args, ctx),
            "lsp_references" => self.call_lsp_references(args, ctx),
            "lsp_call_hierarchy" => self.call_lsp_call_hierarchy(args, ctx),
            "lsp_symbols" => self.call_lsp_symbols(args, ctx),
            "lsp_rename" => self.call_lsp_rename(args, ctx),
            "lsp_code_actions" => self.call_lsp_code_actions(args, ctx),
            "skill_list" => self.call_skill_list(),
            "skill_read" => self.call_skill_read(args),
            other => ToolCallOutcome::err(format!("unknown tool '{other}' (call tools/list to see valid tools)")),
        }
    }

    fn absolute(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        let raw = if p.is_absolute() {
            p
        } else {
            self.default_workspace.join(p)
        };
        clean_posix_path(&raw)
    }

    fn resolve_workspace(&self, args: &Value) -> PathBuf {
        match str_arg(args, "workspace") {
            Some(w) => self.absolute(w),
            None => self.default_workspace.clone(),
        }
    }

    /// Explicit `workspace`, else the directory of an absolute `anchor` path, else the default.
    fn workspace_near(&self, args: &Value, anchor: Option<&Path>) -> PathBuf {
        if str_arg(args, "workspace").is_some() {
            return self.resolve_workspace(args);
        }
        anchor
            .filter(|p| p.is_absolute())
            .and_then(Path::parent)
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.default_workspace.clone())
    }

    fn call_doctor(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let smoke_test = bool_arg(args, "smoke_test").unwrap_or(false);
        let sys = run_system_doctor_cancellable(smoke_test, &ctx.cancel);
        let agents_list = AgentContext::new(&self.env_mode, self.layout.clone(), self.exe_path.clone())
            .map(|actx| detect_all(&actx))
            .unwrap_or_default();
        let detected: Vec<String> = agents_list
            .iter()
            .filter(|a| a.detected)
            .map(|a| a.id.to_string())
            .collect();
        let configured: Vec<String> = agents_list
            .iter()
            .filter(|a| a.configured)
            .map(|a| a.id.to_string())
            .collect();
        let report = json!({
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
                "details": agents_list,
            },
        });
        ToolCallOutcome::ok(if ctx.verbose { report } else { compact_doctor(&report) })
    }

    fn call_rust_cargo(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(action) = str_arg(args, "action") else {
            return ToolCallOutcome::err("missing required parameter `action`");
        };
        let extra_args = match string_vec_checked(args, "extra_args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = CargoRequest {
            action: action.to_string(),
            workspace: self.resolve_workspace(args),
            release: bool_arg(args, "release").unwrap_or(false),
            package: str_arg(args, "package").map(str::to_string),
            test_filter: str_arg(args, "test_filter")
                .or_else(|| str_arg(args, "filter"))
                .map(str::to_string),
            extra_args,
            env,
            timeout: timeout_arg(args, 180),
        };
        match run_cargo(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn cc_build_request(&self, args: &Value, files: Vec<PathBuf>) -> Result<CcBuildRequest, String> {
        let explicit_dir = str_arg(args, "build_dir");
        let mut req = CcBuildRequest {
            workspace: self.workspace_near(args, files.first().map(PathBuf::as_path)),
            files,
            output: str_arg(args, "output").map(PathBuf::from),
            build_dir: explicit_dir.unwrap_or("build").to_string(),
            build_dir_explicit: explicit_dir.is_some(),
            build_type: str_arg(args, "build_type").unwrap_or("Debug").to_string(),
            target: str_arg(args, "target").map(str::to_string),
            compiler: str_arg(args, "compiler").map(str::to_string),
            sanitizers: string_vec_checked(args, "sanitizers")?,
            build_system: str_arg(args, "build_system").map(str::to_string),
            static_link: bool_arg(args, "static_link"),
            reconfigure: bool_arg(args, "reconfigure").unwrap_or(false),
            extra_args: string_vec_checked(args, "extra_args")?,
            env: env_map_checked(args, "env")?,
            timeout: timeout_arg(args, 180),
        };
        if str_arg(args, "build_type").is_none() {
            if let Some(current) = configured_cmake_build_type(&req) {
                req.build_type = current;
            }
        }
        Ok(req)
    }

    fn call_cc_build(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let raw_files = match string_vec_checked(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let mut files: Vec<PathBuf> = raw_files.iter().map(|f| self.absolute_if(f, args)).collect();
        if let Some(f) = str_arg(args, "file") {
            let f = self.absolute_if(f, args);
            if !files.contains(&f) {
                files.insert(0, f);
            }
        }
        let req = match self.cc_build_request(args, files) {
            Ok(r) => r,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match run_cc_build(&req, ctx) {
            Ok(report) => {
                if report.refresh_clangd {
                    self.refresh_clangd(&req.workspace);
                }
                ToolCallOutcome::report(report.ok, &report)
            }
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Relative source paths are relative to `workspace` when given, else to the server workspace.
    fn absolute_if(&self, f: &str, args: &Value) -> PathBuf {
        let p = PathBuf::from(f);
        let raw = if p.is_absolute() {
            p
        } else {
            self.resolve_workspace(args).join(p)
        };
        clean_posix_path(&raw)
    }

    fn call_cc_test(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let build = match self.cc_build_request(args, Vec::new()) {
            Ok(b) => b,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let ws = build.workspace.clone();
        let req = CcTestRequest {
            build,
            build_first: bool_arg(args, "build").unwrap_or(true),
            filter: str_arg(args, "filter")
                .or_else(|| str_arg(args, "test_filter"))
                .map(str::to_string),
        };
        match run_cc_test(&req, ctx) {
            Ok(report) => {
                if report.refresh_clangd {
                    self.refresh_clangd(&ws);
                }
                ToolCallOutcome::report(report.ok, &report)
            }
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_cc_lint_format(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(tool) = str_arg(args, "tool") else {
            return ToolCallOutcome::err("missing required parameter `tool`");
        };
        let mut files = match string_vec_checked(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        if let Some(f) = str_arg(args, "file") {
            let f = f.to_string();
            if !files.contains(&f) {
                files.insert(0, f);
            }
        }
        if files.is_empty() {
            return ToolCallOutcome::err("missing required parameter `files` (or `file`)");
        }
        let extra_args = match string_vec_checked(args, "extra_args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let anchor = files.first().map(PathBuf::from);
        let req = CcLintFormatRequest {
            workspace: self.workspace_near(args, anchor.as_deref()),
            tool: tool.to_string(),
            mode: str_arg(args, "mode").unwrap_or("check").to_string(),
            files,
            build_dir: str_arg(args, "build_dir").map(str::to_string),
            extra_args,
            timeout: timeout_arg(args, 120),
        };
        match run_cc_lint_format(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn program_and_cwd(&self, args: &Value) -> Result<(PathBuf, PathBuf), String> {
        let program = str_arg(args, "program").ok_or("missing required parameter `program`")?;
        let program = PathBuf::from(program);
        let cwd = self.workspace_near(args, Some(&program));
        Ok((program, cwd))
    }

    fn call_run_program(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let prog_args = match string_vec_checked(args, "args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let runner = str_arg(args, "runner").unwrap_or("direct").to_string();
        let req = ProgramRequest {
            program,
            args: prog_args,
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            env,
            runner,
            timeout: timeout_arg(args, 30),
        };
        match run_program(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(!report.timed_out && report.crash.is_none(), &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_debug_run(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let prog_args = match string_vec_checked(args, "args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let breakpoints = match string_vec_checked(args, "breakpoints") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let commands = match string_vec_checked(args, "commands") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = DebugRequest {
            program,
            args: prog_args,
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            env,
            breakpoints,
            commands,
            debugger: str_arg(args, "debugger").map(str::to_string),
            timeout: timeout_arg(args, 60),
        };
        match run_debug(&req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_skill_list(&self) -> ToolCallOutcome {
        let items: Vec<Value> = agent_skills::embedded()
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "title": s.title,
                    "description": s.description,
                })
            })
            .collect();
        ToolCallOutcome::ok(json!({
            "ok": true,
            "count": items.len(),
            "skills": items
        }))
    }

    fn call_skill_read(&self, args: &Value) -> ToolCallOutcome {
        let Some(name) = str_arg(args, "name") else {
            return ToolCallOutcome::err("missing required parameter `name`");
        };
        match self.read_skill(name) {
            Some((title, description, content)) => ToolCallOutcome::ok(json!({
                "ok": true,
                "name": name,
                "title": title,
                "description": description,
                "content": content,
            })),
            None => ToolCallOutcome::err(format!(
                "unknown skill '{name}' (available: {})",
                agent_skills::managed_names().join(", ")
            )),
        }
    }

    /// Embedded skill: `(title, description, body)`.
    pub fn read_skill(&self, name: &str) -> Option<(String, String, String)> {
        agent_skills::embedded_skill(name).map(|skill| {
            (
                skill.title.to_string(),
                skill.description.to_string(),
                skill.body.to_string(),
            )
        })
    }

    /// `(name, title, description)` of the embedded skills (MCP resources/prompts).
    pub fn skill_catalog(&self) -> Vec<(String, String, String)> {
        agent_skills::embedded()
            .iter()
            .map(|s| (s.name.to_string(), s.title.to_string(), s.description.to_string()))
            .collect()
    }
}

/// Doctor report reduced to what an agent acts on: missing/broken tools, smoke tests and agent status.
fn compact_doctor(r: &Value) -> Value {
    let tools = r["tools"].as_array().cloned().unwrap_or_default();
    let found = tools.iter().filter(|t| t["found"].as_bool() == Some(true)).count();
    let broken: Vec<Value> = tools
        .iter()
        .filter(|t| t.get("error").and_then(Value::as_str).is_some())
        .map(|t| json!({ "name": t["name"], "error": t["error"] }))
        .collect();
    let mut tools_summary = json!({
        "found": found,
        "total": tools.len(),
        "missing_required": r["missing_required"],
        "missing_optional": r["missing_optional"],
    });
    if !broken.is_empty() {
        tools_summary["broken"] = json!(broken);
    }
    let mut out = json!({
        "ok": r["ok"],
        "anvil_version": r["anvil_version"],
        "platform": r["platform"],
        "tools": tools_summary,
        "agents": {
            "detected": r["agents"]["detected"],
            "configured": r["agents"]["configured"]
        },
        "hint": "pass verbose: true for every tool version/path and each agent's config files"
    });
    if let Some(smoke) = r["smoke_tests"].as_array().filter(|s| !s.is_empty()) {
        out["smoke_tests"] = json!(smoke);
    }
    out
}
