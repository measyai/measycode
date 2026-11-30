//! Self-update from the GitHub releases of measyai/measycode.
//!
//! Assets keep the 1.x names (measy-<os>-<arch>[.exe] plus a .sha256), so the
//! install scripts keep working. On Windows the running exe cannot be
//! overwritten but can be renamed: it is moved to measy.exe.old-<id> (the
//! installer and the next update sweep those up) and the new one takes its place.

use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::config::{Settings, State};
use crate::VERSION;

const REPO: &str = "measyai/measycode";

pub fn asset_name() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "x86" => "386",
        "aarch64" => "arm64",
        other => other,
    };
    let ext = if cfg!(windows) { ".exe" } else { "" };
    format!("measy-{os}-{arch}{ext}")
}

/// (major, minor, patch, is_release). A pre-release sorts below its release.
fn parse(v: &str) -> Option<(u64, u64, u64, bool)> {
    let v = v.trim().trim_start_matches('v');
    let (core, pre) = match v.split_once('-') {
        Some((c, _)) => (c, true),
        None => (v, false),
    };
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next().flatten().unwrap_or(0), it.next().flatten().unwrap_or(0), !pre))
}

pub fn newer(latest: &str, current: &str) -> bool {
    match (parse(latest), parse(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

async fn latest_tag(timeout: Duration) -> Result<String, String> {
    let res = crate::api::client()
        .get(format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| format!("could not reach GitHub: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("GitHub answered {}", res.status().as_u16()));
    }
    let v: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
    v["tag_name"].as_str().map(str::to_string).ok_or_else(|| "no release found".to_string())
}

/// What to show at start: uses the last check, refreshes it in the
/// background once a day, never delays the prompt.
pub async fn notice_if_due(settings: &Settings) -> Option<String> {
    if settings.updates.as_deref() == Some("off") || std::env::var_os("MEASY_NO_UPDATE_CHECK").is_some() {
        return None;
    }
    let state = State::load();
    let now = chrono::Utc::now().timestamp();
    if now - state.update_checked_at > 86_400 {
        tokio::spawn(async move {
            if let Ok(tag) = latest_tag(Duration::from_secs(8)).await {
                State { update_checked_at: now, latest_version: tag }.save();
            }
        });
    }
    (!state.latest_version.is_empty() && newer(&state.latest_version, VERSION))
        .then(|| format!("MeasyCode {} is available (you have {VERSION}) — run /update or `measy update`", state.latest_version.trim_start_matches('v')))
}

async fn download(url: &str) -> Result<Vec<u8>, String> {
    let res = crate::api::client().get(url).timeout(Duration::from_secs(300)).send().await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("download failed: HTTP {} for {url}", res.status().as_u16()));
    }
    Ok(res.bytes().await.map_err(|e| e.to_string())?.to_vec())
}

/// Downloads the latest release over the running binary.
pub async fn update(check_only: bool) -> Result<String, String> {
    let tag = latest_tag(Duration::from_secs(20)).await?;
    State { update_checked_at: chrono::Utc::now().timestamp(), latest_version: tag.clone() }.save();
    if !newer(&tag, VERSION) {
        return Ok(format!("MeasyCode {VERSION} is the latest version"));
    }
    if check_only {
        return Ok(format!("MeasyCode {} is available (you have {VERSION}) — run `measy update`", tag.trim_start_matches('v')));
    }
    let asset = asset_name();
    let base = format!("https://github.com/{REPO}/releases/download/{tag}");
    let binary = download(&format!("{base}/{asset}")).await?;
    let sums = download(&format!("{base}/{asset}.sha256")).await?;
    let expected = String::from_utf8_lossy(&sums).split_whitespace().next().unwrap_or("").to_lowercase();
    let actual: String = Sha256::digest(&binary).iter().map(|b| format!("{b:02x}")).collect();
    if expected.len() != 64 || expected != actual {
        return Err("checksum mismatch — the download was not installed".into());
    }
    install(&binary)?;
    Ok(format!("Updated to MeasyCode {} — restart measy to use it", tag.trim_start_matches('v')))
}

fn install(binary: &[u8]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let dir = exe.parent().ok_or("no install folder")?;
    // Leftovers from earlier updates.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().contains(".old-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let fresh = dir.join(format!(".measy-new-{tag}"));
    std::fs::write(&fresh, binary).map_err(|e| format!("cannot write to {}: {e} (installed somewhere that needs admin rights?)", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755));
    }
    if cfg!(windows) {
        let old = exe.with_file_name(format!("{}.old-{tag}", exe.file_name().unwrap().to_string_lossy()));
        std::fs::rename(&exe, &old).map_err(|e| {
            let _ = std::fs::remove_file(&fresh);
            e.to_string()
        })?;
        if let Err(e) = std::fs::rename(&fresh, &exe) {
            let _ = std::fs::rename(&old, &exe);
            return Err(e.to_string());
        }
    } else {
        std::fs::rename(&fresh, &exe).map_err(|e| {
            let _ = std::fs::remove_file(&fresh);
            e.to_string()
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("v2.0.1", "2.0.0"));
        assert!(newer("v2.1.0", "2.0.9"));
        assert!(!newer("v2.0.0", "2.0.0"));
        assert!(newer("v2.0.0", "2.0.0-beta.1"));
        assert!(!newer("v1.3.1", "2.0.0"));
        assert!(!newer("garbage", "2.0.0"));
    }
}
