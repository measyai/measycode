//! What the agent can do on this computer. File tools stay inside the
//! workspace, enforced on the resolved path, so `..` and links cannot lead
//! out. Commands cannot be confined that way, which is why they ask first
//! unless the approval mode says otherwise.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use regex::RegexBuilder;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;

pub const MAX_OUTPUT: usize = 30_000;
const MAX_FILE_BYTES: u64 = 2 << 20;
pub const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// How a tool relates to approval.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Only looks at the workspace.
    Read,
    /// Looks at the internet.
    Web,
    /// Changes files.
    Edit,
    /// Runs a command.
    Command,
    /// Notes in .measycode/memory.md; harmless, never asks.
    Memory,
    /// Read-only helper agents.
    Agents,
    /// An MCP tool: cannot be told apart, so treated like a command.
    External,
}

pub fn kind(name: &str) -> Kind {
    match name {
        "list_files" | "read_file" | "search" => Kind::Read,
        "web_search" | "web_fetch" => Kind::Web,
        "write_file" | "edit_file" => Kind::Edit,
        "run_command" => Kind::Command,
        "remember" => Kind::Memory,
        "spawn_agents" => Kind::Agents,
        _ => Kind::External,
    }
}

/// The built-in tools offered to the model.
pub fn definitions(read_only: bool, ultracode: bool) -> Vec<Value> {
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({ "type": "function", "function": { "name": name, "description": description,
            "parameters": { "type": "object", "properties": properties, "required": required } } })
    };
    let mut all = vec![
        tool("list_files", "List files and folders. Honors .gitignore. Paths are relative to the working directory.",
            json!({ "path": { "type": "string", "description": "Folder, default the working directory" }, "depth": { "type": "integer", "description": "How deep, default 3, at most 8" } }), &[]),
        tool("read_file", "Read a text file with line numbers, optionally only some lines. Read a file before you edit it.",
            json!({ "path": { "type": "string" }, "start_line": { "type": "integer" }, "end_line": { "type": "integer" } }), &["path"]),
        tool("search", "Search file contents in the workspace with a regular expression. Honors .gitignore.",
            json!({ "pattern": { "type": "string" }, "path": { "type": "string", "description": "Folder, default the working directory" }, "glob": { "type": "string", "description": "Only files whose name matches, e.g. *.rs" } }), &["pattern"]),
        tool("write_file", "Create a file or replace all of it. For small changes to an existing file use edit_file.",
            json!({ "path": { "type": "string" }, "content": { "type": "string", "description": "The complete file contents." } }), &["path", "content"]),
        tool("edit_file", "Replace one exact piece of text in a file. old_text must appear exactly once, so include enough surrounding context.",
            json!({ "path": { "type": "string" }, "old_text": { "type": "string" }, "new_text": { "type": "string" } }), &["path", "old_text", "new_text"]),
        tool("run_command", "Run a shell command in the working directory and get its output and exit code. Non-interactive commands only; it is stopped after 2 minutes.",
            json!({ "command": { "type": "string" } }), &["command"]),
        tool("web_search", "Search the web for documentation, error messages, code examples or libraries.",
            json!({ "query": { "type": "string" } }), &["query"]),
        tool("web_fetch", "Fetch the readable text of a web page (documentation, an issue, an API reference).",
            json!({ "url": { "type": "string" } }), &["url"]),
        tool("remember", "Save a note to project memory (.measycode/memory.md): decisions, what failed, how something was solved. Loaded automatically in later sessions.",
            json!({ "note": { "type": "string" } }), &["note"]),
    ];
    if read_only {
        all.retain(|t| !matches!(t["function"]["name"].as_str(), Some("write_file" | "edit_file" | "run_command" | "remember")));
    }
    if ultracode {
        all.push(tool("spawn_agents",
            "Start 1 to 6 helper agents that work in parallel. Each only reads the workspace (list_files, read_file, search) and reports back. Use them to explore several parts of the code at once or to review a change. Give each a short label and a self-contained task.",
            json!({ "agents": { "type": "array", "minItems": 1, "maxItems": 6, "items": { "type": "object",
                "properties": { "label": { "type": "string" }, "task": { "type": "string" } }, "required": ["label", "task"] } } }),
            &["agents"]));
    }
    all
}

