//! `measy -p "task"`: one turn without a terminal UI, for scripts and CI.
//!
//! --output text         the final answer on stdout (default)
//! --output json         one JSON object with the answer and stats
//! --output stream-json  the -jsonl events as they happen
//!
//! Anything that needs a yes is refused unless the mode allows it (--auto).
//! Progress goes to stderr with --verbose.

use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tokio::sync::watch;

use crate::agent::{Agent, Event, Sink, TurnOptions};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Text,
    Json,
    StreamJson,
}

impl Output {
    pub fn parse(s: &str) -> Option<Output> {
        Some(match s {
            "text" => Output::Text,
            "json" => Output::Json,
            "stream-json" | "jsonl" => Output::StreamJson,
            _ => return None,
        })
    }
}

struct Progress {
    verbose: bool,
    tokens: std::sync::Mutex<u64>,
}

impl Sink for Progress {
    fn send(&self, e: Event) {
        if let Event::TurnEnd { tokens, .. } = &e {
            *self.tokens.lock().unwrap() = *tokens;
        }
        if !self.verbose {
            return;
        }
        let line = match e {
            Event::Tool { title, arg, .. } => format!("● {title}({arg})"),
            Event::ToolResult { ok, summary, .. } => format!("  ⎿ {}{summary}", if ok { "" } else { "✗ " }),
            Event::Notice(t) => format!("· {t}"),
            _ => return,
        };
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

pub async fn run(mut agent: Agent, prompt: String, images: Vec<crate::image::Image>, output: Output, verbose: bool) -> i32 {
    agent.approvals = None;
    let progress = Arc::new(Progress { verbose, tokens: Default::default() });
    agent.sink = match output {
        Output::StreamJson => Arc::new(crate::jsonl::JsonSink { thinking: Arc::new(true.into()) }),
        _ => progress.clone(),
    };
    let started = Instant::now();
    let before = agent.session.messages.len();
    let (_stop_tx, stop_rx) = watch::channel(false);
    let result = agent.turn(&prompt, TurnOptions { effort: None, images }, stop_rx).await;
    let answer = agent.session.messages[before..]
        .iter()
        .rev()
        .filter(|m| m["role"] == "assistant")
        .filter_map(|m| m["content"].as_str())
        .find(|c| !c.trim().is_empty())
        .unwrap_or("")
        .to_string();
    let tokens = *progress.tokens.lock().unwrap();
    match output {
        Output::Text => match &result {
            Ok(()) => println!("{answer}"),
            Err(e) => eprintln!("error: {e}"),
        },
        Output::Json => {
            let v = json!({
                "type": "result",
                "is_error": result.is_err(),
                "result": answer,
                "error": result.as_ref().err(),
                "session_id": agent.session.id,
                "model": agent.model,
                "duration_ms": started.elapsed().as_millis() as u64,
                "tokens": tokens,
            });
            println!("{v}");
        }
        Output::StreamJson => {
            crate::jsonl::emit(json!({ "kind": "result", "is_error": result.is_err(), "text": answer, "session_id": agent.session.id }));
        }
    }
    if result.is_err() {
        1
    } else {
        0
    }
}
