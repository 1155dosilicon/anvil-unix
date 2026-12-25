//! MCP JSON-RPC 2.0 over stdio (newline-delimited JSON messages).
//!
//! One loop owns the session; tool calls run on worker threads and report back through the
//! same channel that delivers stdin lines. Requests other than `tools/call` are answered as
//! soon as they arrive. Tool calls are ordered by [`CallClass`]:
//!
//! * `Independent` calls (guides, doctor) never wait for anything.
//! * `Execute` and `Write` calls run one at a time, after every earlier call that is not
//!   independent has finished.
//! * `Read` calls run in parallel. They always wait for earlier `Write` calls. They wait at
//!   most [`READ_PATIENCE`] for earlier `Execute` calls: a quick build keeps its order, and a
//!   ten-minute test run does not block every hover. An answer given early says so in
//!   `stale_risk`.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::toolchain::CallContext;
use crate::tools::{CallClass, ToolCallOutcome, ToolRegistry};

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const DEFAULT_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];

/// Protocol revision that removed JSON-RPC batches (revisions compare as dates).
const BATCHES_REMOVED_IN: &str = "2025-06-18";

const SKILL_URI_PREFIX: &str = "anvil://skills/";
/// Maximum bytes accepted in a single JSON-RPC stdio line (64 MiB).
const MAX_LINE_BYTES: usize = 64 << 20;
/// Maximum calls of the same parallel class (reads, independent) in flight.
const MAX_PARALLEL_CALLS: usize = 8;
/// How long a read waits for an earlier build or run before going ahead of it.
const READ_PATIENCE: Duration = Duration::from_secs(1);
/// How often the idle stdio loop wakes up to evict expired LSP servers.
const LSP_EVICT_INTERVAL: Duration = Duration::from_secs(60);

/// Once the client closes stdin, how long calls already received may still run. Closing
/// stdin is how MCP clients disconnect: nobody is left to read a 30-minute build.
const DISCONNECT_GRACE: Duration = Duration::from_secs(10);

/// Sent in `initialize`: how an agent should drive this server.
pub const INSTRUCTIONS: &str = "Linux build, run, debug and code-navigation tools over the installed toolchains. \
Lines and cols are 1-based; relative paths resolve against `workspace` (default: server cwd). \
Read `summary`, then `diagnostics` or `tests.failures`. Cuts are reported (`*_omitted`, `truncated`); `verbose: true` returns more. \
Use the shell for text search and for plain runs you want to pipe or filter. Use these tools for structured errors, sanitizers, valgrind/strace, debugging and semantic queries (lsp_*). \
In lsp_* pass `symbol`, not `col`: LSP cols count UTF-16 units, compiler cols bytes or characters. \
On `indexing`, call again; on `complete: false`, read `note`. `stale_risk`: answered before an earlier build or run ended. \
rust-analyzer runs build scripts and proc-macros: for untrusted code start the server with ANVIL_UNTRUSTED=1. \
Guides: skill_read.";

fn write_msg<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_string(msg).expect("JSON-RPC message serializes");
    encoded.push('\n');
    writer.write_all(encoded.as_bytes())?;
    writer.flush()
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>, max_bytes: usize) -> io::Result<Option<bool>> {
    buf.clear();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if buf.is_empty() && !exceeded {
                None
            } else {
                Some(exceeded)
            });
        }
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..=i], true),
            None => (available, false),
        };
        let take = chunk.len();
        if !exceeded {
            if buf.len().saturating_add(take) > max_bytes {
                exceeded = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(take);
        if done {
            return Ok(Some(exceeded));
        }
    }
}

/// Everything the session loop reacts to.
enum Event {
    Line(String),
    Oversized,
    /// stdin closed (or failed): the client is gone.
    Eof,
    Progress {
        token: Value,
        progress: u64,
        message: String,
    },
    Done {
        seq: u64,
        outcome: ToolCallOutcome,
    },
}

struct ToolCall {
    id: Value,
    name: String,
    args: Value,
    progress_token: Option<Value>,
}