/// Where a path really leads. For a file that does not exist yet, the deepest
/// part that does exist is what gets checked.
pub fn resolve(root: &Path, relative: &str) -> Result<PathBuf, String> {
    const OUTSIDE: &str = "That path is outside the working directory. Use a path relative to it.";
    let root = root.canonicalize().map_err(|_| "The working directory is gone.".to_string())?;
    let relative = relative.trim();
    let relative = if relative.is_empty() { "." } else { relative };
    let wanted = Path::new(relative);
    let joined = if wanted.is_absolute() { wanted.to_path_buf() } else { root.join(wanted) };

    let mut existing = joined.as_path();
    let mut rest = Vec::new();
    while !existing.exists() {
        let name = existing.file_name().ok_or(OUTSIDE)?;
        rest.push(name.to_os_string());
        existing = existing.parent().ok_or(OUTSIDE)?;
    }
    let mut real = existing.canonicalize().map_err(|e| e.to_string())?;
    for part in rest.iter().rev() {
        if matches!(Path::new(part).components().next(), Some(Component::ParentDir)) {
            return Err(OUTSIDE.into());
        }
        real.push(part);
    }
    if joined.components().any(|c| matches!(c, Component::ParentDir)) && !joined.exists() {
        return Err(OUTSIDE.into());
    }
    if !real.starts_with(&root) {
        return Err(OUTSIDE.into());
    }
    Ok(real)
}

pub fn relative_to(root: &Path, path: &Path) -> String {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let rel = path.strip_prefix(&root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        ".".into()
    } else {
        rel
    }
}

/// Files that usually hold secrets. Reading one sends it to the model, so that
/// needs a yes even where reading is otherwise free.
pub fn looks_secret(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_lowercase();
    let compact: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    name.starts_with(".env") && name != ".env.example" && name != ".env.sample" && name != ".env.template"
        || [".pem", ".key", ".p8", ".p12", ".pfx", ".keystore", ".jks"].iter().any(|ext| name.ends_with(ext))
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || compact.contains("credential")
        || compact.contains("zugangsdaten")
        || compact.contains("passwort")
        || compact == "password"
        || compact.starts_with("passwords")
        || compact.contains("apikey")
        || name == ".npmrc"
        || name == ".netrc"
        || name == ".pypirc"
}

pub fn is_secret(root: &Path, path: &str) -> bool {
    if looks_secret(path) || looks_secret(path.trim_end_matches(['/', '\\'])) {
        return true;
    }
    matches!(resolve(root, path), Ok(real) if looks_secret(&real.to_string_lossy()))
}

pub fn clip(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [cut off, {} more bytes]", &text[..end], text.len() - end)
}

fn string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args[key].as_str().ok_or_else(|| format!("Missing {key}."))
}

fn guard_write(path: &Path, root: &Path) -> Result<(), String> {
    let rel = relative_to(root, path);
    if rel == ".git" || rel.starts_with(".git/") {
        return Err("The .git folder cannot be edited.".into());
    }
    Ok(())
}

fn walker(start: &Path) -> ignore::WalkBuilder {
    let mut w = ignore::WalkBuilder::new(start);
    w.hidden(false).filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !matches!(n.as_ref(), ".git" | "node_modules" | "target" | ".next" | "__pycache__" | ".venv")
    });
    w
}

fn list_files(root: &Path, args: &Value) -> Result<String, String> {
    let start = resolve(root, args["path"].as_str().unwrap_or("."))?;
    if !start.is_dir() {
        return Err("That is not a folder.".into());
    }
    let depth = args["depth"].as_u64().unwrap_or(3).clamp(1, 8) as usize;
    let mut out = Vec::new();
    let mut more = false;
    for entry in walker(&start).max_depth(Some(depth)).build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if out.len() >= 1000 {
            more = true;
            break;
        }
        let mut rel = relative_to(root, entry.path());
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            rel.push('/');
        }
        out.push(rel);
    }
    out.sort();
    if more {
        out.push("… [more entries not listed; list a subfolder]".into());
    }
    Ok(if out.is_empty() { "(empty — the project is new; create the files you need)".into() } else { out.join("\n") })
}

