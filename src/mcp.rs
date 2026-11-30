//! A small MCP (Model Context Protocol) client.
//!
//! Servers are declared in ~/.measycode/config.json (every workspace) and
//! <workspace>/.measycode/config.json (wins per server name):
//!
//!   { "mcp_servers": {
//!       "github": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"], "env": { … } },
//!       "internal": { "url": "https://mcp.example.com/mcp", "headers": { "Authorization": "Bearer …" } } } }
//!
//! Tools show up as mcp_<server>_<tool>. A subprocess only gets a small safe
//! environment plus its own `env` map, so keys in the shell do not leak to a
//! third-party server.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::oneshot;

use crate::VERSION;

const PROTOCOL: &str = "2025-06-18";
const CONNECT_TIMEOUT: u64 = 60;
const CALL_TIMEOUT: u64 = 120;
const MAX_RESULT: usize = 32 << 10;

#[derive(Deserialize, Clone, Default)]
pub struct Spec {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout: u64,
    #[serde(default)]
    pub connect_timeout: u64,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Deserialize, Default)]
struct ConfigFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, Spec>,
}

const SAFE_ENV: &[&str] = &[
    "PATH", "PATHEXT", "HOME", "USERPROFILE", "USER", "USERNAME", "LANG", "TERM", "SHELL", "TMPDIR", "TEMP", "TMP",
    "APPDATA", "LOCALAPPDATA", "SystemRoot", "SystemDrive", "COMSPEC", "ProgramFiles", "ProgramData", "NODE_PATH",
];

enum Transport {
    Stdio { stdin: tokio::sync::Mutex<ChildStdin>, pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>, _child: Child },
    Http { url: String, headers: BTreeMap<String, String>, session: Mutex<Option<String>> },
}

struct Conn {
    transport: Transport,
    next_id: AtomicU64,
}

impl Conn {
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let reply = match &self.transport {
            Transport::Stdio { stdin, pending, .. } => {
                let (tx, rx) = oneshot::channel();
                pending.lock().unwrap().insert(id, tx);
                let mut line = serde_json::to_vec(&msg).unwrap();
                line.push(b'\n');
                stdin.lock().await.write_all(&line).await.map_err(|e| format!("server closed: {e}"))?;
                match tokio::time::timeout(timeout, rx).await {
                    Ok(Ok(v)) => v,
                    Ok(Err(_)) => return Err("server exited".into()),
                    Err(_) => {
                        pending.lock().unwrap().remove(&id);
                        return Err(format!("no answer within {}s", timeout.as_secs()));
                    }
                }
            }
            Transport::Http { .. } => tokio::time::timeout(timeout, self.http(&msg, Some(id)))
                .await
                .map_err(|_| format!("no answer within {}s", timeout.as_secs()))??,
        };
        if let Some(err) = reply.get("error") {
            return Err(err["message"].as_str().unwrap_or("error").to_string());
        }
        Ok(reply["result"].clone())
    }

    async fn notify(&self, method: &str) {
        let msg = json!({ "jsonrpc": "2.0", "method": method });
        match &self.transport {
            Transport::Stdio { stdin, .. } => {
                let mut line = serde_json::to_vec(&msg).unwrap();
                line.push(b'\n');
                let _ = stdin.lock().await.write_all(&line).await;
            }
            Transport::Http { .. } => {
                let _ = self.http(&msg, None).await;
            }
        }
    }

    async fn http(&self, msg: &Value, id: Option<u64>) -> Result<Value, String> {
        let Transport::Http { url, headers, session } = &self.transport else { unreachable!() };
        let mut req = crate::api::client()
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL)
            .json(msg);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        if let Some(s) = session.lock().unwrap().clone() {
            req = req.header("Mcp-Session-Id", s);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        if let Some(s) = res.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *session.lock().unwrap() = Some(s.to_string());
        }
        if !res.status().is_success() {
            return Err(format!("HTTP {}", res.status().as_u16()));
        }
        let Some(id) = id else { return Ok(Value::Null) };
        let sse = res.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|t| t.contains("event-stream"));
        if !sse {
            return res.json::<Value>().await.map_err(|e| e.to_string());
        }
        use futures_util::StreamExt;
        let mut stream = res.bytes_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            buf.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
            while let Some(end) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                if let Some(data) = line.trim().strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                        if v["id"].as_u64() == Some(id) {
                            return Ok(v);
                        }
                    }
                }
            }
        }
        Err("the server closed the stream without an answer".into())
    }
}

