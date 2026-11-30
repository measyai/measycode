//! Files measy keeps between runs, all under ~/.measycode.
//!
//! credentials.json  the sign-in (same shape as measy 1.x, so an upgrade keeps it)
//! settings.json     defaults the user picked: model, approval mode, effort
//! state.json        bookkeeping: when updates were last checked
//! sessions/         saved conversations, one folder per workspace
//! config.json       MCP servers (read by mcp.rs)
//!
//! Everything lives outside the workspace on purpose: the agent edits files
//! there, and a credential inside a repo is one `git add -A` from published.

use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn dir() -> PathBuf {
    home().join(".measycode")
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let data = std::fs::read(path).ok()?;
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data);
    serde_json::from_slice(data).ok()
}

/// Written to a temp file and renamed, so an interrupted write cannot leave a
/// half-file behind. Owner-only on unix: some of these hold a live key.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path.parent().ok_or("bad path")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let data = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    write_private(&tmp, &data).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("save {}: {e}", path.display())
    })
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

/// Defaults the user chose. Every field is optional so an empty or missing
/// file means "use the built-in defaults".
#[derive(Default, Serialize, Deserialize, Clone)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_thinking: Option<bool>,
    /// "off" turns the daily update check off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates: Option<String>,
}

impl Settings {
    pub fn path() -> PathBuf {
        dir().join("settings.json")
    }
    pub fn load() -> Self {
        read_json(&Self::path()).unwrap_or_default()
    }
    pub fn save(&self) -> Result<(), String> {
        write_json(&Self::path(), self)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub update_checked_at: i64,
    #[serde(default)]
    pub latest_version: String,
}

impl State {
    pub fn path() -> PathBuf {
        dir().join("state.json")
    }
    pub fn load() -> Self {
        read_json(&Self::path()).unwrap_or_default()
    }
    pub fn save(&self) {
        let _ = write_json(&Self::path(), self);
    }
}

/// Reads KEY=value lines from a .env file into the environment. A variable
/// already set wins, so an explicit export still overrides the file.
pub fn load_env(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        // Only the variables measy itself reads: a project's .env is full of
        // secrets that have no business in the agent's process environment,
        // where every command it runs would inherit them.
        if !key.starts_with("MEASYAI_") && !key.starts_with("MEASY_") {
            continue;
        }
        if std::env::var_os(key).is_some() {
            continue;
        }
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        std::env::set_var(key, value);
    }
}