pub fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|_| "That file does not exist. Use list_files to find the right path.".to_string())?;
    if meta.is_dir() {
        return Err("That is a folder; use list_files.".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err("That file is larger than 2 MB; use search to find the part you need.".into());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if crate::image::sniff(&bytes).is_some() {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(format!(
            "{name} is an image. Tools cannot show images to you; ask the user to attach it to their message (@{name}, a dragged-in file or Alt+V), then you will see it. Do not try to read it with commands."
        ));
    }
    String::from_utf8(bytes).map_err(|_| "That file is not text.".to_string())
}

fn read_file(root: &Path, args: &Value) -> Result<String, String> {
    let path = string(args, "path")?;
    if path.ends_with(['/', '\\']) {
        return Err("Give a file, not a folder.".into());
    }
    let text = read_text(&resolve(root, path)?)?;
    let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
    let end = args["end_line"].as_u64().map(|n| n as usize).unwrap_or(usize::MAX);
    let lines: Vec<String> = text
        .lines()
        .enumerate()
        .filter(|(i, _)| i + 1 >= start && *i < end)
        .map(|(i, line)| format!("{:>5}  {line}", i + 1))
        .collect();
    if lines.is_empty() {
        return Ok(if text.is_empty() { "(empty file)".into() } else { format!("(the file has {} lines)", text.lines().count()) });
    }
    Ok(lines.join("\n"))
}

fn glob_regex(glob: &str) -> Option<regex::Regex> {
    if glob.trim().is_empty() {
        return None;
    }
    let mut re = String::from("(?i)^");
    for c in glob.trim().chars() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    regex::Regex::new(&re).ok()
}

fn search(root: &Path, args: &Value) -> Result<String, String> {
    let pattern = RegexBuilder::new(string(args, "pattern")?)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| format!("Bad pattern: {e}"))?;
    let start = resolve(root, args["path"].as_str().unwrap_or("."))?;
    let glob = glob_regex(args["glob"].as_str().unwrap_or(""));
    let mut out = Vec::new();
    'files: for entry in walker(&start).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Some(g) = &glob {
            if !g.is_match(&entry.file_name().to_string_lossy()) {
                continue;
            }
        }
        let rel = relative_to(root, entry.path());
        let real = entry.path().canonicalize().unwrap_or_else(|_| entry.path().to_path_buf());
        if looks_secret(&rel) || looks_secret(&real.to_string_lossy()) {
            continue;
        }
        let Ok(text) = read_text(entry.path()) else { continue };
        for (i, line) in text.lines().enumerate() {
            if pattern.is_match(line) {
                let shown: String = line.chars().take(240).collect();
                out.push(format!("{rel}:{}: {shown}", i + 1));
                if out.len() >= 300 {
                    out.push("… [more matches not listed; narrow the pattern or path]".into());
                    break 'files;
                }
            }
        }
    }
    Ok(if out.is_empty() { "No matches.".into() } else { out.join("\n") })
}

pub fn write_file(root: &Path, args: &Value) -> Result<String, String> {
    let path = resolve(root, string(args, "path")?)?;
    guard_write(&path, root)?;
    let content = string(args, "content")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(format!("Wrote {} ({} lines).", relative_to(root, &path), content.lines().count()))
}

/// The old and new text as they will be written, after matching the file's
/// line endings. Shared by the preview and the edit itself.
pub fn edit_plan(root: &Path, args: &Value) -> Result<(PathBuf, String, String, String), String> {
    let path = resolve(root, string(args, "path")?)?;
    guard_write(&path, root)?;
    let old = string(args, "old_text")?;
    if old.is_empty() {
        return Err("old_text is empty. To create a file use write_file.".into());
    }
    let text = read_text(&path)?;
    let crlf = text.contains("\r\n");
    let fix = |s: &str| if crlf { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.to_string() };
    let needle = fix(old);
    let replacement = fix(string(args, "new_text")?);
    match text.matches(&needle).count() {
        0 => {
            // A model often gets indentation slightly wrong; say so precisely.
            let hint = if text.contains(needle.trim()) { " The text exists but with different surrounding whitespace." } else { "" };
            return Err(format!("old_text was not found in the file.{hint} Read the file again and copy the text exactly."));
        }
        1 => {}
        n => return Err(format!("old_text appears {n} times. Include more context so it is unique.")),
    }
    Ok((path, text, needle, replacement))
}

