//! The prompt at the bottom: a rule, the input (multi-line, wraps), a rule,
//! a status line, and a completion menu for /commands and @files.
//!
//! Keys: Enter sends · Alt+Enter / Ctrl+J / "\" + Enter for a new line ·
//! ↑/↓ history · Tab completes · Shift+Tab cycles the approval mode ·
//! Ctrl+C clears (twice to quit) · Ctrl+D quits on an empty line ·
//! Esc closes the menu, twice clears · Ctrl+L clears the screen.

use std::io::Write;
use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use unicode_width::UnicodeWidthChar;

use super::keys::{is_ctrl, Keys};
use super::style::{self, dim, paint, ACCENT, FRAME};

pub struct Command {
    pub name: &'static str,
    pub args: &'static str,
    pub help: &'static str,
}

pub const COMMANDS: &[Command] = &[
    Command { name: "/help", args: "", help: "commands and shortcuts" },
    Command { name: "/model", args: "[name]", help: "pick or switch the model" },
    Command { name: "/effort", args: "[low|medium|high|ultracode]", help: "how hard the model thinks" },
    Command { name: "/mode", args: "[safe|balanced|edits|developer|plan]", help: "approval mode (Shift+Tab cycles)" },
    Command { name: "/resume", args: "[id]", help: "continue an earlier conversation here" },
    Command { name: "/clear", args: "", help: "start a new conversation" },
    Command { name: "/usage", args: "", help: "what is left of your limits" },
    Command { name: "/whoami", args: "", help: "account details" },
    Command { name: "/login", args: "", help: "sign in with the browser" },
    Command { name: "/logout", args: "", help: "forget the sign-in on this machine" },
    Command { name: "/switch", args: "<path>", help: "change the workspace folder" },
    Command { name: "/git", args: "[status|diff|log|commit <msg>]", help: "built-in git" },
    Command { name: "/search", args: "<query>", help: "search the web yourself" },
    Command { name: "/memory", args: "", help: "show project memory" },
    Command { name: "/init", args: "", help: "write a MEASY.md for this project" },
    Command { name: "/scan", args: "", help: "what is in this folder" },
    Command { name: "/open", args: "", help: "open the folder in the file manager" },
    Command { name: "/mcp", args: "", help: "MCP server status" },
    Command { name: "/think", args: "", help: "show or hide the model's reasoning" },
    Command { name: "/update", args: "", help: "update MeasyCode" },
    Command { name: "/exit", args: "", help: "quit" },
];

pub enum Outcome {
    Submit(String, Vec<crate::image::Image>),
    Exit,
    /// Shift+Tab: the caller changes the mode and redraws.
    CycleMode,
}

pub struct Editor {
    buf: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_pos: Option<usize>,
    draft: String,
    /// Rows from the top of the drawn block to the cursor row.
    drawn_cursor_row: usize,
    menu: Vec<(String, String)>,
    menu_sel: usize,
    ctrl_c_armed: bool,
    esc_armed: bool,
    pastes: Vec<String>,
    images: Vec<crate::image::Image>,
    /// Shown in the status line until the next key.
    flash: String,
    files: Option<Vec<String>>,
    pub status: String,
    pub hint: String,
}

fn history_path() -> std::path::PathBuf {
    crate::config::dir().join("history.txt")
}

impl Editor {
    pub fn new() -> Self {
        let history = std::fs::read_to_string(history_path())
            .map(|t| t.lines().map(|l| l.replace("\\n", "\n")).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>())
            .unwrap_or_default();
        let start = history.len().saturating_sub(500);
        Editor {
            buf: Vec::new(),
            cursor: 0,
            history: history[start..].to_vec(),
            hist_pos: None,
            draft: String::new(),
            drawn_cursor_row: 0,
            menu: Vec::new(),
            menu_sel: 0,
            ctrl_c_armed: false,
            esc_armed: false,
            pastes: Vec::new(),
            images: Vec::new(),
            flash: String::new(),
            files: None,
            status: String::new(),
            hint: String::new(),
        }
    }