/// On Windows `npx` is `npx.cmd`, which Command cannot start directly.
fn program(command: &str, args: &[String]) -> tokio::process::Command {
    if cfg!(windows) && Path::new(command).extension().is_none() {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            for ext in exts.split(';').filter(|e| !e.is_empty()) {
                let candidate = dir.join(format!("{command}{}", ext.to_lowercase()));
                if candidate.is_file() {
                    let lower = ext.to_lowercase();
                    if lower == ".cmd" || lower == ".bat" {
                        let mut c = tokio::process::Command::new("cmd.exe");
                        c.arg("/C").arg(&candidate).args(args);
                        return c;
                    }
                    let mut c = tokio::process::Command::new(candidate);
                    c.args(args);
                    return c;
                }
            }
        }
    }
    let mut c = tokio::process::Command::new(command);
    c.args(args);
    c
}

async fn connect(name: &str, spec: &Spec, cwd: &Path) -> Result<(Conn, Vec<Value>), String> {
    let transport = match (spec.command.is_empty(), spec.url.is_empty()) {
        (false, false) => return Err("sets both command and url — pick one".into()),
        (true, true) => return Err("needs a command or a url".into()),
        (false, true) => {
            let mut cmd = program(&spec.command, &spec.args);
            cmd.env_clear();
            for key in SAFE_ENV {
                if let Some(v) = std::env::var_os(key) {
                    cmd.env(key, v);
                }
            }
            cmd.envs(&spec.env);
            #[cfg(windows)]
            {
                cmd.creation_flags(0x0800_0000);
            }
            let mut child = cmd
                .current_dir(cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("could not start {}: {e}", spec.command))?;
            let stdin = child.stdin.take().ok_or("no stdin")?;
            let stdout = child.stdout.take().ok_or("no stdout")?;
            let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
            let reader_pending = pending.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if let Some(id) = v["id"].as_u64() {
                        if v.get("method").is_none() {
                            if let Some(tx) = reader_pending.lock().unwrap().remove(&id) {
                                let _ = tx.send(v);
                            }
                        }
                    }
                }
                reader_pending.lock().unwrap().clear();
            });
            Transport::Stdio { stdin: tokio::sync::Mutex::new(stdin), pending, _child: child }
        }
        (true, false) => Transport::Http { url: spec.url.clone(), headers: spec.headers.clone(), session: Mutex::new(None) },
    };
    let conn = Conn { transport, next_id: AtomicU64::new(1) };
    let timeout = Duration::from_secs(if spec.connect_timeout > 0 { spec.connect_timeout } else { CONNECT_TIMEOUT });
    conn.request(
        "initialize",
        json!({ "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": { "name": "measycode", "version": VERSION } }),
        timeout,
    )
    .await
    .map_err(|e| format!("initialize: {e}"))?;
    conn.notify("notifications/initialized").await;

    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..20 {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = conn.request("tools/list", params, timeout).await.map_err(|e| format!("list tools: {e}"))?;
        if let Some(list) = page["tools"].as_array() {
            tools.extend(list.iter().cloned());
        }
        cursor = page["nextCursor"].as_str().filter(|c| !c.is_empty()).map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    let _ = name;
    Ok((conn, tools))
}

pub fn exposed_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect::<String>();
    let mut name = format!("mcp_{}_{}", clean(server), clean(tool));
    name.truncate(64);
    name
}

struct Tool {
    server: String,
    name: String,
}

pub struct Registry {
    specs: BTreeMap<String, Spec>,
    conns: HashMap<String, Arc<Conn>>,
    tools: BTreeMap<String, Tool>,
    schema: Vec<Value>,
    pub failed: BTreeMap<String, String>,
    pub config_errors: Vec<String>,
}

impl Registry {
    pub fn empty() -> Self {
        Registry { specs: BTreeMap::new(), conns: HashMap::new(), tools: BTreeMap::new(), schema: Vec::new(), failed: BTreeMap::new(), config_errors: Vec::new() }
    }

    pub fn configured(&self) -> bool {
        !self.specs.is_empty()
    }