/// A `tools/call` request, or `None` if it is malformed or a notification.
fn parse_tool_call(msg: &Value) -> Option<ToolCall> {
    let id = msg.get("id").cloned()?;
    let params = msg.get("params")?;
    Some(ToolCall {
        id,
        name: params.get("name")?.as_str()?.to_string(),
        args: params.get("arguments").cloned().unwrap_or_else(|| json!({})),
        progress_token: params.pointer("/_meta/progressToken").filter(|v| !v.is_null()).cloned(),
    })
}

struct QueuedCall {
    seq: u64,
    call: ToolCall,
    class: CallClass,
    since: Instant,
    batch: Option<u64>,
}

struct RunningCall {
    seq: u64,
    id: Value,
    name: String,
    class: CallClass,
    cancel: Arc<AtomicBool>,
    batch: Option<u64>,
    /// Earlier builds or runs this read did not wait for.
    overtook: Vec<String>,
}

/// Responses of a JSON-RPC batch, sent together once every request in it is settled.
struct Batch {
    unsettled: usize,
    responses: Vec<Value>,
}

struct Session<'a, W> {
    registry: &'a ToolRegistry,
    writer: &'a mut W,
    queue: VecDeque<QueuedCall>,
    running: Vec<RunningCall>,
    batches: HashMap<u64, Batch>,
    batches_allowed: bool,
    next_seq: u64,
}

impl<'a, W: Write> Session<'a, W> {
    fn new(registry: &'a ToolRegistry, writer: &'a mut W) -> Self {
        Self {
            registry,
            writer,
            queue: VecDeque::new(),
            running: Vec::new(),
            batches: HashMap::new(),
            batches_allowed: true,
            next_seq: 0,
        }
    }

