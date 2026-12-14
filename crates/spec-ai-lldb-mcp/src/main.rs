use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

const MAX_EVENTS: usize = 200;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

fn main() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut session: Option<DapClient> = None;

    for line in stdin.lock().lines() {
        let line = line.context("failed reading stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                writeln!(out, "{err}")?;
                out.flush()?;
                continue;
            },
        };

        if let Some(resp) = handle_mcp_request(&req, &mut session) {
            writeln!(out, "{resp}")?;
            out.flush()?;
        }
    }
    Ok(())
}

fn handle_mcp_request(req: &Value, session: &mut Option<DapClient>) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "spec-ai-lldb-mcp",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "notifications/initialized" => return None,
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_schemas() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(name, &args, session) {
                Ok(val) => Ok(json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_default() }]
                })),
                Err(e) => Ok(json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": format!("{e:#}") }]
                })),
            }
        },
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    let id = id?;
    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

fn call_tool(name: &str, args: &Value, session: &mut Option<DapClient>) -> Result<Value> {
    match name {
        "debug_launch" => {
            *session = None;
            let program = req_str(args, "program")?;
            let prog_args = args.get("args").cloned().unwrap_or_else(|| json!([]));
            let cwd = args.get("cwd").and_then(Value::as_str);
            let stop_on_entry = args
                .get("stop_on_entry")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let env = args.get("env").cloned();

            let dap = DapClient::spawn()?;
            dap.request(
                "initialize",
                json!({
                    "clientID": "spec-ai-lldb-mcp",
                    "adapterID": "lldb-dap",
                    "pathFormat": "path",
                    "linesStartAt1": true,
                    "columnsStartAt1": true
                }),
            )?;

            let mut launch_args = json!({
                "program": program,
                "args": prog_args,
                "stopOnEntry": stop_on_entry
            });
            if let Some(c) = cwd {
                launch_args["cwd"] = json!(c);
            }
            if let Some(e) = env {
                launch_args["env"] = e;
            }
            let launch_rx = dap.send_request("launch", launch_args)?;
            let _ = dap.wait_for_event(&["initialized"], Duration::from_secs(5));
            let _ = dap.request("configurationDone", json!({}));
            let launch_resp = DapClient::recv_response("launch", launch_rx)?;
            let stopped = if stop_on_entry {
                dap.wait_for_stop(Duration::from_secs(5))
            } else {
                None
            };
            *session = Some(dap);
            Ok(json!({ "launch": launch_resp, "stopped": stopped }))
        },
        "debug_disconnect" => {
            if let Some(dap) = session.take() {
                let _ = dap.request("disconnect", json!({ "terminateDebuggee": true }));
            }
            Ok(json!({ "disconnected": true }))
        },
        _ => {
            let dap = session
                .as_ref()
                .context("no active debug session; call debug_launch first")?;
            match name {
                "debug_set_breakpoints" => {
                    let file = req_str(args, "file")?;
                    let lines: Vec<Value> = args
                        .get("lines")
                        .and_then(Value::as_array)
                        .context("missing 'lines' array")?
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|line| json!({ "line": line }))
                        .collect();
                    dap.request(
                        "setBreakpoints",
                        json!({
                            "source": { "path": file },
                            "breakpoints": lines
                        }),
                    )
                },
                "debug_continue" => {
                    let tid = resolve_thread_id(dap, args)?;
                    let wait = Duration::from_millis(
                        args.get("wait_ms").and_then(Value::as_u64).unwrap_or(5000),
                    );
                    let resp = dap.request("continue", json!({ "threadId": tid }))?;
                    let event = dap.wait_for_stop(wait);
                    Ok(json!({ "response": resp, "event": event }))
                },
                "debug_step" => {
                    let mode = req_str(args, "mode")?;
                    let cmd = match mode {
                        "over" => "next",
                        "in" => "stepIn",
                        "out" => "stepOut",
                        _ => bail!("invalid step mode '{mode}'; expected over|in|out"),
                    };
                    let tid = resolve_thread_id(dap, args)?;
                    let wait = Duration::from_millis(
                        args.get("wait_ms").and_then(Value::as_u64).unwrap_or(5000),
                    );
                    let resp = dap.request(cmd, json!({ "threadId": tid }))?;
                    let event = dap.wait_for_stop(wait);
                    Ok(json!({ "response": resp, "event": event }))
                },
                "debug_threads" => dap.request("threads", json!({})),
                "debug_stack_trace" => {
                    let tid = resolve_thread_id(dap, args)?;
                    let levels = args.get("levels").and_then(Value::as_u64).unwrap_or(20);
                    dap.request("stackTrace", json!({ "threadId": tid, "levels": levels }))
                },
                "debug_variables" => fetch_variables(dap, args),
                "debug_evaluate" => {
                    let expr = req_str(args, "expression")?;
                    let mut req = json!({
                        "expression": expr,
                        "context": args.get("context").and_then(Value::as_str).unwrap_or("repl")
                    });
                    if let Some(fid) = args.get("frame_id").and_then(Value::as_i64) {
                        req["frameId"] = json!(fid);
                    }
                    dap.request("evaluate", req)
                },
                "debug_events" => {
                    let drain = args.get("drain").and_then(Value::as_bool).unwrap_or(true);
                    Ok(json!({ "events": dap.take_events(drain) }))
                },
                _ => bail!("unknown tool: {name}"),
            }
        },
    }
}

