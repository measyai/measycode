//! `-jsonl`: one JSON object per line each way, for the VS Code extension and
//! the MeasyCode app. Same event and command names as measy 1.x, so both keep
//! working against the new binary.
//!
//! Out: ready | auth_required | auth_prompt | user | turn_start | delta |
//!      reasoning | tool_start | tool_body | tool_result | approval_request |
//!      turn_end | turn_stats | notice | error | usage_info | bye
//! In:  prompt | approval | model | auto | think | reset | login | logout |
//!      usage | stop

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{Agent, Answer, ApprovalRequest, Effort, Event, Mode, Sink, TurnOptions};
use crate::api;
use crate::auth;

static OUT: Mutex<()> = Mutex::new(());

pub fn emit(v: Value) {
    let _g = OUT.lock().unwrap();
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, &v);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

pub struct JsonSink {
    pub thinking: Arc<AtomicBool>,
}

impl Sink for JsonSink {
    fn send(&self, e: Event) {
        let v = match e {
            Event::Busy(_) => return,
            Event::Text(t) => json!({ "kind": "delta", "text": t, "auto": false }),
            Event::Reasoning(t) => {
                if !self.thinking.load(Ordering::Relaxed) {
                    return;
                }
                json!({ "kind": "reasoning", "text": t, "auto": false })
            }
            Event::Tool { title, arg, .. } => json!({ "kind": "tool_start", "name": title, "arg": arg, "auto": false }),
            Event::ToolBody { text, .. } => json!({ "kind": "tool_body", "text": text, "auto": false }),
            Event::ToolDiff { old, new } => {
                let mut t = String::new();
                for l in old.lines() {
                    t.push_str(&format!("- {l}\n"));
                }
                for l in new.lines() {
                    t.push_str(&format!("+ {l}\n"));
                }
                json!({ "kind": "tool_body", "text": t, "auto": false })
            }
            Event::ToolResult { ok, summary, .. } => json!({ "kind": "tool_result", "summary": summary, "ok": ok, "auto": false }),
            Event::Notice(t) => json!({ "kind": "notice", "text": t, "auto": false }),
            Event::TurnEnd { millis, tokens } => json!({ "kind": "turn_stats", "millis": millis as u64, "tokens": tokens, "auto": false }),
        };
        emit(v);
    }
}

fn developer(agent: &Agent) -> bool {
    agent.mode.get() == Mode::Developer
}

async fn ready(agent: &Agent) -> Value {
    let dir = agent.root.display().to_string();
    let Some(c) = &agent.creds else {
        return json!({ "kind": "auth_required", "dir": dir, "auto": developer(agent) });
    };
    let models: Vec<String> = api::models(&c.root(), c.token()).await.map(|m| m.into_iter().filter(|m| m.available).map(|m| m.id).collect()).unwrap_or_default();
    json!({ "kind": "ready", "model": agent.model, "models": models, "dir": dir, "auto": developer(agent),
        "account": c.label(), "project": c.project_name })
}