    fn cancel_all(&mut self) {
        self.queue.clear();
        for call in &self.running {
            call.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Settle one message with its response, if it has one.
    fn settle(&mut self, batch: Option<u64>, response: Option<Value>) -> io::Result<()> {
        let Some(key) = batch else {
            return response.map_or(Ok(()), |r| write_msg(self.writer, &r));
        };
        let Some(entry) = self.batches.get_mut(&key) else {
            return Ok(());
        };
        entry.responses.extend(response);
        entry.unsettled -= 1;
        if entry.unsettled > 0 {
            return Ok(());
        }
        match self.batches.remove(&key) {
            Some(b) if !b.responses.is_empty() => write_msg(self.writer, &Value::Array(b.responses)),
            _ => Ok(()),
        }
    }

    fn on_event(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::Line(line) => self.on_line(&line),
            Event::Oversized => self.settle(
                None,
                Some(json_error(
                    Value::Null,
                    -32600,
                    format!("Invalid Request: message exceeds {MAX_LINE_BYTES} byte limit"),
                )),
            ),
            Event::Eof => Ok(()),
            Event::Progress {
                token,
                progress,
                message,
            } => write_msg(
                self.writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": { "progressToken": token, "progress": progress, "message": message }
                }),
            ),
            Event::Done { seq, outcome } => self.on_done(seq, outcome),
        }
    }

    fn on_line(&mut self, line: &str) -> io::Result<()> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return self.settle(None, Some(json_error(Value::Null, -32700, format!("Parse error: {e}")))),
        };
        let Value::Array(items) = msg else {
            return self.on_message(msg, None);
        };
        if !self.batches_allowed || items.is_empty() {
            let reason = if items.is_empty() {
                "Invalid Request: empty batch".to_string()
            } else {
                format!("Invalid Request: protocol {BATCHES_REMOVED_IN} has no batches; send one message per line")
            };
            return self.settle(None, Some(json_error(Value::Null, -32600, reason)));
        }
        let key = self.next_seq;
        self.next_seq += 1;
        self.batches.insert(
            key,
            Batch {
                unsettled: items.len(),
                responses: Vec::new(),
            },
        );
        items.into_iter().try_for_each(|m| self.on_message(m, Some(key)))
    }

    fn on_message(&mut self, msg: Value, batch: Option<u64>) -> io::Result<()> {
        match msg.get("method").and_then(Value::as_str) {
            Some("notifications/cancelled") => {
                if let Some(id) = msg.pointer("/params/requestId") {
                    self.cancel(id)?;
                }
                return self.settle(batch, None);
            }
            Some("tools/call") => {
                if let Some(call) = parse_tool_call(&msg) {
                    let class = self.registry.call_class(&call.name, &call.args);
                    self.queue.push_back(QueuedCall {
                        seq: self.next_seq,
                        call,
                        class,
                        since: Instant::now(),
                        batch,
                    });
                    self.next_seq += 1;
                    return Ok(());
                }
            }
            _ => {}
        }
        let response = handle_message(&msg, self.registry);
        if let Some(version) = response
            .as_ref()
            .and_then(|r| r.pointer("/result/protocolVersion"))
            .and_then(Value::as_str)
        {
            self.batches_allowed = version < BATCHES_REMOVED_IN;
        }
        self.settle(batch, response)
    }

    /// A cancelled request gets no response (MCP spec).
    fn cancel(&mut self, id: &Value) -> io::Result<()> {
        if let Some(running) = self.running.iter().find(|c| c.id == *id) {
            running.cancel.store(true, Ordering::Relaxed);
        } else if let Some(at) = self.queue.iter().position(|q| q.call.id == *id) {
            let batch = self.queue.remove(at).and_then(|q| q.batch);
            return self.settle(batch, None);
        }
        Ok(())
    }

    fn on_done(&mut self, seq: u64, mut outcome: ToolCallOutcome) -> io::Result<()> {
        let Some(at) = self.running.iter().position(|c| c.seq == seq) else {
            return Ok(());
        };
        let call = self.running.remove(at);
        if call.cancel.load(Ordering::Relaxed) {
            return self.settle(call.batch, None);
        }
        if !call.overtook.is_empty() {
            outcome.payload["stale_risk"] = json!(format!(
                "answered before {} finished; call again if that changes sources or build files",
                call.overtook.join(", ")
            ));
        }
        self.settle(call.batch, Some(tool_result(call.id, &outcome)))
    }

    /// Whether the queued call at `at` may start now; `Some` lists the builds or runs it overtakes.
    fn may_start(&self, at: usize) -> Option<Vec<String>> {
        let candidate = &self.queue[at];
        let running_alike = self.running.iter().filter(|c| c.class == candidate.class).count();
        let earlier = || {
            let queued = self.queue.iter().take(at).map(|q| (q.class, q.call.name.as_str()));
            self.running
                .iter()
                .filter(|c| c.seq < candidate.seq)
                .map(|c| (c.class, c.name.as_str()))
                .chain(queued)
        };
        match candidate.class {
            CallClass::Independent => (running_alike < MAX_PARALLEL_CALLS).then(Vec::new),
            CallClass::Read => {
                let overtaken: Vec<String> = earlier()
                    .filter(|(class, _)| *class == CallClass::Execute)
                    .map(|(_, name)| format!("`{name}`"))
                    .collect();
                let blocked = running_alike >= MAX_PARALLEL_CALLS
                    || earlier().any(|(class, _)| class == CallClass::Write)
                    || (!overtaken.is_empty() && candidate.since.elapsed() < READ_PATIENCE);
                (!blocked).then_some(overtaken)
            }
            CallClass::Execute | CallClass::Write => earlier()
                .all(|(class, _)| class == CallClass::Independent)
                .then(Vec::new),
        }
    }

    /// Next queued call that may start, taken off the queue and registered as running.
    fn next_ready(&mut self) -> Option<(u64, ToolCall, CallContext)> {
        let (at, overtook) = (0..self.queue.len()).find_map(|i| Some((i, self.may_start(i)?)))?;
        let QueuedCall {
            seq,
            call,
            class,
            batch,
            ..
        } = self.queue.remove(at)?;
        let ctx = CallContext::default();
        self.running.push(RunningCall {
            seq,
            id: call.id.clone(),
            name: call.name.clone(),
            class,
            cancel: Arc::clone(&ctx.cancel),
            batch,
            overtook,
        });
        Some((seq, call, ctx))
    }

    /// How long until a waiting read runs out of patience.
    fn next_read_deadline(&self) -> Option<Duration> {
        self.queue
            .iter()
            .filter(|q| q.class == CallClass::Read)
            .map(|q| READ_PATIENCE.saturating_sub(q.since.elapsed()))
            .filter(|left| !left.is_zero())
            .min()
    }
}

