//! The agent loop: send the conversation, run the tools the model asks for,
//! repeat until it answers without tools. Front ends (terminal, JSON lines,
//! print mode) only differ in how they show `Event`s and answer approvals.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::api::{self, ChatRequest, Delta, Reply};
use crate::auth::Credentials;
use crate::mcp;
use crate::prompt;
use crate::session::Session;
use crate::tools::{self, Kind};

const RETRY_WAITS: [u64; 3] = [2, 5, 12];
const EMPTY_RETRIES: usize = 3;
const EMPTY_NUDGES: usize = 2;
const NUDGE: &str = "Continue the task. If a tool failed (missing file, bad path, etc.), use list_files/read_file with correct paths and keep going — do not stop.";
const HISTORY_CHARS: usize = 400_000;

const MAX_SUBAGENTS: usize = 6;
const PARALLEL_SUBAGENTS: usize = 3;
const SUBAGENT_STEPS: usize = 15;
const SUBAGENT_CALLS_PER_STEP: usize = 8;
const SUBAGENTS_PER_TURN: usize = 12;
const SUBAGENT_REPORT_CHARS: usize = 8000;

// ── modes ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Asks before every action, including reads.
    Safe,
    /// Reads freely, asks before any change. The default.
    Balanced,
    /// Edits files freely, asks before commands.
    Edits,
    /// Never asks.
    Developer,
    /// Read-only: looks around and writes a plan.
    Plan,
}

impl Mode {
    pub const ALL: [Mode; 5] = [Mode::Balanced, Mode::Edits, Mode::Developer, Mode::Plan, Mode::Safe];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Safe => "Safe",
            Mode::Balanced => "Balanced",
            Mode::Edits => "Auto-edit",
            Mode::Developer => "Developer",
            Mode::Plan => "Plan",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Mode::Safe => "ask before every action, including reads",
            Mode::Balanced => "read freely · ask before any change",
            Mode::Edits => "edit files freely · ask before commands",
            Mode::Developer => "full workspace access · never asks",
            Mode::Plan => "read-only · writes a plan, changes nothing",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        Some(match s.trim().to_lowercase().as_str() {
            "1" | "safe" => Mode::Safe,
            "2" | "balanced" | "default" => Mode::Balanced,
            "3" | "edits" | "auto-edit" | "autoedit" | "accept-edits" => Mode::Edits,
            "4" | "developer" | "dev" | "full" | "auto" | "yolo" => Mode::Developer,
            "5" | "plan" => Mode::Plan,
            _ => return None,
        })
    }

    fn id(self) -> u8 {
        self as u8
    }

    fn from_id(n: u8) -> Mode {
        [Mode::Safe, Mode::Balanced, Mode::Edits, Mode::Developer, Mode::Plan][n as usize % 5]
    }

    pub fn next(self) -> Mode {
        let i = Mode::ALL.iter().position(|m| *m == self).unwrap_or(0);
        Mode::ALL[(i + 1) % Mode::ALL.len()]
    }
}

/// Shared so the front end can switch modes while a turn runs (Shift+Tab).
#[derive(Clone)]
pub struct ModeCell(Arc<AtomicU8>);