fn fetch_variables(dap: &DapClient, args: &Value) -> Result<Value> {
    let frame_id = args
        .get("frame_id")
        .and_then(Value::as_i64)
        .context("missing 'frame_id'")?;
    let scopes = dap.request("scopes", json!({ "frameId": frame_id }))?;
    let mut out = Vec::new();
    for scope in scopes
        .get("scopes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let vref = scope
            .get("variablesReference")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let vars = (vref > 0)
            .then(|| {
                dap.request("variables", json!({ "variablesReference": vref }))
                    .ok()
            })
            .flatten();
        out.push(json!({ "scope": scope.get("name"), "variables": vars }));
    }
    Ok(json!({ "scopes": out }))
}

fn resolve_thread_id(dap: &DapClient, args: &Value) -> Result<i64> {
    if let Some(tid) = args.get("thread_id").and_then(Value::as_i64) {
        return Ok(tid);
    }
    if let Some(tid) = dap.last_stopped_thread() {
        return Ok(tid);
    }
    let threads = dap.request("threads", json!({}))?;
    threads
        .get("threads")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|t| t.get("id"))
        .and_then(Value::as_i64)
        .context("could not determine active thread_id")
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required string argument '{key}'"))
}

struct DapClient {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    seq: AtomicI64,
    pending: Arc<Mutex<HashMap<i64, mpsc::Sender<Value>>>>,
    events: Arc<(Mutex<VecDeque<Value>>, Condvar)>,
    last_thread: Arc<Mutex<Option<i64>>>,
}

impl DapClient {
    fn spawn() -> Result<Self> {
        let bin = find_lldb_dap()?;
        let mut child = Command::new(&bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to spawn lldb-dap at {bin}"))?;

        let stdin = child.stdin.take().context("missing lldb-dap stdin")?;
        let stdout = child.stdout.take().context("missing lldb-dap stdout")?;
        let pending: Arc<Mutex<HashMap<i64, mpsc::Sender<Value>>>> = Arc::default();
        let events: Arc<(Mutex<VecDeque<Value>>, Condvar)> = Arc::default();
        let last_thread: Arc<Mutex<Option<i64>>> = Arc::default();

        let (p2, e2, t2) = (
            Arc::clone(&pending),
            Arc::clone(&events),
            Arc::clone(&last_thread),
        );
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_dap_message(&mut reader) {
                dispatch_dap_message(msg, &p2, &e2, &t2);
            }
        });