/// Run the MCP stdio loop reading line-delimited JSON-RPC from `reader` and writing responses to `writer`.
pub fn serve_stdio<R: BufRead + Send, W: Write + Send>(
    reader: &mut R,
    writer: &mut W,
    registry: &ToolRegistry,
) -> io::Result<()> {
    serve_stdio_with_grace(reader, writer, registry, DISCONNECT_GRACE)
}

fn serve_stdio_with_grace<R: BufRead + Send, W: Write + Send>(
    reader: &mut R,
    writer: &mut W,
    registry: &ToolRegistry,
    disconnect_grace: Duration,
) -> io::Result<()> {
    let (events_tx, events) = mpsc::channel::<Event>();
    thread::scope(|scope| -> io::Result<()> {
        let stdin_tx = events_tx.clone();
        let reader_handle = scope.spawn(move || {
            let result = read_lines(reader, &stdin_tx);
            let _ = stdin_tx.send(Event::Eof);
            result
        });

        let mut session = Session::new(registry, writer);
        let mut last_lsp_evict = Instant::now();
        let mut disconnected_at: Option<Instant> = None;
        loop {
            while let Some((seq, call, ctx)) = session.next_ready() {
                spawn_tool_call(scope, registry, seq, call, ctx, &events_tx);
            }
            let idle = session.running.is_empty();
            if disconnected_at.is_some() && idle && session.queue.is_empty() {
                break;
            }
            // Idle LSP servers must expire even without new traffic: the pool's own
            // eviction only runs on the next LSP request.
            if idle && last_lsp_evict.elapsed() >= LSP_EVICT_INTERVAL {
                registry.evict_idle_lsp();
                last_lsp_evict = Instant::now();
            }

            let mut wait = session.next_read_deadline().unwrap_or(LSP_EVICT_INTERVAL);
            if let Some(at) = disconnected_at {
                let left = disconnect_grace.saturating_sub(at.elapsed());
                if left.is_zero() {
                    session.cancel_all();
                } else {
                    wait = wait.min(left);
                }
            }
            // Take everything already received before starting new calls, so that a
            // cancellation sent right after its request still prevents the call.
            let first = events.recv_timeout(wait).ok();
            for event in first.into_iter().chain(std::iter::from_fn(|| events.try_recv().ok())) {
                if matches!(event, Event::Eof) {
                    disconnected_at = Some(Instant::now());
                }
                if let Err(e) = session.on_event(event) {
                    session.cancel_all();
                    return Err(e);
                }
            }
        }
        reader_handle.join().unwrap_or(Ok(()))
    })
}

fn read_lines<R: BufRead>(reader: &mut R, events: &mpsc::Sender<Event>) -> io::Result<()> {
    // Raw bytes, decoded lossily: a line that is not valid UTF-8 gets a JSON-RPC
    // parse error instead of ending the whole session (`read_line` would fail).
    let mut line = Vec::new();
    while let Some(oversized) = read_bounded_line(reader, &mut line, MAX_LINE_BYTES)? {
        let event = if oversized {
            Event::Oversized
        } else {
            let text = String::from_utf8_lossy(&line);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            Event::Line(trimmed.to_string())
        };
        if events.send(event).is_err() {
            break;
        }
    }
    Ok(())
}

fn spawn_tool_call<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    registry: &'env ToolRegistry,
    seq: u64,
    call: ToolCall,
    mut ctx: CallContext,
    events: &mpsc::Sender<Event>,
) {
    if let Some(token) = call.progress_token {
        let tx = events.clone();
        let counter = AtomicU64::new(0);
        ctx.progress = Some(Arc::new(move |msg: &str| {
            let _ = tx.send(Event::Progress {
                token: token.clone(),
                progress: counter.fetch_add(1, Ordering::Relaxed) + 1,
                message: msg.to_string(),
            });
        }));
    }
    let done = events.clone();
    let ToolCall { name, args, .. } = call;
    scope.spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| registry.call_tool_with(&name, &args, &ctx)))
            .unwrap_or_else(|_| ToolCallOutcome::err("tool panicked"));
        let _ = done.send(Event::Done { seq, outcome });
    });
}