impl ModeCell {
    pub fn new(m: Mode) -> Self {
        ModeCell(Arc::new(AtomicU8::new(m.id())))
    }
    pub fn get(&self) -> Mode {
        Mode::from_id(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, m: Mode) {
        self.0.store(m.id(), Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Effort {
    Low,
    Medium,
    High,
    Ultracode,
}

impl Effort {
    pub fn parse(s: &str) -> Option<Effort> {
        Some(match s.trim().to_lowercase().as_str() {
            "low" | "1" => Effort::Low,
            "medium" | "med" | "2" => Effort::Medium,
            "high" | "3" | "ultrathink" => Effort::High,
            "ultracode" | "ultra" | "4" => Effort::Ultracode,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Ultracode => "ultracode",
        }
    }
    fn api(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High | Effort::Ultracode => "high",
        }
    }
}

// ── what front ends see ───────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub enum Event {
    /// The model is working; the label says on what.
    Busy(String),
    Text(String),
    Reasoning(String),
    /// A tool starts. `id` ties body and result to it (sub-agents run in parallel).
    Tool { id: String, title: String, arg: String },
    ToolBody { text: String, max_lines: usize },
    ToolDiff { old: String, new: String },
    ToolResult { id: String, ok: bool, summary: String },
    Notice(String),
    TurnEnd { millis: u128, tokens: u64 },
}

pub trait Sink: Send + Sync {
    fn send(&self, e: Event);
}

#[derive(Debug)]
pub enum Answer {
    Yes,
    /// Yes, and stop asking for this kind of action this session.
    Always,
    /// No, with what to tell the model instead.
    No(Option<String>),
}

pub struct ApprovalRequest {
    pub title: String,
    pub detail: String,
    /// What "always" will allow, shown on the option.
    pub always_label: String,
    pub reply: oneshot::Sender<Answer>,
}

// ── the agent ─────────────────────────────────────────────────────────────

pub struct Agent {
    pub creds: Option<Credentials>,
    pub model: String,
    pub root: PathBuf,
    pub mode: ModeCell,
    pub effort: Effort,
    pub mcp: Arc<mcp::Registry>,
    pub session: Session,
    pub sink: Arc<dyn Sink>,
    /// None in print mode: anything that needs a yes is refused.
    pub approvals: Option<mpsc::Sender<ApprovalRequest>>,
    known: HashSet<String>,
    /// The mode the previous turn ran in, to tell the model when it changed.
    last_mode: Option<Mode>,
    allowed_programs: HashSet<String>,
    allowed_tools: HashSet<String>,
    allowed_secrets: HashSet<String>,
}

pub struct TurnOptions {
    pub effort: Option<Effort>,
    pub images: Vec<crate::image::Image>,
}

impl Agent {
    pub fn new(creds: Option<Credentials>, model: String, root: PathBuf, mode: Mode, effort: Effort, mcp: Arc<mcp::Registry>, sink: Arc<dyn Sink>) -> Self {
        let session = Session::new(&root, &model);
        Agent {
            creds,
            model,
            root,
            mode: ModeCell::new(mode),
            effort,
            mcp,
            session,
            sink,
            approvals: None,
            known: HashSet::new(),
            last_mode: None,
            allowed_programs: HashSet::new(),
            allowed_tools: HashSet::new(),
            allowed_secrets: HashSet::new(),
        }
    }

    pub fn reset(&mut self) {
        self.session = Session::new(&self.root, &self.model);
        self.known.clear();
        self.last_mode = None;
    }

    pub fn resume(&mut self, session: Session) {
        self.known.clear();
        for m in &session.messages {
            for call in m["tool_calls"].as_array().into_iter().flatten() {
                let args: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or("")).unwrap_or(Value::Null);
                if let Some(p) = args["path"].as_str() {
                    if let Some(k) = file_key(&self.root, p) {
                        self.known.insert(k);
                    }
                }
            }
        }
        if !session.model.is_empty() {
            self.model = session.model.clone();
        }
        self.session = session;
    }

    fn emit(&self, e: Event) {
        self.sink.send(e);
    }

    /// One user message, run to completion.
    pub async fn turn(&mut self, input: &str, opts: TurnOptions, mut stop: watch::Receiver<bool>) -> Result<(), String> {
        let creds = self.creds.clone().ok_or("Not signed in — /login")?;
        let effort = opts.effort.unwrap_or(self.effort);
        let started = Instant::now();
        let mut tokens = 0u64;
        let mut spawned = 0usize;
        // The mode can change between messages (Shift+Tab). The history still
        // shows the old one, so say so, or the model keeps acting on it.
        let mode = self.mode.get();
        let content = match self.last_mode {
            Some(prev) if prev != mode && !self.session.messages.is_empty() => {
                format!("[MeasyCode: the approval mode is now {} ({}). Earlier messages may reflect another mode; this one applies now.]

{input}", mode.name(), mode.blurb())
            }
            _ => input.to_string(),
        };
        self.last_mode = Some(mode);
        self.session.messages.push(json!({ "role": "user", "content": crate::image::content(&content, &opts.images) }));
        // Images go with every request; only the newest few stay attached.
        crate::image::drop_old(&mut self.session.messages, 4);
        self.session.model = self.model.clone();

        let mut empty = 0usize;
        let mut nudges = 0usize;
        let ultracode = effort == Effort::Ultracode;
        // Built once per turn (and again when memory or the mode changes), so
        // the prefix stays identical between steps and caches well.
        let mut system_for: Option<(bool, usize)> = None;
        let mut system = String::new();
        let result = loop {
            let plan = self.mode.get() == Mode::Plan;
            let memory_len = std::fs::metadata(tools::memory_path(&self.root)).map(|m| m.len() as usize).unwrap_or(0);
            if system_for != Some((plan, memory_len)) {
                system = prompt::system(&self.root, ultracode, plan);
                system_for = Some((plan, memory_len));
            }
            trim_history(&mut self.session.messages);
            let mut messages = vec![json!({ "role": "system", "content": system.clone() })];
            messages.extend(self.session.messages.iter().cloned());
            let mut defs = tools::definitions(plan, ultracode);
            if !plan {
                defs.extend(self.mcp.definitions().iter().cloned());
            }
            let defs = Value::Array(defs);

            self.emit(Event::Busy(if effort >= Effort::High { "Thinking hard".into() } else { "Thinking".into() }));
            let reply = match self.complete(&creds, &messages, &defs, effort.api(), &mut stop, true).await {
                Ok(Some(r)) => r,
                Ok(None) => {
                    self.emit(Event::Notice("Interrupted — what should MeasyCode do instead?".into()));
                    break Ok(());
                }
                Err(e) => break Err(e),
            };
            tokens += reply.tokens;

            if !reply.content.is_empty() || !reply.tool_calls.is_empty() {
                let mut m = json!({ "role": "assistant", "content": reply.content });
                if !reply.tool_calls.is_empty() {
                    m["tool_calls"] = json!(reply.tool_calls);
                }
                self.session.messages.push(m);
            }

            if reply.tool_calls.is_empty() {
                if reply.content.trim().is_empty() {
                    // The provider sometimes ends a generation with nothing.
                    // Retrying the same history is the only recovery.
                    if empty < EMPTY_RETRIES {
                        empty += 1;
                        self.emit(Event::Notice(format!("Empty reply ({}), retry {empty}/{EMPTY_RETRIES}", reason(&reply))));
                        tokio::time::sleep(Duration::from_secs(empty as u64)).await;
                        continue;
                    }
                    if nudges < EMPTY_NUDGES {
                        nudges += 1;
                        empty = 0;
                        self.emit(Event::Notice(format!("The model returned nothing — nudging it to continue ({nudges}/{EMPTY_NUDGES})")));
                        self.session.messages.push(json!({ "role": "user", "content": NUDGE }));
                        continue;
                    }
                    self.emit(Event::Notice("The model stopped responding — send another message to continue.".into()));
                }
                break Ok(());
            }
            empty = 0;

            let mut agents_used = false;
            for call in &reply.tool_calls {
                let id = call["id"].as_str().unwrap_or("").to_string();
                let name = call["function"]["name"].as_str().unwrap_or("").to_string();
                let output = if *stop.borrow() {
                    "Not run: the user interrupted.".to_string()
                } else {
                    match tool_arguments(call["function"]["arguments"].as_str().unwrap_or(""), &reply.finish_reason) {
                        Err(msg) => {
                            self.emit(Event::Tool { id: id.clone(), title: name.clone(), arg: String::new() });
                            self.emit(Event::ToolResult { id: id.clone(), ok: false, summary: "arguments were not valid JSON".into() });
                            msg
                        }
                        Ok(args) => {
                            if name == "spawn_agents" {
                                if agents_used {
                                    "Not run: only one spawn_agents call per reply. Put all agents into one call.".to_string()
                                } else {
                                    agents_used = true;
                                    self.spawn_agents(&creds, &id, &args, &mut spawned, &stop).await
                                }
                            } else {
                                self.run_tool(&id, &name, &args, &mut stop).await
                            }
                        }
                    }
                };
                self.session.messages.push(json!({ "role": "tool", "tool_call_id": id, "name": name, "content": output }));
            }
            self.session.save();
            if *stop.borrow() {
                self.emit(Event::Notice("Interrupted — what should MeasyCode do instead?".into()));
                break Ok(());
            }
        };
        self.session.tokens += tokens;
        self.session.save();
        self.emit(Event::TurnEnd { millis: started.elapsed().as_millis(), tokens });
        result
    }

    /// One model call with retries for failures that may pass.
    async fn complete(&self, creds: &Credentials, messages: &[Value], defs: &Value, effort: &str, stop: &mut watch::Receiver<bool>, visible: bool) -> Result<Option<Reply>, String> {
        let root = creds.root();
        let req = ChatRequest { root: &root, token: creds.token(), model: &self.model, messages, tools: defs, effort };
        let mut attempt = 0;
        loop {
            let sink = self.sink.clone();
            let result = api::chat(&req, stop, |d| {
                if visible {
                    match d {
                        Delta::Text(t) => sink.send(Event::Text(t.to_string())),
                        Delta::Reasoning(t) => sink.send(Event::Reasoning(t.to_string())),
                    }
                }
            })
            .await;
            let err = match result {
                Ok(r) => return Ok(r),
                Err(e) => e,
            };
            let Some(&wait) = RETRY_WAITS.get(attempt).filter(|_| err.transient()) else {
                return Err(friendly(&err));
            };
            attempt += 1;
            if visible {
                self.emit(Event::Notice(format!("{} — retrying in {wait}s ({attempt}/{})", err.message, RETRY_WAITS.len())));
            }
            tokio::select! {
                _ = stop.changed() => return Ok(None),
                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
            }
        }
    }

    async fn ask(&self, title: String, detail: String, always_label: String) -> Answer {
        let Some(tx) = &self.approvals else {
            return Answer::No(Some("This needs the user's approval, which is not available in non-interactive mode. Rerun with --auto (or -m developer) to allow it.".into()));
        };
        let (reply, rx) = oneshot::channel();
        if tx.send(ApprovalRequest { title, detail, always_label, reply }).await.is_err() {
            return Answer::No(None);
        }
        rx.await.unwrap_or(Answer::No(None))
    }

    /// Whether `name` with `args` may run, asking if the mode says so.
    async fn permit(&mut self, kind: Kind, name: &str, args: &Value, title: &str, detail: &str) -> Result<(), String> {
        let mode = self.mode.get();
        let secret = matches!(name, "read_file") && tools::is_secret(&self.root, args["path"].as_str().unwrap_or(""));
        let program = command_program(args["command"].as_str().unwrap_or(""));
        let free = match kind {
            Kind::Memory | Kind::Agents => true,
            Kind::Read if secret => mode == Mode::Developer || self.allowed_secrets.contains(args["path"].as_str().unwrap_or("")),
            Kind::Read | Kind::Web => mode != Mode::Safe,
            Kind::Edit => matches!(mode, Mode::Edits | Mode::Developer),
            Kind::Command => mode == Mode::Developer || (!program.is_empty() && self.allowed_programs.contains(&program)),
            Kind::External => mode == Mode::Developer || self.allowed_tools.contains(name),
        };
        if mode == Mode::Plan && matches!(kind, Kind::Edit | Kind::Command | Kind::External | Kind::Memory) {
            return Err("Not run: plan mode is on, nothing may be changed. Finish the plan instead.".into());
        }
        if free {
            return Ok(());
        }
        let always = match kind {
            Kind::Edit => "Yes, allow all edits this session".to_string(),
            Kind::Command if !program.is_empty() => format!("Yes, and don't ask again for `{program}` commands"),
            Kind::External => format!("Yes, and don't ask again for {name}"),
            Kind::Read if secret => "Yes, and allow this file this session".to_string(),
            _ => "Yes, and don't ask again this session (Developer mode)".to_string(),
        };
        match self.ask(title.to_string(), detail.to_string(), always).await {
            Answer::Yes => Ok(()),
            Answer::Always => {
                match kind {
                    Kind::Edit => self.mode.set(Mode::Edits),
                    Kind::Command if !program.is_empty() => {
                        self.allowed_programs.insert(program);
                    }
                    Kind::External => {
                        self.allowed_tools.insert(name.to_string());
                    }
                    Kind::Read if secret => {
                        self.allowed_secrets.insert(args["path"].as_str().unwrap_or("").to_string());
                    }
                    _ => self.mode.set(Mode::Developer),
                }
                Ok(())
            }
            Answer::No(Some(why)) => Err(format!("The user declined this. Their instructions: {why}")),
            Answer::No(None) => Err("The user declined this action. Ask what they want instead, or try another approach.".into()),
        }
    }

    async fn run_tool(&mut self, id: &str, name: &str, args: &Value, stop: &mut watch::Receiver<bool>) -> String {
        let kind = if self.mcp.has(name) { Kind::External } else { tools::kind(name) };
        if kind == Kind::External && !self.mcp.has(name) {
            return format!("There is no tool called {name}.");
        }
        let s = |k: &str| args[k].as_str().unwrap_or("").to_string();
        let (title, arg) = display(name, args);
        self.emit(Event::Tool { id: id.into(), title: title.clone(), arg: arg.clone() });

        // Files are read before they are changed, so edits are made against
        // what is really there.
        if matches!(name, "write_file" | "edit_file") {
            if let Ok(real) = tools::resolve(&self.root, &s("path")) {
                if real.exists() && file_key(&self.root, &s("path")).is_some_and(|k| !self.known.contains(&k)) {
                    let msg = format!("Not run: read {} with read_file before changing it.", s("path"));
                    self.emit(Event::ToolResult { id: id.into(), ok: false, summary: "read the file first".into() });
                    return msg;
                }
            }
        }

        // Show what will change before asking.
        let detail = match name {
            "write_file" => {
                let content = s("content");
                self.emit(Event::ToolBody { text: content.clone(), max_lines: 12 });
                format!("{} ({} lines)", s("path"), content.lines().count())
            }
            "edit_file" => match tools::edit_plan(&self.root, args) {
                Ok(_) => {
                    self.emit(Event::ToolDiff { old: s("old_text"), new: s("new_text") });
                    s("path")
                }
                Err(e) => {
                    self.emit(Event::ToolResult { id: id.into(), ok: false, summary: first_line(&e) });
                    return e;
                }
            },
            "run_command" => s("command"),
            _ if kind == Kind::External => compact(&args.to_string(), 400),
            _ => arg.clone(),
        };
        if let Err(msg) = self.permit(kind, name, args, &format!("{title}({})", ellipsis(&arg, 80)), &detail).await {
            self.emit(Event::ToolResult { id: id.into(), ok: false, summary: if msg.starts_with("The user") { "declined".into() } else { first_line(&msg) } });
            return msg;
        }

        let result = match name {
            "list_files" | "read_file" | "search" => tools::run_read(&self.root, name, args).await,
            "write_file" => tools::write_file(&self.root, args),
            "edit_file" => tools::edit_file(&self.root, args),
            "run_command" => {
                self.emit(Event::Busy("Running".into()));
                tools::run_command(&self.root, &s("command"), stop).await
            }
            "web_search" => {
                self.emit(Event::Busy("Searching".into()));
                crate::web::search(&s("query")).await.map(|hits| {
                    let shown: Vec<String> = hits.iter().map(|h| format!("{}\n  {}", h.title, h.url)).collect();
                    self.emit(Event::ToolBody { text: shown.join("\n"), max_lines: 6 });
                    crate::web::format_hits(&s("query"), &hits)
                })
            }
            "web_fetch" => {
                self.emit(Event::Busy("Fetching".into()));
                crate::web::fetch(&s("url")).await
            }
            "remember" => tools::remember(&self.root, &s("note")),
            _ if kind == Kind::External => {
                self.emit(Event::Busy("Waiting for MCP".into()));
                self.mcp.call(name, args).await
            }
            other => Err(format!("There is no tool called {other}.")),
        };

        match &result {
            Ok(out) => {
                if matches!(name, "read_file" | "write_file" | "edit_file") {
                    if let Some(k) = file_key(&self.root, &s("path")) {
                        self.known.insert(k);
                    }
                }
                let summary = summarize(name, args, out);
                self.emit(Event::ToolResult { id: id.into(), ok: true, summary });
                match name {
                    "run_command" => self.emit(Event::ToolBody { text: out.split_once('\n').map(|x| x.1).unwrap_or("").to_string(), max_lines: 8 }),
                    "list_files" | "search" => self.emit(Event::ToolBody { text: out.clone(), max_lines: 4 }),
                    _ if kind == Kind::External => self.emit(Event::ToolBody { text: out.clone(), max_lines: 6 }),
                    _ => {}
                }
            }
            Err(e) => {
                let mut summary = first_line(e);
                if name == "run_command" {
                    summary = e.lines().last().unwrap_or("failed").trim_matches(['[', ']']).to_string();
                    self.emit(Event::ToolBody { text: e.clone(), max_lines: 8 });
                }
                self.emit(Event::ToolResult { id: id.into(), ok: false, summary });
            }
        }
        match result {
            Ok(out) => out,
            Err(e) => format!("Error: {e}"),
        }
    }

    // ── helper agents ─────────────────────────────────────────────────────

    async fn spawn_agents(&self, creds: &Credentials, parent: &str, args: &Value, spawned: &mut usize, stop: &watch::Receiver<bool>) -> String {
        let requests = match spawn_requests(args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if *spawned + requests.len() > SUBAGENTS_PER_TURN {
            return format!("Not run: at most {SUBAGENTS_PER_TURN} helper agents per turn ({} used). Finish the task yourself.", *spawned);
        }
        *spawned += requests.len();
        self.emit(Event::Tool { id: parent.into(), title: "Agents".into(), arg: format!("{} in parallel", requests.len()) });
        self.emit(Event::Busy(format!("{} agents working", requests.len())));
        let reports: Vec<(String, bool)> = futures_util::stream::iter(requests.into_iter().enumerate())
            .map(|(n, (label, task))| {
                let id = format!("{parent}:{}", n + 1);
                let stop = stop.clone();
                async move {
                    self.emit(Event::Tool { id: id.clone(), title: "Agent".into(), arg: label.clone() });
                    let (ok, text, steps) = self.subagent(creds, &task, stop).await;
                    let text = cut_chars(&text, SUBAGENT_REPORT_CHARS);
                    self.emit(Event::ToolResult { id: id.clone(), ok, summary: format!("{label} · {steps} steps") });
                    (format!("## {label}\n{text}"), ok)
                }
            })
            .buffered(PARALLEL_SUBAGENTS)
            .collect()
            .await;
        let ok = reports.iter().filter(|r| r.1).count();
        self.emit(Event::ToolResult { id: parent.into(), ok: ok > 0, summary: format!("{ok} of {} agents reported back", reports.len()) });
        reports.into_iter().map(|r| r.0).collect::<Vec<_>>().join("\n\n")
    }

    async fn subagent(&self, creds: &Credentials, task: &str, mut stop: watch::Receiver<bool>) -> (bool, String, usize) {
        let system = prompt::SUBAGENT.replace("{folder}", &self.root.display().to_string());
        let mut messages = vec![json!({ "role": "system", "content": system }), json!({ "role": "user", "content": task })];
        let defs = Value::Array(tools::definitions(true, false).into_iter().filter(|t| matches!(t["function"]["name"].as_str(), Some("list_files" | "read_file" | "search"))).collect());
        let mut last = String::new();
        for step in 1..=SUBAGENT_STEPS {
            trim_history(&mut messages);
            let reply = match self.complete(creds, &messages, &defs, "high", &mut stop, false).await {
                Ok(Some(r)) => r,
                Ok(None) => return (false, "Stopped.".into(), step),
                Err(e) if last.is_empty() => return (false, format!("[Failed: {e}]"), step),
                Err(e) => return (false, format!("{last}\n\n[Failed: {e}]"), step),
            };
            if !reply.content.trim().is_empty() {
                last = reply.content.clone();
            }
            let mut m = json!({ "role": "assistant", "content": reply.content });
            if !reply.tool_calls.is_empty() {
                m["tool_calls"] = json!(reply.tool_calls);
            }
            messages.push(m);
            if reply.tool_calls.is_empty() {
                return (true, last, step);
            }
            for (n, call) in reply.tool_calls.iter().enumerate() {
                let id = call["id"].as_str().unwrap_or("").to_string();
                let name = call["function"]["name"].as_str().unwrap_or("").to_string();
                let output = if n >= SUBAGENT_CALLS_PER_STEP {
                    format!("Not run: at most {SUBAGENT_CALLS_PER_STEP} tool calls per step.")
                } else {
                    match tool_arguments(call["function"]["arguments"].as_str().unwrap_or(""), &reply.finish_reason) {
                        Err(e) => e,
                        Ok(args) => match name.as_str() {
                            "read_file" if tools::is_secret(&self.root, args["path"].as_str().unwrap_or("")) => "Secret files are only read by the main agent with the user's OK.".into(),
                            "list_files" | "read_file" | "search" => tools::run_read(&self.root, &name, &args).await.unwrap_or_else(|e| format!("Error: {e}")),
                            other => format!("Helpers can only use list_files, read_file and search, not {other}."),
                        },
                    }
                };
                messages.push(json!({ "role": "tool", "tool_call_id": id, "name": name, "content": output }));
            }
        }
        let note = format!("[Stopped after {SUBAGENT_STEPS} steps; this may be incomplete.]");
        (true, if last.is_empty() { note } else { format!("{last}\n\n{note}") }, SUBAGENT_STEPS)
    }
}

// ── helpers ───────────────────────────────────────────────────────────────

fn reason(r: &Reply) -> &str {
    if r.finish_reason.is_empty() {
        "no reason given"
    } else {
        &r.finish_reason
    }
}

fn friendly(e: &api::ApiError) -> String {
    match (e.status, e.code.as_str()) {
        (401, _) => "Your sign-in is no longer valid — run /login.".into(),
        (_, "model_not_in_plan") | (_, "plan_required") | (_, "code_plan_required") => format!("{} (see measyai.com/app/settings/plan)", e.message),
        (429, _) | (_, "usage_limit_reached") => format!("{} — /usage shows when it resets.", e.message),
        _ => e.message.clone(),
    }
}

fn file_key(root: &Path, path: &str) -> Option<String> {
    let real = tools::resolve(root, path).ok()?;
    let key = real.to_string_lossy().replace('\\', "/");
    Some(if cfg!(windows) { key.to_lowercase() } else { key })
}

/// The program a command runs, for "don't ask again for `cargo`". Two words
/// for package managers, so allowing `npm test` does not allow `npm publish`.
pub fn command_program(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    let Some(first) = words.first() else { return String::new() };
    // Anything chained could hide a second program behind the first.
    if ["&&", "||", ";", "|", "`", "$(", ">", "<"].iter().any(|op| command.contains(op)) {
        return String::new();
    }
    let first = first.trim_start_matches(".\\").trim_start_matches("./").to_lowercase();
    match first.as_str() {
        "npm" | "pnpm" | "yarn" | "bun" | "cargo" | "go" | "dotnet" | "git" | "pip" | "python" | "python3" | "node" | "npx" | "gradle" | "./gradlew" | "mvn" | "docker" | "make" => {
            match words.get(1) {
                Some(sub) if !sub.starts_with('-') => format!("{first} {sub}"),
                _ => first,
            }
        }
        _ => first,
    }
}

fn tool_arguments(raw: &str, finish_reason: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.is_object() => Ok(v),
        _ => {
            let shown: String = raw.chars().take(200).collect();
            let hint = if finish_reason == "length" {
                " Your reply hit the output limit and the call was cut off; send it again with less content, for example edit_file with a small old_text instead of write_file with the whole file."
            } else {
                " Send the call again with the arguments as one JSON object."
            };
            Err(format!("The arguments for this call were not valid JSON, so nothing was run. They began: {shown}{hint}"))
        }
    }
}

fn spawn_requests(args: &Value) -> Result<Vec<(String, String)>, String> {
    let list = args["agents"].as_array().ok_or("Missing agents: give a list of {label, task}. Nothing was run.")?;
    if list.is_empty() || list.len() > MAX_SUBAGENTS {
        return Err(format!("Give between 1 and {MAX_SUBAGENTS} agents, not {}. Nothing was run.", list.len()));
    }
    let mut out = Vec::new();
    for (n, a) in list.iter().enumerate() {
        let label = a["label"].as_str().unwrap_or("").trim();
        let task = a["task"].as_str().unwrap_or("").trim();
        if label.is_empty() || task.is_empty() {
            return Err(format!("Agent {} needs a label and a task. Nothing was run.", n + 1));
        }
        out.push((label.chars().take(60).collect(), task.chars().take(4000).collect()));
    }
    Ok(out)
}

/// Keeps the conversation under the budget by blanking the oldest tool output.
fn trim_history(messages: &mut [Value]) {
    let total: usize = messages.iter().map(|m| m["content"].as_str().map_or(0, str::len) + m["tool_calls"].to_string().len()).sum();
    if total <= HISTORY_CHARS {
        return;
    }
    let mut excess = total - HISTORY_CHARS;
    let keep_from = messages.len().saturating_sub(8);
    for m in messages[..keep_from].iter_mut() {
        if excess == 0 {
            break;
        }
        if m["role"] == "tool" {
            let len = m["content"].as_str().map_or(0, str::len);
            if len > 200 {
                m["content"] = json!("[old tool output removed to save space]");
                excess = excess.saturating_sub(len);
            }
        }
    }
}

fn cut_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    format!("{}\n… [cut off]", text.chars().take(max).collect::<String>())
}

pub fn first_line(s: &str) -> String {
    ellipsis(s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim(), 100)
}

pub fn ellipsis(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>())
    }
}