pub fn edit_file(root: &Path, args: &Value) -> Result<String, String> {
    let (path, text, needle, replacement) = edit_plan(root, args)?;
    std::fs::write(&path, text.replacen(&needle, &replacement, 1)).map_err(|e| e.to_string())?;
    Ok(format!("Edited {}.", relative_to(root, &path)))
}

pub fn shell_name() -> &'static str {
    if cfg!(windows) {
        "PowerShell"
    } else {
        "sh"
    }
}

fn shell(command: &str) -> Command {
    let mut c;
    if cfg!(windows) {
        c = Command::new("powershell.exe");
        // UTF-8 output, so umlauts in compiler messages survive.
        let wrapped = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; $OutputEncoding=[Text.Encoding]::UTF8; {command}");
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &wrapped]);
    } else {
        c = Command::new("sh");
        c.args(["-c", command]);
    }
    c
}

/// Kills the command and everything it started.
fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    if cfg!(windows) {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        let _ = std::process::Command::new("kill").args(["-9", &format!("-{pid}")]).stderr(Stdio::null()).status();
    }
}

/// Runs a command. `on_line` sees output lines as they come (for a live tail).
pub async fn run_command(root: &Path, command: &str, stop: &mut watch::Receiver<bool>) -> Result<String, String> {
    let mut cmd = shell(command);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // no console window
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    let mut child = cmd
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Could not start the command: {e}"))?;
    let pid = child.id();
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;

    // Output is read in tasks so a child that keeps the pipes open after the
    // shell exits (a server it started) cannot hold this call forever.
    let out_task = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = stdout.read_to_end(&mut b).await;
        b
    });
    let err_task = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b).await;
        b
    });

    enum End {
        Done(std::io::Result<std::process::ExitStatus>),
        Timeout,
        Stopped,
    }
    let end = tokio::select! {
        status = child.wait() => End::Done(status),
        _ = tokio::time::sleep(RUN_TIMEOUT) => End::Timeout,
        _ = stop.changed() => End::Stopped,
    };
    if !matches!(end, End::Done(_)) {
        kill_tree(pid);
        let _ = child.kill().await;
    }
    let grab = |t: tokio::task::JoinHandle<Vec<u8>>| async move {
        match tokio::time::timeout(Duration::from_secs(3), t).await {
            Ok(Ok(b)) => b,
            _ => Vec::new(),
        }
    };
    let (out, err) = (grab(out_task).await, grab(err_task).await);
    let mut text = String::from_utf8_lossy(&out).into_owned();
    let errors = String::from_utf8_lossy(&err);
    if !errors.trim().is_empty() {
        if !text.trim().is_empty() {
            text.push_str("\n[stderr]\n");
        }
        text.push_str(&errors);
    }
    let text = clip(text.trim().to_string(), MAX_OUTPUT);
    match end {
        End::Done(status) => {
            let code = status.map_err(|e| e.to_string())?.code().unwrap_or(-1);
            Ok(if text.is_empty() { format!("exit code {code}, no output") } else { format!("exit code {code}\n{text}") })
        }
        End::Timeout => Err(format!(
            "{text}\n[stopped after {} seconds — this command blocks. Start servers in the background, or use a one-shot check instead]",
            RUN_TIMEOUT.as_secs()
        )),
        End::Stopped => Err(format!("{text}\n[stopped by the user]")),
    }
}