fn tool_result(id: Value, outcome: &ToolCallOutcome) -> Value {
    // Compact JSON: pretty-printing costs agents ~30% more tokens for nothing.
    let text = serde_json::to_string(&outcome.payload).expect("tool payload serializes");
    json_ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": outcome.is_error
        }),
    )
}

fn skill_resource_uri(name: &str) -> String {
    format!("{SKILL_URI_PREFIX}{name}")
}

/// Process one JSON-RPC line and return `Some(response)` for requests, or `None` for notifications.
/// (`tools/call` is executed synchronously here, without cancellation or progress.)
pub fn handle_line(raw: &str, registry: &ToolRegistry) -> Option<Value> {
    match serde_json::from_str(raw) {
        Ok(msg) => handle_message(&msg, registry),
        Err(e) => Some(json_error(Value::Null, -32700, format!("Parse error: {e}"))),
    }
}

fn handle_message(msg: &Value, registry: &ToolRegistry) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(json_error(Value::Null, -32600, "Invalid Request: expected JSON object"));
    };

    let id = obj.get("id").cloned();
    let method = match obj.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            // Responses or malformed messages without method: ignore notifications, error if id present.
            return id.map(|id| json_error(id, -32600, "Invalid Request: missing method"));
        }
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no `id`) must never receive a response per JSON-RPC 2.0.
    let id = id?;

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            Some(json_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "prompts": {}
                    },
                    "serverInfo": {
                        "name": "anvil-unix",
                        "version": anvil_core::ANVIL_VERSION
                    },
                    "instructions": INSTRUCTIONS
                }),
            ))
        }
        "ping" => Some(json_ok(id, json!({}))),
        "tools/list" => Some(json_ok(id, json!({ "tools": registry.list_tools() }))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(json_error(id, -32602, "Invalid params: missing tool `name`"));
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let outcome = registry.call_tool(name, &args);
            Some(tool_result(id, &outcome))
        }
        "resources/list" => {
            let resources: Vec<Value> = registry
                .skill_catalog()
                .into_iter()
                .map(|(name, title, description)| {
                    json!({
                        "uri": skill_resource_uri(&name),
                        "name": name,
                        "title": title,
                        "description": description,
                        "mimeType": "text/markdown"
                    })
                })
                .collect();
            Some(json_ok(id, json!({ "resources": resources })))
        }
        "resources/templates/list" => Some(json_ok(id, json!({ "resourceTemplates": [] }))),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let skill = uri
                .strip_prefix(SKILL_URI_PREFIX)
                .and_then(|name| registry.read_skill(name));
            match skill {
                Some((_, _, text)) => Some(json_ok(
                    id,
                    json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }] }),
                )),
                None => Some(json_error(id, -32002, format!("Resource not found: {uri}"))),
            }
        }
        "prompts/list" => {
            let prompts: Vec<Value> = registry
                .skill_catalog()
                .into_iter()
                .map(|(name, title, description)| {
                    json!({ "name": name, "title": title, "description": description, "arguments": [] })
                })
                .collect();
            Some(json_ok(id, json!({ "prompts": prompts })))
        }
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            match registry.read_skill(name) {
                Some((_, description, text)) => Some(json_ok(
                    id,
                    json!({
                        "description": description,
                        "messages": [{ "role": "user", "content": { "type": "text", "text": text } }]
                    }),
                )),
                None => Some(json_error(id, -32602, format!("Unknown prompt: {name}"))),
            }
        }
        other => Some(json_error(id, -32601, format!("Method not found: {other}"))),
    }
}