    /// Reads both config files and connects to every server at once.
    pub async fn load(workspace: &Path) -> Self {
        let mut reg = Self::empty();
        for path in [crate::config::dir().join("config.json"), workspace.join(".measycode").join("config.json")] {
            let Ok(data) = std::fs::read(&path) else { continue };
            match serde_json::from_slice::<ConfigFile>(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data)) {
                Ok(cfg) => reg.specs.extend(cfg.mcp_servers),
                Err(e) => reg.config_errors.push(format!("{}: {e} — ignoring that file", path.display())),
            }
        }
        reg.specs.retain(|_, s| !s.disabled);
        let jobs = reg.specs.iter().map(|(name, spec)| {
            let (name, spec, cwd) = (name.clone(), spec.clone(), workspace.to_path_buf());
            async move {
                let r = connect(&name, &spec, &cwd).await;
                (name, r)
            }
        });
        for (name, result) in futures_util::future::join_all(jobs).await {
            match result {
                Err(e) => {
                    reg.failed.insert(name, e);
                }
                Ok((conn, tools)) => {
                    for t in tools {
                        let Some(tool) = t["name"].as_str() else { continue };
                        let exposed = exposed_name(&name, tool);
                        let desc = t["description"].as_str().filter(|d| !d.is_empty()).map(str::to_string).unwrap_or_else(|| format!("MCP tool {tool:?}"));
                        let mut params = t["inputSchema"].clone();
                        if !params.is_object() {
                            params = json!({ "type": "object", "properties": {} });
                        }
                        reg.schema.push(json!({ "type": "function", "function": { "name": exposed, "description": format!("[mcp:{name}] {desc}"), "parameters": params } }));
                        reg.tools.insert(exposed, Tool { server: name.clone(), name: tool.to_string() });
                    }
                    reg.conns.insert(name, Arc::new(conn));
                }
            }
        }
        reg.schema.sort_by(|a, b| a["function"]["name"].as_str().cmp(&b["function"]["name"].as_str()));
        reg
    }

    pub fn definitions(&self) -> &[Value] {
        &self.schema
    }

    pub fn has(&self, exposed: &str) -> bool {
        self.tools.contains_key(exposed)
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    pub fn servers_with_tools(&self) -> Vec<String> {
        let mut s: Vec<String> = self.tools.values().map(|t| t.server.clone()).collect();
        s.dedup();
        s.sort();
        s.dedup();
        s
    }

    /// (name, ok, detail) per configured server.
    pub fn status(&self) -> Vec<(String, bool, String)> {
        self.specs
            .keys()
            .map(|name| match self.failed.get(name) {
                Some(e) => (name.clone(), false, e.clone()),
                None => {
                    let n = self.tools.values().filter(|t| &t.server == name).count();
                    (name.clone(), true, format!("{n} tools"))
                }
            })
            .collect()
    }

    pub async fn call(&self, exposed: &str, args: &Value) -> Result<String, String> {
        let tool = self.tools.get(exposed).ok_or_else(|| format!("Unknown MCP tool {exposed}."))?;
        let conn = self.conns.get(&tool.server).ok_or("That MCP server is not connected.")?.clone();
        let spec = &self.specs[&tool.server];
        let timeout = Duration::from_secs(if spec.timeout > 0 { spec.timeout } else { CALL_TIMEOUT });
        let args = if args.is_object() { args.clone() } else { json!({}) };
        let res = conn.request("tools/call", json!({ "name": tool.name, "arguments": args }), timeout).await?;
        let mut out = String::new();
        let blocks = res["content"].as_array().cloned().unwrap_or_default();
        for b in &blocks {
            if let Some(t) = b["text"].as_str() {
                out.push_str(t);
                out.push('\n');
            }
        }
        let mut out = out.trim_end().to_string();
        if out.is_empty() {
            out = if res["structuredContent"].is_null() {
                format!("[{} content block(s) returned]", blocks.len())
            } else {
                res["structuredContent"].to_string()
            };
        }
        let out = crate::tools::clip(out, MAX_RESULT);
        if res["isError"].as_bool() == Some(true) {
            Err(out)
        } else {
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(exposed_name("git-hub", "create.issue"), "mcp_git_hub_create_issue");
        assert_eq!(exposed_name(&"a".repeat(80), "b").len(), 64);
    }
}
