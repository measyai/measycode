//! Signing in.
//!
//! browser  the device flow: measy asks the API for a pair of codes, shows the
//!          short one and waits while you approve it in a browser that is
//!          already signed in. What comes back is a session token that
//!          expires on its own and is revoked with every other session when
//!          the password changes.
//! paste    you already made an API key and would rather use that.
//!
//! measy never mints an API key: a key the user did not knowingly create is a
//! key they will not recognise and will not dare revoke.
//!
//! MEASYAI_API_KEY in the environment wins over the stored file — that is how
//! CI and a throwaway shell are meant to work.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::{self, ApiError};
use crate::config;

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Credentials {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    #[serde(default)]
    pub saved_at: String,
    /// Not saved: true when the key came from the environment.
    #[serde(skip)]
    pub from_env: bool,
}

impl Credentials {
    pub fn token(&self) -> &str {
        if !self.session_token.is_empty() {
            &self.session_token
        } else {
            &self.api_key
        }
    }

    pub fn root(&self) -> String {
        let root = api::root_of(&self.base_url);
        if root.starts_with("http://") || root.starts_with("https://") {
            root
        } else {
            api::env_root()
        }
    }

    pub fn label(&self) -> String {
        if !self.account.is_empty() {
            self.account.clone()
        } else if !self.api_key.is_empty() {
            safe_prefix(&self.api_key)
        } else {
            "signed in".into()
        }
    }

    pub fn auth_label(&self) -> &'static str {
        if !self.session_token.is_empty() {
            "Browser Session"
        } else {
            "API Key"
        }
    }

    /// The expiry date of a session, if it has a real one.
    pub fn expires(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let t = chrono::DateTime::parse_from_rfc3339(&self.expires_at).ok()?;
        let t = t.with_timezone(&chrono::Utc);
        (t.timestamp() > 0).then_some(t)
    }
}

pub fn safe_prefix(token: &str) -> String {
    if token.chars().count() <= 12 {
        "…".into()
    } else {
        format!("{}…", token.chars().take(12).collect::<String>())
    }
}

pub fn path() -> std::path::PathBuf {
    config::dir().join("credentials.json")
}

/// Environment first, then the stored file.
pub fn resolve() -> Option<Credentials> {
    if let Ok(key) = std::env::var("MEASYAI_API_KEY") {
        let key = key.trim();
        if !key.is_empty() {
            return Some(Credentials {
                api_key: key.to_string(),
                base_url: format!("{}/v1", api::env_root()),
                from_env: true,
                ..Default::default()
            });
        }
    }
    let c: Credentials = config::read_json(&path())?;
    (!c.token().is_empty()).then_some(c)
}

pub fn save(c: &mut Credentials) -> Result<(), String> {
    if c.from_env {
        return Ok(());
    }
    c.saved_at = chrono::Utc::now().to_rfc3339();
    config::write_json(&path(), c)
}

pub fn clear() -> Result<(), String> {
    match std::fs::remove_file(path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

// ── device flow ───────────────────────────────────────────────────────────

#[derive(Deserialize, Clone, Debug)]
pub struct Start {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: String,
    #[serde(default)]
    pub interval: u64,
}

pub fn client_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|h| !h.is_empty())
        });
    match host {
        Some(h) => format!("measycode on {h}"),
        None => format!("measycode on {}", std::env::consts::OS),
    }
}