fn compact(s: &str, max: usize) -> String {
    ellipsis(&s.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

/// The title and argument a tool call is shown with.
pub fn display(name: &str, args: &Value) -> (String, String) {
    let s = |k: &str| args[k].as_str().unwrap_or("").to_string();
    match name {
        "list_files" => ("List".into(), if s("path").is_empty() { ".".into() } else { s("path") }),
        "read_file" => {
            let mut a = s("path");
            if let (Some(from), to) = (args["start_line"].as_u64(), args["end_line"].as_u64()) {
                a.push_str(&format!(":{from}{}", to.map(|t| format!("-{t}")).unwrap_or_default()));
            }
            ("Read".into(), a)
        }
        "search" => ("Search".into(), format!("{}{}", s("pattern"), if s("glob").is_empty() { String::new() } else { format!(" in {}", s("glob")) })),
        "write_file" => ("Write".into(), s("path")),
        "edit_file" => ("Update".into(), s("path")),
        "run_command" => ("Run".into(), compact(&s("command"), 200)),
        "web_search" => ("Web Search".into(), s("query")),
        "web_fetch" => ("Fetch".into(), s("url")),
        "remember" => ("Remember".into(), first_line(&s("note"))),
        _ => {
            let pretty = name.strip_prefix("mcp_").unwrap_or(name).to_string();
            (pretty, compact(&args.to_string(), 120))
        }
    }
}

fn summarize(name: &str, args: &Value, out: &str) -> String {
    let n = out.lines().count();
    match name {
        "read_file" => format!("Read {n} lines"),
        "list_files" => {
            if out.starts_with("(empty") {
                "Empty folder".into()
            } else {
                format!("Found {n} entries")
            }
        }
        "search" => {
            if out == "No matches." {
                "No matches".into()
            } else {
                format!("Found {n} matches")
            }
        }
        "write_file" => format!("Wrote {} lines", args["content"].as_str().unwrap_or("").lines().count()),
        "edit_file" => {
            let (a, b) = (args["old_text"].as_str().unwrap_or("").lines().count(), args["new_text"].as_str().unwrap_or("").lines().count());
            format!("Changed {a} → {b} lines")
        }
        "run_command" => out.lines().next().unwrap_or("done").to_string(),
        "web_search" => format!("{} results", out.matches("\n   URL:").count()),
        "web_fetch" => format!("Fetched {:.1} KB", out.len() as f64 / 1024.0),
        "remember" => "Saved to project memory".into(),
        _ => format!("{} bytes returned", out.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs() {
        assert_eq!(command_program("cargo test --all"), "cargo test");
        assert_eq!(command_program("npm run build"), "npm run");
        assert_eq!(command_program("ls -la"), "ls");
        assert_eq!(command_program("cargo test && rm -rf /"), "");
        assert_eq!(command_program("go -v"), "go");
    }

    #[test]
    fn modes_cycle() {
        let mut m = Mode::Balanced;
        let mut seen = vec![];
        for _ in 0..5 {
            seen.push(m);
            m = m.next();
        }
        assert_eq!(m, Mode::Balanced);
        assert_eq!(seen.len(), 5);
        let cell = ModeCell::new(Mode::Plan);
        assert_eq!(cell.get(), Mode::Plan);
        cell.set(Mode::Edits);
        assert_eq!(cell.get(), Mode::Edits);
    }

    #[test]
    fn trims_old_tool_output() {
        let mut msgs: Vec<Value> = (0..20).map(|_| json!({ "role": "tool", "content": "x".repeat(30_000) })).collect();
        trim_history(&mut msgs);
        let total: usize = msgs.iter().map(|m| m["content"].as_str().unwrap().len()).sum();
        assert!(total <= HISTORY_CHARS + 30_000);
        assert_eq!(msgs[19]["content"].as_str().unwrap().len(), 30_000);
    }

    #[test]
    fn bad_arguments_explain_themselves() {
        assert!(tool_arguments("{\"path\": \"a", "length").unwrap_err().contains("output limit"));
        assert!(tool_arguments("", "").unwrap().is_object());
    }
}