    pub fn forget_files(&mut self) {
        self.files = None;
    }

    fn remember(&mut self, line: &str) {
        if line.trim().is_empty() || self.history.last().is_some_and(|l| l == line) {
            return;
        }
        self.history.push(line.to_string());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(history_path()) {
            let _ = writeln!(f, "{}", line.replace('\n', "\\n"));
        }
    }

    fn text(&self) -> String {
        self.buf.iter().collect()
    }

    fn set_text(&mut self, s: &str) {
        self.buf = s.chars().collect();
        self.cursor = self.buf.len();
    }

    /// Reads one message. `cwd` is for @file completion.
    pub async fn read(&mut self, keys: &mut Keys, cwd: &Path) -> Outcome {
        self.drawn_cursor_row = 0;
        self.update_menu(cwd);
        self.draw(true);
        loop {
            let Some(ev) = keys.next().await else {
                self.finish_draw();
                return Outcome::Exit;
            };
            let was_armed = self.ctrl_c_armed;
            match ev {
                Event::Resize(_, _) => {}
                Event::Paste(text) => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    // A dragged-in image file arrives as its path.
                    let path = text.trim().trim_matches(|c| c == '"' || c == '\'');
                    if crate::image::looks_like_image_path(path) && Path::new(path).is_file() {
                        match crate::image::from_path(Path::new(path)) {
                            Ok(img) => self.add_image(img),
                            Err(e) => self.flash = e,
                        }
                        self.update_menu(cwd);
                        self.draw(false);
                        continue;
                    }
                    let lines = text.lines().count();
                    if text.len() > 1200 || lines > 12 {
                        self.pastes.push(text);
                        let tag = format!("[Pasted text #{} +{} lines]", self.pastes.len(), lines);
                        self.insert_str(&tag);
                    } else {
                        self.insert_str(&text);
                    }
                }
                Event::Key(k) => {
                    let alt = k.modifiers.contains(KeyModifiers::ALT);
                    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
                    self.flash.clear();
                    if !(is_ctrl(&k, 'c')) {
                        self.ctrl_c_armed = false;
                    }
                    if k.code != KeyCode::Esc {
                        self.esc_armed = false;
                    }
                    match k.code {
                        _ if is_ctrl(&k, 'c') => {
                            if !self.buf.is_empty() {
                                self.buf.clear();
                                self.cursor = 0;
                            } else if was_armed {
                                self.finish_draw();
                                return Outcome::Exit;
                            } else {
                                self.ctrl_c_armed = true;
                            }
                        }
                        _ if is_ctrl(&k, 'd') => {
                            if self.buf.is_empty() {
                                self.finish_draw();
                                return Outcome::Exit;
                            }
                            self.delete_forward();
                        }
                        _ if is_ctrl(&k, 'l') => {
                            print!("\x1b[2J\x1b[3J\x1b[H");
                            self.drawn_cursor_row = 0;
                            self.draw(true);
                            continue;
                        }
                        _ if is_ctrl(&k, 'a') => self.cursor = self.line_start(),
                        _ if is_ctrl(&k, 'e') => self.cursor = self.line_end(),
                        _ if is_ctrl(&k, 'u') => {
                            let s = self.line_start();
                            self.buf.drain(s..self.cursor);
                            self.cursor = s;
                        }
                        _ if is_ctrl(&k, 'k') => {
                            let e = self.line_end();
                            self.buf.drain(self.cursor..e);
                        }
                        _ if is_ctrl(&k, 'w') => self.delete_word(),
                        _ if is_ctrl(&k, 'j') => self.insert('\n'),
                        // Alt+V: an image from the clipboard (Ctrl+V usually
                        // never reaches us; the terminal pastes text with it).
                        KeyCode::Char('v') | KeyCode::Char('V') if alt || k.modifiers.contains(KeyModifiers::CONTROL) => {
                            self.flash = "Reading the clipboard…".into();
                            self.draw(false);
                            match crate::image::from_clipboard() {
                                Ok(img) => {
                                    self.flash.clear();
                                    self.add_image(img);
                                }
                                Err(e) => self.flash = e,
                            }
                        }
                        KeyCode::Enter if alt || shift => self.insert('\n'),
                        KeyCode::Enter => {
                            if self.cursor > 0 && self.buf.get(self.cursor - 1) == Some(&'\\') {
                                self.buf[self.cursor - 1] = '\n';
                            } else if let Some(done) = self.accept_menu(true) {
                                if done {
                                    return self.submit();
                                }
                            } else {
                                return self.submit();
                            }
                        }
                        KeyCode::Tab => {
                            self.accept_menu(false);
                        }
                        KeyCode::BackTab => {
                            self.erase();
                            return Outcome::CycleMode;
                        }
                        KeyCode::Esc => {
                            if !self.menu.is_empty() {
                                self.menu.clear();
                                self.draw(false);
                                continue;
                            } else if self.esc_armed && !self.buf.is_empty() {
                                self.buf.clear();
                                self.cursor = 0;
                                self.esc_armed = false;
                            } else {
                                self.esc_armed = true;
                            }
                        }
                        KeyCode::Backspace => {
                            if alt {
                                self.delete_word();
                            } else if self.cursor > 0 {
                                self.cursor -= 1;
                                self.buf.remove(self.cursor);
                            }
                        }
                        KeyCode::Delete => self.delete_forward(),
                        KeyCode::Left if k.modifiers.contains(KeyModifiers::CONTROL) => self.word_left(),
                        KeyCode::Right if k.modifiers.contains(KeyModifiers::CONTROL) => self.word_right(),
                        KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
                        KeyCode::Right => self.cursor = (self.cursor + 1).min(self.buf.len()),
                        KeyCode::Home => self.cursor = self.line_start(),
                        KeyCode::End => self.cursor = self.line_end(),
                        KeyCode::Up => {
                            if !self.menu.is_empty() {
                                self.menu_sel = (self.menu_sel + self.menu.len() - 1) % self.menu.len();
                                self.draw(false);
                                continue;
                            } else if self.line_start() > 0 {
                                self.move_vertical(-1);
                            } else {
                                self.history_step(-1);
                            }
                        }
                        KeyCode::Down => {
                            if !self.menu.is_empty() {
                                self.menu_sel = (self.menu_sel + 1) % self.menu.len();
                                self.draw(false);
                                continue;
                            } else if self.line_end() < self.buf.len() {
                                self.move_vertical(1);
                            } else {
                                self.history_step(1);
                            }
                        }
                        // AltGr arrives as Ctrl+Alt on Windows: @ { } [ ] \ | ~ € on a
                        // German keyboard. Plain Ctrl+letter is a shortcut, not text.
                        KeyCode::Char(c)
                            if !k.modifiers.contains(KeyModifiers::CONTROL) || alt => {
                                self.insert(c);
                            }
                        _ => {}
                    }
                }
                _ => {}
            }
            self.update_menu(cwd);
            self.draw(false);
        }
    }

    fn submit(&mut self) -> Outcome {
        let mut text = self.text();
        self.menu.clear();
        self.erase();
        self.remember(&text);
        for (i, p) in self.pastes.drain(..).enumerate() {
            let tag_start = format!("[Pasted text #{} +", i + 1);
            if let Some(start) = text.find(&tag_start) {
                if let Some(end) = text[start..].find(" lines]") {
                    text.replace_range(start..start + end + 7, &p);
                }
            }
        }
        // Images whose tag was deleted from the text are not sent.
        let images: Vec<crate::image::Image> = std::mem::take(&mut self.images)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| text.contains(&format!("[Image #{}]", i + 1)))
            .map(|(_, img)| img)
            .collect();
        self.buf.clear();
        self.cursor = 0;
        self.hist_pos = None;
        Outcome::Submit(text, images)
    }

    fn add_image(&mut self, img: crate::image::Image) {
        if self.images.len() >= crate::image::MAX_PER_MESSAGE {
            self.flash = format!("At most {} images per message.", crate::image::MAX_PER_MESSAGE);
            return;
        }
        self.images.push(img);
        let tag = format!("[Image #{}] ", self.images.len());
        self.insert_str(&tag);
    }

    fn insert(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += 1;
    }

    fn insert_str(&mut self, s: &str) {
        for c in s.chars() {
            self.insert(c);
        }
    }

    fn delete_forward(&mut self) {
        if self.cursor < self.buf.len() {
            self.buf.remove(self.cursor);
        }
    }

    fn delete_word(&mut self) {
        let end = self.cursor;
        self.word_left();
        self.buf.drain(self.cursor..end);
    }

    fn word_left(&mut self) {
        while self.cursor > 0 && self.buf[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        while self.cursor > 0 && !self.buf[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
    }

    fn word_right(&mut self) {
        while self.cursor < self.buf.len() && !self.buf[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
        while self.cursor < self.buf.len() && self.buf[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
    }

    fn line_start(&self) -> usize {
        self.buf[..self.cursor].iter().rposition(|c| *c == '\n').map(|i| i + 1).unwrap_or(0)
    }

    fn line_end(&self) -> usize {
        self.buf[self.cursor..].iter().position(|c| *c == '\n').map(|i| self.cursor + i).unwrap_or(self.buf.len())
    }

    fn move_vertical(&mut self, dir: i32) {
        let col = self.cursor - self.line_start();
        if dir < 0 {
            let start = self.line_start();
            let prev_end = start - 1;
            let prev_start = self.buf[..prev_end].iter().rposition(|c| *c == '\n').map(|i| i + 1).unwrap_or(0);
            self.cursor = (prev_start + col).min(prev_end);
        } else {
            let end = self.line_end();
            let next_start = end + 1;
            let next_end = self.buf[next_start..].iter().position(|c| *c == '\n').map(|i| next_start + i).unwrap_or(self.buf.len());
            self.cursor = (next_start + col).min(next_end);
        }
    }

    fn history_step(&mut self, dir: i32) {
        if self.history.is_empty() {
            return;
        }
        let next = match (self.hist_pos, dir) {
            (None, -1) => {
                self.draft = self.text();
                Some(self.history.len() - 1)
            }
            (None, _) => return,
            (Some(0), -1) => Some(0),
            (Some(p), -1) => Some(p - 1),
            (Some(p), _) if p + 1 >= self.history.len() => None,
            (Some(p), _) => Some(p + 1),
        };
        self.hist_pos = next;
        let text = match next {
            Some(p) => self.history[p].clone(),
            None => self.draft.clone(),
        };
        self.set_text(&text);
    }

    // ── completion ────────────────────────────────────────────────────────

    fn current_word(&self) -> (usize, String) {
        let start = self.buf[..self.cursor].iter().rposition(|c| c.is_whitespace()).map(|i| i + 1).unwrap_or(0);
        (start, self.buf[start..self.cursor].iter().collect())
    }

    fn update_menu(&mut self, cwd: &Path) {
        let text = self.text();
        let old = self.menu.first().map(|m| m.0.clone());
        self.menu.clear();
        if text.starts_with('/') && !text.contains(' ') && !text.contains('\n') {
            let q = text.to_lowercase();
            for c in COMMANDS {
                if c.name.starts_with(&q) {
                    self.menu.push((c.name.to_string(), format!("{} {}", c.args, dim(c.help)).trim().to_string()));
                }
            }
            if self.menu.len() == 1 && self.menu[0].0 == text {
                // Fully typed: keep showing the argument hint.
            }
        } else {
            let (_, word) = self.current_word();
            if let Some(q) = word.strip_prefix('@') {
                let files = self.files.get_or_insert_with(|| list_files(cwd));
                let q = q.to_lowercase().replace('\\', "/");
                let mut hits: Vec<&String> = files.iter().filter(|f| f.to_lowercase().contains(&q)).collect();
                hits.sort_by_key(|f| (!f.to_lowercase().starts_with(&q), !file_name(f).to_lowercase().starts_with(&q), f.len()));
                for f in hits.into_iter().take(8) {
                    self.menu.push((format!("@{f}"), String::new()));
                }
            }
        }
        if self.menu.first().map(|m| m.0.clone()) != old {
            self.menu_sel = 0;
        }
        self.menu_sel = self.menu_sel.min(self.menu.len().saturating_sub(1));
    }

    /// Puts the selected suggestion in. Returns Some(true) when Enter should
    /// also send (a command without arguments), None when there was no menu.
    fn accept_menu(&mut self, enter: bool) -> Option<bool> {
        let (choice, _) = self.menu.get(self.menu_sel)?.clone();
        let (start, word) = self.current_word();
        if choice.starts_with('/') {
            let cmd = COMMANDS.iter().find(|c| c.name == choice);
            let takes_args = cmd.is_some_and(|c| !c.args.is_empty() && !c.args.starts_with('['));
            if enter && self.text() == choice {
                self.menu.clear();
                return Some(true);
            }
            self.set_text(&if takes_args { format!("{choice} ") } else { choice.clone() });
            self.menu.clear();
            return Some(enter && !takes_args && cmd.is_some_and(|c| c.args.is_empty()));
        }
        if word == choice && enter {
            return None;
        }
        self.buf.drain(start..self.cursor);
        self.cursor = start;
        self.insert_str(&format!("{choice} "));
        self.menu.clear();
        Some(false)
    }

    // ── drawing ───────────────────────────────────────────────────────────

    fn rows(&self, width: usize) -> (Vec<String>, usize, usize) {
        let mut rows = vec![String::new()];
        let (mut row, mut col) = (0usize, 0usize);
        let mut cur = (0, 2);
        let mut w = 2;
        rows[0].push_str(&paint(ACCENT, "❯ "));
        for (i, c) in self.buf.iter().enumerate() {
            if i == self.cursor {
                cur = (row, w);
            }
            if *c == '\n' {
                rows.push("  ".into());
                row += 1;
                w = 2;
                col = 0;
                continue;
            }
            let cw = c.width().unwrap_or(0).max(if *c == '\t' { 1 } else { 0 });
            if w + cw > width {
                rows.push("  ".into());
                row += 1;
                w = 2;
            }
            rows[row].push(if *c == '\t' { ' ' } else { *c });
            w += cw;
            col += 1;
        }
        let _ = col;
        if self.cursor == self.buf.len() {
            if w >= width {
                rows.push("  ".into());
                row += 1;
                w = 2;
            }
            cur = (row, w);
        }
        (rows, cur.0, cur.1)
    }

    fn erase(&mut self) {
        let mut out = String::new();
        if self.drawn_cursor_row > 0 {
            out.push_str(&format!("\x1b[{}A", self.drawn_cursor_row));
        }
        out.push_str("\r\x1b[J");
        self.drawn_cursor_row = 0;
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(out.as_bytes());
        let _ = o.flush();
    }

    fn finish_draw(&mut self) {
        self.menu.clear();
        self.erase();
    }

    pub fn draw(&mut self, first: bool) {
        let width = style::term_width().saturating_sub(1);
        let mut out = String::new();
        if !first || self.drawn_cursor_row > 0 {
            if self.drawn_cursor_row > 0 {
                out.push_str(&format!("\x1b[{}A", self.drawn_cursor_row));
            }
            out.push('\r');
        }
        out.push_str("\x1b[J");
        let rule = paint(FRAME, &"─".repeat(width));
        let (rows, cur_row, cur_col) = self.rows(width);
        let max_rows = style::term_height().saturating_sub(6).max(3);
        // Very long input: show the part around the cursor.
        let skip = cur_row.saturating_sub(max_rows - 1);
        let shown: Vec<&String> = rows.iter().skip(skip).take(max_rows).collect();
        out.push_str(&rule);
        out.push_str("\r\n");
        for (i, r) in shown.iter().enumerate() {
            if i == 0 && self.buf.is_empty() {
                out.push_str(r);
                out.push_str(&dim("Ask MeasyCode anything · / commands · @ files · Alt+V image"));
            } else {
                out.push_str(r);
            }
            out.push_str("\r\n");
        }
        out.push_str(&rule);
        out.push_str("\r\n");
        let hint = if !self.flash.is_empty() {
            paint(ACCENT, &self.flash)
        } else if self.ctrl_c_armed {
            paint(ACCENT, "Press Ctrl-C again to exit")
        } else if self.esc_armed && !self.buf.is_empty() {
            dim("Esc again to clear")
        } else {
            self.hint.clone()
        };
        let left = self.status.clone();
        let gap = width.saturating_sub(style::width(&left) + style::width(&hint) + 2);
        out.push_str(&format!("  {left}{}{hint}", " ".repeat(gap)));
        let mut lines_below = 1;
        for (i, (name, detail)) in self.menu.iter().enumerate() {
            out.push_str("\r\n");
            let sel = i == self.menu_sel;
            let name_s = if sel { paint(ACCENT, &format!("❯ {name}")) } else { format!("  {name}") };
            let pad = 22usize.saturating_sub(name.chars().count() + 2);
            let line = format!("  {name_s}{}{}", " ".repeat(pad.max(1)), detail);
            out.push_str(&line);
            lines_below += 1;
        }
        // Back up to the cursor.
        let total_rows = 1 + shown.len() + 1 + lines_below;
        let cursor_row = 1 + (cur_row - skip);
        let up = total_rows - 1 - cursor_row;
        if up > 0 {
            out.push_str(&format!("\x1b[{up}A"));
        }
        out.push_str(&format!("\r\x1b[{}C", cur_col));
        self.drawn_cursor_row = cursor_row;
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(out.as_bytes());
        let _ = o.flush();
    }
}

fn file_name(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn list_files(cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in ignore::WalkBuilder::new(cwd).hidden(true).max_depth(Some(10)).build().flatten() {
        if e.depth() == 0 {
            continue;
        }
        if let Ok(rel) = e.path().strip_prefix(cwd) {
            let mut s = rel.to_string_lossy().replace('\\', "/");
            if e.file_type().is_some_and(|t| t.is_dir()) {
                s.push('/');
            }
            out.push(s);
        }
        if out.len() >= 20_000 {
            break;
        }
    }
    out
}

/// `@path` mentions: text files go along with the message, images as images.
/// A bare path to an existing image (dragged into the terminal) counts too.
/// Returns the text, the images, and what could not be attached.
pub fn attach_mentions(text: &str, cwd: &Path) -> (String, Vec<crate::image::Image>, Vec<String>) {
    let mut extra = String::new();
    let mut images = Vec::new();
    let mut problems = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for word in text.split_whitespace() {
        let bare = word.trim_matches(|c| c == '"' || c == '\'');
        let (path, mentioned) = match bare.strip_prefix('@') {
            Some(p) => (p.trim_end_matches([',', ';', ':', ')', '!', '?']).trim_end_matches('.'), true),
            None => (bare, false),
        };
        if path.is_empty() || !seen.insert(path.to_string()) {
            continue;
        }
        if crate::image::looks_like_image_path(path) {
            let p = Path::new(path);
            let full = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
            if !mentioned && !full.is_file() {
                continue;
            }
            if images.len() >= crate::image::MAX_PER_MESSAGE {
                problems.push(format!("{path}: at most {} images per message", crate::image::MAX_PER_MESSAGE));
                continue;
            }
            match crate::image::from_path(&full) {
                Ok(img) => images.push(img),
                Err(e) => problems.push(e),
            }
            continue;
        }
        if !mentioned {
            continue;
        }
        let Ok(real) = crate::tools::resolve(cwd, path) else { continue };
        if !real.is_file() || crate::tools::looks_secret(path) {
            continue;
        }
        let Ok(content) = crate::tools::read_text(&real) else { continue };
        if content.len() > 100_000 {
            problems.push(format!("{path} is larger than 100 KB; the agent can read it with read_file"));
            continue;
        }
        extra.push_str(&format!("\n\n<file path=\"{path}\">\n{content}\n</file>"));
    }
    (format!("{text}{extra}"), images, problems)
}
