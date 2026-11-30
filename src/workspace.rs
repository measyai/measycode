//! Where the agent is pointed: folder, git state, a quick project scan.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Accepts what people type: ~, %USERPROFILE%, $HOME, quotes from drag-and-drop.
pub fn expand(raw: &str) -> Result<PathBuf, String> {
    let mut p = raw.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
    if p.is_empty() {
        return Err("No path given.".into());
    }
    // $VAR and ${VAR}
    let re = regex::Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?").unwrap();
    p = re.replace_all(&p, |c: &regex::Captures| std::env::var(&c[1]).unwrap_or_else(|_| c[0].to_string())).into_owned();
    if cfg!(windows) {
        let re = regex::Regex::new(r"%([^%]+)%").unwrap();
        p = re.replace_all(&p, |c: &regex::Captures| std::env::var(&c[1]).unwrap_or_else(|_| c[0].to_string())).into_owned();
    }
    if p == "~" || p.starts_with("~/") || p.starts_with("~\\") {
        p = format!("{}{}", crate::config::home().display(), &p[1..]);
    }
    if cfg!(windows) && p.len() == 2 && p.ends_with(':') {
        p.push('\\');
    }
    let path = PathBuf::from(&p);
    let path = if path.is_absolute() { path } else { std::env::current_dir().map_err(|e| e.to_string())?.join(path) };
    Ok(path)
}

/// Points the process at `dir` and returns its absolute path.
pub fn enter(dir: &str) -> Result<PathBuf, String> {
    let path = expand(dir)?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is a file, not a folder.", path.display()));
    }
    std::env::set_current_dir(&path).map_err(|e| e.to_string())?;
    let cwd = std::env::current_dir().unwrap_or(path);
    Ok(strip_verbatim(cwd))
}

/// `\\?\C:\x` is correct but alarming to read.
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}

/// The folder with the home directory shortened to ~.
pub fn pretty(p: &Path) -> String {
    let home = crate::config::home();
    match p.strip_prefix(&home) {
        Ok(rest) if !home.as_os_str().is_empty() => {
            let r = rest.to_string_lossy();
            if r.is_empty() {
                "~".into()
            } else {
                format!("~{}{}", std::path::MAIN_SEPARATOR, r)
            }
        }
        _ => p.display().to_string(),
    }
}

// ── git ───────────────────────────────────────────────────────────────────

pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args).current_dir(dir).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let child = cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    // Bounded: a broken git must not hold the prompt hostage.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "git did not answer".to_string())?
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("git exited with {}", out.status) } else { err })
    }
}

pub struct GitState {
    pub branch: String,
    pub changed: usize,
    pub ahead: String,
}

impl GitState {
    pub fn line(&self) -> String {
        let mut parts = vec![format!("git {}", self.branch)];
        parts.push(match self.changed {
            0 => "clean".into(),
            1 => "1 change".into(),
            n => format!("{n} changes"),
        });
        if !self.ahead.is_empty() {
            parts.push(self.ahead.clone());
        }
        parts.join(" · ")
    }
}

pub fn git_info(dir: &Path) -> Option<GitState> {
    if git(dir, &["rev-parse", "--is-inside-work-tree"]).ok()?.trim() != "true" {
        return None;
    }
    let branch = git(dir, &["branch", "--show-current"]).map(|b| b.trim().to_string()).ok().filter(|b| !b.is_empty()).unwrap_or_else(|| "detached".into());
    let changed = git(dir, &["status", "--porcelain"]).map(|s| s.lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0);
    let mut ahead = String::new();
    if let Ok(out) = git(dir, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"]) {
        let f: Vec<&str> = out.split_whitespace().collect();
        if f.len() == 2 {
            let mut bits = Vec::new();
            if f[1] != "0" {
                bits.push(format!("↑{}", f[1]));
            }
            if f[0] != "0" {
                bits.push(format!("↓{}", f[0]));
            }
            ahead = bits.join(" ");
        }
    }
    Some(GitState { branch, changed, ahead })
}

pub fn branch(dir: &Path) -> Option<String> {
    git(dir, &["branch", "--show-current"]).ok().map(|b| b.trim().to_string()).filter(|b| !b.is_empty())
}

// ── scan ──────────────────────────────────────────────────────────────────

pub struct Scan {
    pub files: usize,
    pub stopped: bool,
    pub languages: Vec<(String, usize)>,
}

pub fn scan(dir: &Path) -> Scan {
    let mut by: HashMap<&'static str, usize> = HashMap::new();
    let mut files = 0;
    let mut stopped = false;
    for entry in ignore::WalkBuilder::new(dir).hidden(true).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if files >= 20_000 {
            stopped = true;
            break;
        }
        files += 1;
        let ext = entry.path().extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if let Some(lang) = language(&ext) {
            *by.entry(lang).or_default() += 1;
        }
    }
    let mut languages: Vec<(String, usize)> = by.into_iter().map(|(l, n)| (l.to_string(), n)).collect();
    languages.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Scan { files, stopped, languages }
}

fn language(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "go" => "Go",
        "rs" => "Rust",
        "ts" | "tsx" => "TypeScript",
        "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
        "vue" => "Vue",
        "svelte" => "Svelte",
        "py" => "Python",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "swift" => "Swift",
        "c" | "h" => "C",
        "cpp" | "cc" | "hpp" | "cxx" => "C++",
        "cs" => "C#",
        "rb" => "Ruby",
        "php" => "PHP",
        "dart" => "Dart",
        "lua" => "Lua",
        "sh" | "bash" => "Shell",
        "ps1" => "PowerShell",
        "sql" => "SQL",
        "css" | "scss" | "sass" => "CSS",
        "html" => "HTML",
        "md" => "Markdown",
        "yaml" | "yml" => "YAML",
        "json" => "JSON",
        "toml" => "TOML",
        _ => return None,
    })
}

pub fn open_in_file_manager(dir: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