fn json_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{AnvilLayout, EnvMode};
    use std::io::Cursor;

    fn test_registry(tmp: &tempfile::TempDir) -> ToolRegistry {
        ToolRegistry::new(
            AnvilLayout::new(tmp.path().join("anvil")),
            tmp.path().join("anvil-unix"),
            tmp.path().to_path_buf(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        )
    }

    #[test]
    fn initialize_negotiates_latest_supported_version() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);

        // Supported older version is echoed back.
        let r1 = handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            &reg,
        )
        .unwrap();
        assert_eq!(r1["result"]["protocolVersion"], "2024-11-05");

        // Newer unknown version negotiates to latest supported ("2025-06-18"), not oldest.
        let r2 = handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            &reg,
        )
        .unwrap();
        assert_eq!(r2["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn handles_ping_resources_prompts_notifications_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);

        // Notifications get no response.
        assert!(handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, &reg).is_none());

        // Ping and lists succeed.
        let ping = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#, &reg).unwrap();
        assert_eq!(ping["result"], json!({}));

        let res = handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#, &reg).unwrap();
        assert!(res["result"]["resources"].as_array().unwrap().len() >= 5);

        let read = handle_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"anvil://skills/rust-systems"}}"#,
            &reg,
        )
        .unwrap();
        assert!(read["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("rust_cargo"));

        let prompt = handle_line(
            r#"{"jsonrpc":"2.0","id":4,"method":"prompts/get","params":{"name":"c-modern"}}"#,
            &reg,
        )
        .unwrap();
        assert!(prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("cc_build"));

        // Malformed JSON yields -32700.
        let parse_err = handle_line("{broken", &reg).unwrap();
        assert_eq!(parse_err["error"]["code"], -32700);
    }

    #[test]
    fn serve_stdio_supports_pre_queued_cancellation_and_invalid_utf8() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let mut input = Vec::new();
        // Pre-queued tool call followed immediately by its cancellation notification, then a ping.
        input.extend_from_slice(
            br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"skill_list","arguments":{}}}
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":10}}
{"jsonrpc":"2.0","id":11,"method":"ping"}
"#,
        );
        // Invalid UTF-8 line produces a parse error without crashing the session.
        input.extend_from_slice(b"\xff\xfe\n");
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":12,"method":"ping"}"#);
        input.push(b'\n');

        let mut reader = Cursor::new(input);
        let mut out = Vec::new();
        serve_stdio(&mut reader, &mut out, &reg).unwrap();
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // id 10 was cancelled (or if raced, at least id 11, parse error, and id 12 are present).
        assert!(lines.iter().any(|m| m["id"] == 11), "{lines:?}");
        assert!(lines.iter().any(|m| m["error"]["code"] == -32700), "{lines:?}");
        assert!(lines.iter().any(|m| m["id"] == 12), "{lines:?}");
    }

    #[test]
    fn serve_stdio_cancels_running_and_queued_calls_after_client_disconnects() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let call = |id: u32| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"run_program\",\"arguments\":{{\"program\":\"sleep\",\"args\":[\"20\"]}}}}}}\n"
            )
        };
        let mut reader = Cursor::new(format!("{}{}", call(1), call(2)).into_bytes());
        let mut out = Vec::new();
        let started = Instant::now();
        serve_stdio_with_grace(&mut reader, &mut out, &reg, Duration::from_millis(200)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }

    #[test]
    fn serve_stdio_handles_parallel_read_only_batch_and_mutating_barrier() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let mut input = Vec::new();
        // 4 read-only calls (they fail fast: the file does not exist) followed by a mutating call and another read-only call.
        for id in 1..=4 {
            input.extend_from_slice(
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"lsp_hover\",\"arguments\":{{\"file\":\"no.rs\",\"line\":1,\"col\":1}}}}}}\n"
                )
                .as_bytes(),
            );
        }
        input.extend_from_slice(
            br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_program","arguments":{"program":"sh","args":["-c","echo barrier"]}}}
{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"lsp_hover","arguments":{"file":"no.rs","line":1,"col":1}}}
"#,
        );

        let mut reader = Cursor::new(input);
        let mut out = Vec::new();
        serve_stdio(&mut reader, &mut out, &reg).unwrap();
        let msgs: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(msgs.len(), 6, "{msgs:?}");
        let ids: Vec<i64> = msgs.iter().filter_map(|m| m["id"].as_i64()).collect();
        // Ids 1..=4 must all finish BEFORE the mutating barrier id 5, and id 6 after id 5.
        let pos5 = ids.iter().position(|&id| id == 5).unwrap();
        let pos6 = ids.iter().position(|&id| id == 6).unwrap();
        assert_eq!(
            pos5, 4,
            "barrier id 5 must wait for all 4 preceding read-only calls: {ids:?}"
        );
        assert_eq!(pos6, 5, "post-barrier call id 6 must run after id 5: {ids:?}");
    }

    /// Feed `lines` through the stdio loop and return the messages in arrival order.
    fn exchange(reg: &ToolRegistry, lines: &[Value]) -> Vec<Value> {
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut out = Vec::new();
        serve_stdio(&mut Cursor::new(input.into_bytes()), &mut out, reg).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn call(id: u32, name: &str, arguments: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
    }

    fn payload(msg: &Value) -> Value {
        serde_json::from_str(msg["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn a_long_run_blocks_neither_lists_nor_guides_nor_reads_but_writes_keep_their_order() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let hover = |id| call(id, "lsp_hover", json!({ "file": "no.rs", "line": 1, "col": 1 }));
        let rename = json!({ "file": "no.rs", "line": 1, "col": 1, "new_name": "x" });
        let msgs = exchange(
            &reg,
            &[
                call(1, "run_program", json!({ "program": "sleep", "args": ["3"] })),
                hover(2),
                call(3, "skill_read", json!({ "name": "c-modern" })),
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }),
                call(5, "lsp_rename", rename),
                hover(6),
            ],
        );
        let ids: Vec<u64> = msgs.iter().filter_map(|m| m["id"].as_u64()).collect();
        assert_eq!(
            ids,
            [4, 3, 2, 1, 5, 6],
            "2 overtakes the run; 6 depends on the pending rename and does not"
        );
        let by_id = |id: u64| msgs.iter().find(|m| m["id"] == id).map(payload).unwrap();
        assert!(by_id(2)["stale_risk"].as_str().unwrap().contains("`run_program`"));
        assert!(by_id(6).get("stale_risk").is_none());
    }

    #[test]
    fn batches_are_answered_together_and_refused_after_their_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let init =
            |v: &str| json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": v } });
        let batch = json!([
            call(1, "run_program", json!({ "program": "true" })),
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": 2, "method": "ping" },
            7
        ]);
        let msgs = exchange(&reg, &[init("2025-03-26"), batch.clone(), json!([])]);
        let answers = msgs.iter().find_map(Value::as_array).expect("one array response");
        assert_eq!(answers.len(), 3, "{answers:?}");
        for id in [1, 2] {
            assert!(
                answers.iter().any(|r| r["id"] == id && r["result"].is_object()),
                "{answers:?}"
            );
        }
        assert!(answers.iter().any(|r| r["error"]["code"] == -32600));
        assert!(msgs
            .iter()
            .any(|m| m["error"]["message"].as_str().unwrap_or("").contains("empty batch")));

        // Notifications alone get no response at all.
        let quiet = json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }]);
        assert!(exchange(&reg, &[quiet]).is_empty());

        let msgs = exchange(&reg, &[init("2025-06-18"), batch]);
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        assert_eq!(msgs[1]["error"]["code"], -32600);
    }

    #[test]
    fn invalid_arguments_and_instruction_size() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let msgs = exchange(
            &reg,
            &[call(
                1,
                "run_program",
                json!({ "program": "touch", "args": ["made"], "cwd": "/usr" }),
            )],
        );
        assert_eq!(msgs[0]["result"]["isError"], true);
        assert!(payload(&msgs[0])["error"]
            .as_str()
            .unwrap()
            .contains("did you mean `workspace`"));
        assert!(!tmp.path().join("made").exists(), "a rejected call must not run");
        // 0.1.2 sent 1,369 bytes in every session. Stay at least 25% below that.
        assert!(INSTRUCTIONS.len() <= 1_026, "{} bytes", INSTRUCTIONS.len());
    }
}