        Ok(Self {
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            seq: AtomicI64::new(1),
            pending,
            events,
            last_thread,
        })
    }

    fn send_request(&self, command: &str, arguments: Value) -> Result<mpsc::Receiver<Value>> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(seq, tx);

        let payload = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments
        });
        {
            let mut stdin = self.stdin.lock().unwrap();
            write_dap_message(&mut *stdin, &payload)?;
        }
        Ok(rx)
    }

    fn recv_response(command: &str, rx: mpsc::Receiver<Value>) -> Result<Value> {
        let resp = rx
            .recv_timeout(REQUEST_TIMEOUT)
            .with_context(|| format!("timed out waiting for DAP response to '{command}'"))?;
        if resp.get("success").and_then(Value::as_bool) == Some(false) {
            let msg = resp
                .pointer("/body/error/format")
                .or_else(|| resp.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("DAP request failed");
            bail!("DAP '{command}' error: {msg}");
        }
        Ok(resp.get("body").cloned().unwrap_or_else(|| json!({})))
    }

    fn request(&self, command: &str, arguments: Value) -> Result<Value> {
        let rx = self.send_request(command, arguments)?;
        Self::recv_response(command, rx)
    }

    fn wait_for_event(&self, names: &[&str], timeout: Duration) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.events;
        let mut q = lock.lock().unwrap();
        loop {
            if let Some(pos) = q.iter().position(|e| {
                e.get("event")
                    .and_then(Value::as_str)
                    .is_some_and(|n| names.contains(&n))
            }) {
                return q.remove(pos);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let (guard, res) = cvar.wait_timeout(q, rem).unwrap();
            q = guard;
            if res.timed_out() {
                return None;
            }
        }
    }

    fn wait_for_stop(&self, timeout: Duration) -> Option<Value> {
        self.wait_for_event(&["stopped", "terminated", "exited"], timeout)
    }

    fn take_events(&self, drain: bool) -> Vec<Value> {
        let mut q = self.events.0.lock().unwrap();
        if drain {
            q.drain(..).collect()
        } else {
            q.iter().cloned().collect()
        }
    }

    fn last_stopped_thread(&self) -> Option<i64> {
        *self.last_thread.lock().unwrap()
    }
}

impl Drop for DapClient {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn dispatch_dap_message(
    msg: Value,
    pending: &Mutex<HashMap<i64, mpsc::Sender<Value>>>,
    events: &(Mutex<VecDeque<Value>>, Condvar),
    last_thread: &Mutex<Option<i64>>,
) {
    match msg.get("type").and_then(Value::as_str) {
        Some("response") => {
            if let Some(rseq) = msg.get("request_seq").and_then(Value::as_i64)
                && let Some(tx) = pending.lock().unwrap().remove(&rseq)
            {
                let _ = tx.send(msg);
            }
        },
        Some("event") => {
            let ev_name = msg.get("event").and_then(Value::as_str);
            // Drop noisy dynamic-linker `module` load events (hundreds on macOS)
            // so they don't evict `output`/`stopped`/`exited` events from the ring buffer.
            if ev_name == Some("module") {
                return;
            }
            if ev_name == Some("stopped")
                && let Some(tid) = msg.pointer("/body/threadId").and_then(Value::as_i64)
            {
                *last_thread.lock().unwrap() = Some(tid);
            }
            let (lock, cvar) = events;
            let mut q = lock.lock().unwrap();
            if q.len() >= MAX_EVENTS {
                q.pop_front();
            }
            q.push_back(msg);
            cvar.notify_all();
        },
        _ => {},
    }
}

fn find_lldb_dap() -> Result<String> {
    if let Ok(path) = std::env::var("LLDB_DAP_PATH") {
        if !path.is_empty() {
            return Ok(path);
        }
    }
    if Command::new("lldb-dap").arg("--version").output().is_ok() {
        return Ok("lldb-dap".into());
    }
    if let Ok(out) = Command::new("xcrun").args(["--find", "lldb-dap"]).output() {
        if out.status.success() {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !path.is_empty() {
                return Ok(path);
            }
        }
    }
    for candidate in [
        "/opt/homebrew/opt/llvm/bin/lldb-dap",
        "/usr/local/opt/llvm/bin/lldb-dap",
    ] {
        if std::path::Path::new(candidate).exists() {
            return Ok(candidate.into());
        }
    }
    bail!("could not find lldb-dap; set LLDB_DAP_PATH or install Xcode / LLVM")
}

fn write_dap_message<W: Write>(w: &mut W, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()?;
    Ok(())
}

fn read_dap_message<R: BufRead>(r: &mut R) -> Result<Option<Value>> {
    let mut content_len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = Some(v.trim().parse().context("invalid Content-Length")?);
            }
        }
    }
    let len = content_len.context("missing Content-Length header")?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(serde_json::from_slice(&buf)?))
}