/// Runs a reading tool off the async workers.
pub async fn run_read(root: &Path, name: &str, args: &Value) -> Result<String, String> {
    let (root, args, name) = (root.to_path_buf(), args.clone(), name.to_string());
    let out = tokio::task::spawn_blocking(move || match name.as_str() {
        "list_files" => list_files(&root, &args),
        "read_file" => read_file(&root, &args),
        _ => search(&root, &args),
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(clip(out, MAX_OUTPUT * 4))
}

// ── project memory ────────────────────────────────────────────────────────

const MAX_MEMORY: usize = 12_000;

pub fn memory_path(root: &Path) -> PathBuf {
    root.join(".measycode").join("memory.md")
}

pub fn read_memory(root: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(memory_path(root)) else { return String::new() };
    let text = text.trim();
    if text.len() <= MAX_MEMORY {
        return text.to_string();
    }
    let mut start = text.len() - MAX_MEMORY;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let tail = tail.split_once('\n').map(|(_, t)| t).unwrap_or(tail);
    format!("[…older memory cut off…]\n\n{tail}")
}

pub fn remember(root: &Path, note: &str) -> Result<String, String> {
    use std::io::Write;
    let note = note.trim();
    if note.is_empty() {
        return Err("remember needs a note.".into());
    }
    let path = memory_path(root);
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| e.to_string())?;
    write!(f, "\n\n## {}\n\n{note}", chrono::Local::now().format("%Y-%m-%d %H:%M")).map_err(|e| e.to_string())?;
    Ok(format!("Saved to .measycode/memory.md ({} bytes).", note.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (tempfile::TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(base.path().join("outside.txt"), "secret").unwrap();
        (base, root)
    }

    #[test]
    fn stays_inside() {
        let (base, root) = folder();
        assert!(resolve(&root, "src/a.txt").is_ok());
        assert!(resolve(&root, "src/new/deep.txt").is_ok());
        assert!(resolve(&root, "../outside.txt").is_err());
        assert!(resolve(&root, "src/../../outside.txt").is_err());
        assert!(resolve(&root, "nope/../../outside.txt").is_err());
        assert!(resolve(&root, base.path().join("outside.txt").to_str().unwrap()).is_err());
    }

    #[test]
    fn edits_and_writes() {
        let (_b, root) = folder();
        let edit = |old: &str, new: &str| json!({ "path": "src/a.txt", "old_text": old, "new_text": new });
        assert!(edit_file(&root, &edit("two", "2")).is_ok());
        assert_eq!(std::fs::read_to_string(root.join("src/a.txt")).unwrap(), "one\n2\nthree\n");
        assert!(edit_file(&root, &edit("missing", "x")).is_err());
        assert!(edit_file(&root, &edit("e", "E")).is_err());
        assert!(write_file(&root, &json!({ "path": "new/b.txt", "content": "hi" })).is_ok());
        assert!(write_file(&root, &json!({ "path": ".git/config", "content": "x" })).is_err());
        assert!(write_file(&root, &json!({ "path": "../evil.txt", "content": "x" })).is_err());
    }

    #[test]
    fn crlf_edit() {
        let (_b, root) = folder();
        std::fs::write(root.join("w.txt"), "a\r\nb\r\nc\r\n").unwrap();
        edit_file(&root, &json!({ "path": "w.txt", "old_text": "a\nb", "new_text": "x\ny" })).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("w.txt")).unwrap(), "x\r\ny\r\nc\r\n");
    }

    #[tokio::test]
    async fn reads_searches_lists_runs() {
        let (_b, root) = folder();
        let read = run_read(&root, "read_file", &json!({ "path": "src/a.txt", "start_line": 2, "end_line": 2 })).await.unwrap();
        assert!(read.contains("two") && !read.contains("one"));
        assert!(run_read(&root, "search", &json!({ "pattern": "thr.e", "glob": "*.txt" })).await.unwrap().contains("src/a.txt:3"));
        assert_eq!(run_read(&root, "search", &json!({ "pattern": "thr.e", "glob": "*.rs" })).await.unwrap(), "No matches.");
        assert!(run_read(&root, "list_files", &json!({})).await.unwrap().contains("src/a.txt"));
        let (_tx, mut rx) = watch::channel(false);
        assert!(run_command(&root, "echo hello", &mut rx).await.unwrap().contains("hello"));
    }

    #[test]
    fn secrets() {
        for n in [".env", ".env.local", "config/server.pem", "id_rsa", "Zugangsdaten-Supabase.txt", "service_api_key.txt"] {
            assert!(looks_secret(n), "{n}");
        }
        for n in [".env.example", "README.md", "src/keys.ts", "src/password_validator.ts"] {
            assert!(!looks_secret(n), "{n}");
        }
    }

    #[test]
    fn memory_round_trip() {
        let (_b, root) = folder();
        remember(&root, "use pnpm").unwrap();
        assert!(read_memory(&root).contains("use pnpm"));
    }
}
