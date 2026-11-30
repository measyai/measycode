//! Saved conversations: ~/.measycode/sessions/<workspace-hash>/<id>.json.
//! One folder per workspace, so `measy -c` resumes what happened *here*.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize, Clone)]
pub struct Session {
    pub id: String,
    pub workspace: String,
    pub model: String,
    pub created: i64,
    pub updated: i64,
    #[serde(default)]
    pub title: String,
    /// Without the system prompt; that is rebuilt on resume.
    #[serde(default)]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub tokens: u64,
}

pub struct Summary {
    pub id: String,
    pub title: String,
    pub updated: i64,
    pub turns: usize,
}

fn folder(workspace: &Path) -> PathBuf {
    let key = workspace.to_string_lossy();
    let key = if cfg!(windows) { key.to_lowercase() } else { key.into_owned() };
    let hash = Sha256::digest(key.as_bytes());
    let name: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    crate::config::dir().join("sessions").join(name)
}

impl Session {
    pub fn new(workspace: &Path, model: &str) -> Self {
        let now = chrono::Utc::now().timestamp();
        Session {
            id: chrono::Local::now().format("%Y%m%d-%H%M%S").to_string() + "-" + &uuid::Uuid::new_v4().simple().to_string()[..6],
            workspace: workspace.display().to_string(),
            model: model.to_string(),
            created: now,
            updated: now,
            title: String::new(),
            messages: Vec::new(),
            tokens: 0,
        }
    }

    pub fn save(&mut self) {
        if self.messages.is_empty() {
            return;
        }
        if self.title.is_empty() {
            if let Some(first) = self.messages.iter().find(|m| m["role"] == "user").map(|m| crate::image::text_of(&m["content"])) {
                self.title = first.lines().next().unwrap_or("").chars().take(80).collect();
            }
        }
        self.updated = chrono::Utc::now().timestamp();
        let path = folder(Path::new(&self.workspace)).join(format!("{}.json", self.id));
        let _ = crate::config::write_json(&path, self);
    }

    pub fn load(workspace: &Path, id: &str) -> Option<Session> {
        let dir = folder(workspace);
        let exact = dir.join(format!("{id}.json"));
        if exact.is_file() {
            return crate::config::read_json(&exact);
        }
        // A unique prefix is enough.
        let matches: Vec<PathBuf> = std::fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_stem().is_some_and(|s| s.to_string_lossy().starts_with(id)))
            .collect();
        if matches.len() == 1 {
            crate::config::read_json(&matches[0])
        } else {
            None
        }
    }

    pub fn latest(workspace: &Path) -> Option<Session> {
        let first = list(workspace).into_iter().next()?;
        Session::load(workspace, &first.id)
    }

    pub fn user_turns(&self) -> usize {
        self.messages.iter().filter(|m| m["role"] == "user").count()
    }
}

/// Newest first.
pub fn list(workspace: &Path) -> Vec<Summary> {
    let Ok(entries) = std::fs::read_dir(folder(workspace)) else { return Vec::new() };
    let mut out: Vec<Summary> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| crate::config::read_json::<Session>(&e.path()))
        .map(|s| Summary { turns: s.user_turns(), id: s.id, title: s.title, updated: s.updated })
        .collect();
    out.sort_by(|a, b| b.updated.cmp(&a.updated));
    out
}

pub fn ago(ts: i64) -> String {
    let secs = chrono::Utc::now().timestamp() - ts;
    match secs {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}
