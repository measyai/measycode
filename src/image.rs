//! Images in messages: from a file (@shot.png, a dragged-in path) or from the
//! clipboard (Alt+V). Sent as OpenAI content parts with a data URL.

use std::path::Path;

use base64::Engine;
use serde_json::{json, Value};

pub const MAX_BYTES: usize = 5 << 20;
pub const MAX_PER_MESSAGE: usize = 4;

#[derive(Clone, Debug)]
pub struct Image {
    pub mime: &'static str,
    pub data: Vec<u8>,
    /// Where it came from, for messages ("clipboard", "shot.png").
    pub source: String,
}

/// The format from the first bytes; extensions lie.
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn looks_like_image_path(p: &str) -> bool {
    let lower = p.to_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp"].iter().any(|e| lower.ends_with(e))
}

pub fn from_bytes(data: Vec<u8>, source: String) -> Result<Image, String> {
    let mime = sniff(&data).ok_or_else(|| format!("{source} is not a PNG, JPEG, GIF or WebP image"))?;
    if data.len() > MAX_BYTES {
        return Err(format!("{source} is larger than 5 MB ({:.1} MB)", data.len() as f64 / 1_048_576.0));
    }
    Ok(Image { mime, data, source })
}

pub fn from_path(path: &Path) -> Result<Image, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
    let meta = std::fs::metadata(path).map_err(|_| format!("{} does not exist", path.display()))?;
    if meta.len() as usize > MAX_BYTES {
        return Err(format!("{name} is larger than 5 MB"));
    }
    let data = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    from_bytes(data, name)
}

impl Image {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, base64::engine::general_purpose::STANDARD.encode(&self.data))
    }

    pub fn part(&self) -> Value {
        json!({ "type": "image_url", "image_url": { "url": self.data_url() } })
    }
}

/// A user message: plain text, or text plus image parts.
pub fn content(text: &str, images: &[Image]) -> Value {
    if images.is_empty() {
        return json!(text);
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    parts.extend(images.iter().map(Image::part));
    Value::Array(parts)
}

/// The text of a message whatever its shape.
pub fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
pub fn count_in(content: &Value) -> usize {
    content.as_array().map_or(0, |parts| parts.iter().filter(|p| p["type"] == "image_url").count())
}

/// Images are large and resent with every request. Only the newest `keep`
/// travel; older ones become a short note.
pub fn drop_old(messages: &mut [Value], keep: usize) {
    let mut seen = 0;
    for m in messages.iter_mut().rev() {
        let Some(parts) = m["content"].as_array_mut() else { continue };
        for p in parts.iter_mut().rev() {
            if p["type"] == "image_url" {
                seen += 1;
                if seen > keep {
                    *p = json!({ "type": "text", "text": "[an earlier image, no longer attached]" });
                }
            }
        }
    }
}

/// The image on the clipboard, if there is one.
pub fn from_clipboard() -> Result<Image, String> {
    let tmp = std::env::temp_dir().join(format!("measy-clip-{}.png", uuid::Uuid::new_v4().simple()));
    let tmp_s = tmp.to_string_lossy().to_string();
    let result = clipboard_to(&tmp_s);
    let read = std::fs::read(&tmp);
    let _ = std::fs::remove_file(&tmp);
    result?;
    match read {
        Ok(data) if !data.is_empty() => from_bytes(data, "clipboard".into()),
        _ => Err("There is no image on the clipboard.".into()),
    }
}

fn run(program: &str, args: &[&str]) -> Result<std::process::Output, String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.output().map_err(|e| format!("{program}: {e}"))
}

#[cfg(windows)]
fn clipboard_to(path: &str) -> Result<(), String> {
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; \
         $i = [System.Windows.Forms.Clipboard]::GetImage(); \
         if ($i -eq $null) {{ $f = [System.Windows.Forms.Clipboard]::GetFileDropList(); if ($f.Count -gt 0) {{ Copy-Item -LiteralPath $f[0] -Destination '{p}' }} }} \
         else {{ $i.Save('{p}', [System.Drawing.Imaging.ImageFormat]::Png) }}",
        p = path.replace('\'', "''")
    );
    run("powershell.exe", &["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]).map(|_| ())
}

#[cfg(target_os = "macos")]
fn clipboard_to(path: &str) -> Result<(), String> {
    let script = format!(
        "try\nset d to (the clipboard as «class PNGf»)\nset f to open for access POSIX file \"{path}\" with write permission\nwrite d to f\nclose access f\nend try"
    );
    run("osascript", &["-e", &script]).map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn clipboard_to(path: &str) -> Result<(), String> {
    let out = run("wl-paste", &["--no-newline", "--type", "image/png"])
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty())
        .or_else(|| run("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"]).ok().filter(|o| o.status.success()));
    match out {
        Some(o) => std::fs::write(path, o.stdout).map_err(|e| e.to_string()),
        None => Err("Reading images from the clipboard needs wl-paste (Wayland) or xclip (X11).".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn sniffs_formats() {
        assert_eq!(sniff(PNG), Some("image/png"));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"hello"), None);
        assert!(from_bytes(b"hello".to_vec(), "x.png".into()).is_err());
    }

    #[test]
    fn builds_content_and_drops_old_images() {
        let img = from_bytes(PNG.to_vec(), "a.png".into()).unwrap();
        let c = content("look", &[img.clone()]);
        assert_eq!(text_of(&c), "look");
        assert!(img.data_url().starts_with("data:image/png;base64,"));
        assert_eq!(content("plain", &[]), json!("plain"));
        let mut msgs: Vec<Value> = (0..3).map(|_| json!({ "role": "user", "content": content("x", &[img.clone(), img.clone()]) })).collect();
        drop_old(&mut msgs, 4);
        let left: usize = msgs.iter().map(|m| count_in(&m["content"])).sum();
        assert_eq!(left, 4);
        assert_eq!(count_in(&msgs[2]["content"]), 2);
        assert_eq!(count_in(&msgs[0]["content"]), 0);
    }
}