pub async fn run(mut agent: Agent, show_thinking: bool) {
    let thinking = Arc::new(AtomicBool::new(show_thinking));
    agent.sink = Arc::new(JsonSink { thinking: thinking.clone() });
    let (approve_tx, mut approve_rx) = mpsc::channel::<ApprovalRequest>(4);
    agent.approvals = Some(approve_tx);

    let (cmd_tx, mut commands) = mpsc::channel::<Value>(64);
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(v) => {
                    if cmd_tx.send(v).await.is_err() {
                        break;
                    }
                }
                Err(e) => emit(json!({ "kind": "error", "text": format!("bad command: {e}"), "auto": false })),
            }
        }
    });

    emit(ready(&agent).await);
    let mut queued: VecDeque<String> = VecDeque::new();
    let mut next_approval = 0u64;

    loop {
        let cmd = match queued.pop_front() {
            Some(text) => json!({ "kind": "prompt", "text": text }),
            None => match commands.recv().await {
                Some(c) => c,
                None => break,
            },
        };
        let kind = cmd["kind"].as_str().unwrap_or("");
        let text = cmd["text"].as_str().unwrap_or("").to_string();
        let allow = cmd["allow"].as_bool().unwrap_or(false);
        match kind {
            "prompt" => {
                if text.trim().is_empty() {
                    continue;
                }
                if agent.creds.is_none() {
                    emit(json!({ "kind": "auth_required", "text": "Sign in to continue.", "auto": developer(&agent) }));
                    continue;
                }
                let mut input = text.clone();
                let mut effort = None;
                let lower = input.to_lowercase();
                for (word, e) in [("ultracode", Effort::Ultracode), ("ultrathink", Effort::High)] {
                    if lower == word || lower.starts_with(&format!("{word} ")) {
                        input = input.chars().skip(word.chars().count()).collect::<String>().trim().to_string();
                        effort = Some(e);
                    }
                }
                let mut images = Vec::new();
                for item in cmd["images"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                    let r = match item.strip_prefix("data:").and_then(|d| d.split_once(";base64,")) {
                        Some((_, b64)) => {
                            use base64::Engine;
                            base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string()).and_then(|data| crate::image::from_bytes(data, "image".into()))
                        }
                        None => crate::image::from_path(&agent.root.join(item)),
                    };
                    match r {
                        Ok(img) if images.len() < crate::image::MAX_PER_MESSAGE => images.push(img),
                        Ok(_) => {}
                        Err(e) => emit(json!({ "kind": "notice", "text": format!("Not attached: {e}"), "auto": false })),
                    }
                }
                emit(json!({ "kind": "user", "text": input, "auto": developer(&agent) }));
                emit(json!({ "kind": "turn_start", "auto": developer(&agent) }));

                let (stop_tx, stop_rx) = watch::channel(false);
                let mode = agent.mode.clone();
                let mut pending: HashMap<u64, oneshot::Sender<Answer>> = HashMap::new();
                let result = {
                let fut = agent.turn(&input, TurnOptions { effort, images }, stop_rx);
                tokio::pin!(fut);
                loop {
                    tokio::select! {
                        r = &mut fut => break r,
                        Some(req) = approve_rx.recv() => {
                            next_approval += 1;
                            emit(json!({ "kind": "approval_request", "id": next_approval, "name": req.title, "text": req.detail, "auto": mode.get() == Mode::Developer }));
                            pending.insert(next_approval, req.reply);
                        }
                        c = commands.recv() => {
                            let Some(c) = c else { let _ = stop_tx.send(true); continue };
                            match c["kind"].as_str().unwrap_or("") {
                                "approval" => {
                                    let id = c["id"].as_u64().unwrap_or(0);
                                    if let Some(reply) = pending.remove(&id) {
                                        let ans = if c["always"].as_bool() == Some(true) {
                                            mode.set(Mode::Developer);
                                            Answer::Always
                                        } else if c["allow"].as_bool() == Some(true) {
                                            Answer::Yes
                                        } else {
                                            Answer::No(c["text"].as_str().filter(|t| !t.is_empty()).map(str::to_string))
                                        };
                                        let _ = reply.send(ans);
                                    }
                                }
                                "prompt" => if let Some(t) = c["text"].as_str() { queued.push_back(t.to_string()) },
                                "auto" => mode.set(if c["allow"].as_bool() == Some(true) { Mode::Developer } else { Mode::Balanced }),
                                "think" => thinking.store(c["allow"].as_bool() == Some(true), Ordering::Relaxed),
                                "stop" | "interrupt" => { let _ = stop_tx.send(true); }
                                _ => {}
                            }
                        }
                    }
                }
                };
                if let Err(e) = result {
                    emit(json!({ "kind": "error", "text": e, "auto": developer(&agent) }));
                }
                emit(json!({ "kind": "turn_end", "auto": developer(&agent) }));
            }
            "login" => {
                let r = auth::browser_login(|s| {
                    emit(json!({ "kind": "auth_prompt", "url": s.verification_uri, "code": s.user_code, "auto": false }));
                })
                .await;
                match r {
                    Ok(c) => {
                        agent.creds = Some(c);
                        emit(ready(&agent).await);
                    }
                    Err(e) => {
                        emit(json!({ "kind": "error", "text": e, "auto": false }));
                        emit(json!({ "kind": "auth_required", "auto": false }));
                    }
                }
            }
            "logout" => match auth::clear() {
                Ok(()) => {
                    agent.creds = None;
                    emit(json!({ "kind": "auth_required", "text": "Signed out.", "auto": developer(&agent) }));
                }
                Err(e) => emit(json!({ "kind": "error", "text": e, "auto": false })),
            },
            "model" => {
                if let Some(c) = &agent.creds {
                    if let Ok(models) = api::models(&c.root(), c.token()).await {
                        if let Some(m) = models.iter().find(|m| m.id == text || m.id.trim_start_matches("measyai/") == text) {
                            agent.model = m.id.clone();
                        }
                    }
                    emit(ready(&agent).await);
                } else {
                    emit(json!({ "kind": "auth_required", "auto": false }));
                }
            }
            "auto" => {
                agent.mode.set(if allow { Mode::Developer } else { Mode::Balanced });
                emit(json!({ "kind": "notice", "text": format!("approval mode {}", agent.mode.get().name()), "auto": developer(&agent) }));
            }
            "mode" => {
                if let Some(m) = Mode::parse(&text) {
                    agent.mode.set(m);
                    emit(json!({ "kind": "notice", "text": format!("approval mode {}", m.name()), "auto": developer(&agent) }));
                }
            }
            "effort" => {
                if let Some(e) = Effort::parse(&text) {
                    agent.effort = e;
                    emit(json!({ "kind": "notice", "text": format!("effort {}", e.name()), "auto": developer(&agent) }));
                }
            }
            "think" => {
                thinking.store(allow, Ordering::Relaxed);
                emit(json!({ "kind": "notice", "text": format!("thinking {}", if allow { "on" } else { "off" }), "auto": developer(&agent) }));
            }
            "reset" => {
                agent.reset();
                emit(json!({ "kind": "notice", "text": "context cleared", "auto": developer(&agent) }));
            }
            "usage" => {
                let Some(c) = agent.creds.clone() else {
                    emit(json!({ "kind": "auth_required", "auto": false }));
                    continue;
                };
                let model = agent.model.clone();
                tokio::spawn(async move {
                    match auth::identity(&c, Duration::from_secs(15)).await {
                        Ok(id) => {
                            let a = id.allowance(&model);
                            emit(json!({ "kind": "usage_info", "auto": false, "usage": {
                                "model": a.model, "limit": a.limit, "used": a.used, "remaining": a.remaining,
                                "window_hours": a.window_hours, "unlimited": a.unlimited, "unit": a.unit,
                                "reset_at": a.reset_at, "week_limit": a.week_limit, "week_used": a.week_used } }));
                        }
                        Err(e) => emit(json!({ "kind": "error", "text": e.message, "auto": false })),
                    }
                });
            }
            _ => {}
        }
    }
    emit(json!({ "kind": "bye", "auto": false }));
}