fn tool_schemas() -> Value {
    json!([
        {
            "name": "debug_launch",
            "description": "Launch a binary under lldb-dap (defaults to stop_on_entry=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "program": { "type": "string", "description": "Path to compiled binary or test executable" },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string" },
                    "env": { "type": "object" },
                    "stop_on_entry": { "type": "boolean", "default": true }
                },
                "required": ["program"]
            }
        },
        {
            "name": "debug_set_breakpoints",
            "description": "Set line breakpoints in a source file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": { "type": "string" },
                    "lines": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["file", "lines"]
            }
        },
        {
            "name": "debug_continue",
            "description": "Continue execution and wait for next stopped/terminated event.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "integer" },
                    "wait_ms": { "type": "integer", "default": 5000 }
                }
            }
        },
        {
            "name": "debug_step",
            "description": "Step execution (over, in, or out) and wait for stopped event.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["over", "in", "out"] },
                    "thread_id": { "type": "integer" },
                    "wait_ms": { "type": "integer", "default": 5000 }
                },
                "required": ["mode"]
            }
        },
        {
            "name": "debug_threads",
            "description": "List active threads in the debuggee.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "debug_stack_trace",
            "description": "Get stack frames for a thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "integer" },
                    "levels": { "type": "integer", "default": 20 }
                }
            }
        },
        {
            "name": "debug_variables",
            "description": "Inspect scopes and variables for a stack frame.",
            "inputSchema": {
                "type": "object",
                "properties": { "frame_id": { "type": "integer" } },
                "required": ["frame_id"]
            }
        },
        {
            "name": "debug_evaluate",
            "description": "Run an LLDB REPL command (e.g. 'frame info', 'frame variable', 'bt', 'register read') or expression. Note: stock lldb-dap does not natively evaluate Rust expressions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expression": { "type": "string" },
                    "frame_id": { "type": "integer" },
                    "context": { "type": "string", "default": "repl" }
                },
                "required": ["expression"]
            }
        },
        {
            "name": "debug_events",
            "description": "Read buffered DAP events (output, stopped, exited; noisy module load events are filtered).",
            "inputSchema": {
                "type": "object",
                "properties": { "drain": { "type": "boolean", "default": true } }
            }
        },
        {
            "name": "debug_disconnect",
            "description": "Disconnect and terminate the active lldb-dap session.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dap_framing_roundtrips_json_payload() {
        let msg = json!({ "seq": 1, "type": "request", "command": "threads" });
        let mut wire = Vec::new();
        write_dap_message(&mut wire, &msg).unwrap();

        let mut reader = io::Cursor::new(wire);
        let decoded = read_dap_message(&mut reader).unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert!(read_dap_message(&mut reader).unwrap().is_none());
    }

    #[test]
    fn mcp_initialize_and_tools_list_return_expected_shape() {
        let mut session = None;
        let init = handle_mcp_request(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
            &mut session,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "spec-ai-lldb-mcp");

        let list = handle_mcp_request(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            &mut session,
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10);
    }

    #[test]
    fn mcp_tool_call_without_session_returns_tool_error() {
        let mut session = None;
        let resp = handle_mcp_request(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "debug_threads", "arguments": {} }
            }),
            &mut session,
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], true);
    }

    #[test]
    fn dispatch_filters_noisy_module_events_and_tracks_stopped_thread() {
        let pending = Mutex::new(HashMap::new());
        let events = (Mutex::new(VecDeque::new()), Condvar::new());
        let last_thread = Mutex::new(None);

        dispatch_dap_message(
            json!({ "type": "event", "event": "module", "body": { "reason": "new" } }),
            &pending,
            &events,
            &last_thread,
        );
        dispatch_dap_message(
            json!({ "type": "event", "event": "stopped", "body": { "threadId": 42 } }),
            &pending,
            &events,
            &last_thread,
        );

        let q = events.0.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0]["event"], "stopped");
        assert_eq!(*last_thread.lock().unwrap(), Some(42));
    }
}