/// Asks for a code pair. `show` renders it; then this waits until the browser
/// approves, denies, or the code expires, and saves the session.
pub async fn browser_login(show: impl FnOnce(&Start)) -> Result<Credentials, String> {
    let root = api::env_root();
    let start: Start = api::post_json(&format!("{root}/cli/auth/start"), None, &json!({ "client_name": client_name() }), Duration::from_secs(20))
        .await
        .map_err(|e| e.message)?;
    show(&start);
    if !start.verification_uri_complete.is_empty() {
        open_browser(&start.verification_uri_complete);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(11 * 60);
    let mut interval = Duration::from_secs(start.interval.max(1));
    loop {
        if tokio::time::Instant::now() > deadline {
            return Err("Sign-in timed out — run /login to try again.".into());
        }
        tokio::time::sleep(interval).await;
        let poll: Value = match api::post_json(&format!("{root}/cli/auth/poll"), None, &json!({ "device_code": start.device_code }), Duration::from_secs(20)).await {
            Ok(v) => v,
            // A blip in a ten-minute wait is not worth losing the code over.
            Err(_) => continue,
        };
        match poll["status"].as_str().unwrap_or("") {
            "pending" => {}
            "slow_down" => interval += Duration::from_secs(1),
            "denied" => return Err("Sign-in was denied in the browser.".into()),
            "expired" => return Err("The sign-in code expired — run /login to get a new one.".into()),
            "approved" => {
                let cred = &poll["credential"];
                let token = cred["session_token"].as_str().unwrap_or("");
                if token.is_empty() {
                    return Err("The server approved the request but sent no session.".into());
                }
                let s = |k: &str| cred[k].as_str().unwrap_or("").to_string();
                let mut c = Credentials {
                    session_token: token.to_string(),
                    expires_at: s("expires_at"),
                    base_url: s("base_url"),
                    project_id: s("project_id"),
                    project_name: s("project_name"),
                    account: s("account"),
                    account_name: s("account_name"),
                    ..Default::default()
                };
                refresh(&mut c, Duration::from_secs(10)).await;
                save(&mut c)?;
                return Ok(c);
            }
            other => return Err(format!("Unexpected sign-in status {other:?}.")),
        }
    }
}

/// Checks a pasted key and saves it.
pub async fn use_key(key: &str) -> Result<Credentials, String> {
    let key = key.trim();
    if key.starts_with("msys_") || key.starts_with("msds_") {
        return Err("That is a session token, not an API key.".into());
    }
    if !key.starts_with("msy_") {
        return Err("A MeasyAI API key starts with msy_.".into());
    }
    let mut c = Credentials { api_key: key.to_string(), base_url: format!("{}/v1", api::env_root()), ..Default::default() };
    refresh(&mut c, Duration::from_secs(10)).await;
    save(&mut c)?;
    Ok(c)
}

pub fn open_browser(url: &str) {
    let mut cmd = if cfg!(windows) {
        // rundll32 rather than `cmd /c start`, which would hand a URL with an
        // ampersand to the shell.
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    let _ = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

// ── identity ──────────────────────────────────────────────────────────────

#[derive(Deserialize, Default, Clone, Debug)]
pub struct Allowance {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub limit: u64,
    #[serde(default)]
    pub used: u64,
    #[serde(default)]
    pub remaining: u64,
    #[serde(default)]
    pub window_hours: f64,
    #[serde(default)]
    pub unlimited: bool,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub reset_at: Option<String>,
    #[serde(default)]
    pub week_limit: u64,
    #[serde(default)]
    pub week_used: u64,
    #[serde(default)]
    pub week_reset_at: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub struct User {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub struct Project {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub struct Identity {
    #[serde(default)]
    pub auth_method: String,
    #[serde(default)]
    pub user: User,
    #[serde(default)]
    pub project: Option<Project>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub usage: Allowance,
    #[serde(default)]
    pub usages: Vec<Allowance>,
}

impl Identity {
    /// The allowance for `model`. Limits are shared across models now, so the
    /// top-level figure is the right fallback.
    pub fn allowance(&self, model: &str) -> Allowance {
        self.usages.iter().find(|a| a.model == model).cloned().unwrap_or_else(|| self.usage.clone())
    }
}

pub async fn identity(c: &Credentials, timeout: Duration) -> Result<Identity, ApiError> {
    api::get_json(&format!("{}/v1/me", c.root()), c.token(), timeout).await
}

/// Re-reads the account. Returns whether anything shown in the banner changed.
pub async fn refresh(c: &mut Credentials, timeout: Duration) -> bool {
    let Ok(id) = identity(c, timeout).await else { return false };
    let before = (c.account.clone(), c.plan.clone(), c.project_name.clone());
    c.account = id.user.email;
    c.account_name = id.user.display_name;
    c.plan = id.plan;
    if let Some(p) = id.project {
        c.project_id = p.id;
        c.project_name = p.name;
    }
    before != (c.account.clone(), c.plan.clone(), c.project_name.clone())
}

pub fn plan_label(plan: &str) -> String {
    match plan {
        "" | "free" => "Free".into(),
        "pro" => "Pro".into(),
        "max" => "Max".into(),
        other => other.to_string(),
    }
}

pub fn auth_method_label(method: &str) -> &str {
    match method {
        "cli_session" | "browser_session" | "desktop_session" => "Browser Session",
        "api_key" => "API Key",
        other => other,
    }
}

pub fn compact(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1_000_000.0),
        n if n >= 1_000 => format!("{:.0}k", n as f64 / 1_000.0),
        n => n.to_string(),
    }
}

/// "in 2h 13m" until an RFC 3339 time, or empty.
pub fn until(at: Option<&str>) -> String {
    let Some(t) = at.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) else { return String::new() };
    let left = t.with_timezone(&chrono::Utc) - chrono::Utc::now();
    let mins = left.num_minutes();
    if mins <= 0 {
        return "now".into();
    }
    let (d, h, m) = (mins / 1440, (mins % 1440) / 60, mins % 60);
    match (d, h) {
        (0, 0) => format!("in {m}m"),
        (0, _) => format!("in {h}h {m}m"),
        _ => format!("in {d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_1x_credentials_file() {
        let raw = r#"{"session_token":"msys_abc","base_url":"https://api.measyai.com/v1","expires_at":"2026-12-30T10:00:00Z","account":"a@b.c","saved_at":"2026-11-01T10:00:00.123+01:00"}"#;
        let c: Credentials = serde_json::from_str(raw).unwrap();
        assert_eq!(c.token(), "msys_abc");
        assert_eq!(c.root(), "https://api.measyai.com");
        assert!(c.expires().is_some());
        let zero: Credentials = serde_json::from_str(r#"{"api_key":"msy_x","expires_at":"0001-01-01T00:00:00Z"}"#).unwrap();
        assert!(zero.expires().is_none());
        assert_eq!(zero.auth_label(), "API Key");
    }
}
