//! The interactive terminal session.

pub mod dialog;
pub mod editor;
pub mod keys;
pub mod md;
pub mod screen;
pub mod style;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::Event;
use tokio::sync::{mpsc, watch};

use crate::agent::{Agent, Answer, ApprovalRequest, Effort, Mode, TurnOptions};
use crate::api;
use crate::auth;
use crate::config::Settings;
use crate::session::{self, Session};
use crate::workspace;
use editor::{Editor, Outcome};
use keys::Keys;
use screen::{Screen, TermSink};
use style::{dim, paint, ACCENT, ERR, FRAME, OK};

pub struct Options {
    pub resume: Option<Option<String>>,
    pub initial: Option<String>,
}

/// Puts the terminal back however the process ends.
pub fn restore() {
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = std::io::stdout().write_all(b"\x1b[0m\x1b[?25h");
    let _ = std::io::stdout().flush();
}

struct App {
    agent: Agent,
    screen: Screen,
    keys: Keys,
    editor: Editor,
    settings: Settings,
    show_thinking: bool,
    approvals: mpsc::Receiver<ApprovalRequest>,
    context_tokens: u64,
    /// Images attached to the message being sent.
    images: Vec<crate::image::Image>,
    /// The model catalogue, fetched once when an image is sent.
    catalog: Option<Vec<api::ModelInfo>>,
}

pub async fn run(mut agent: Agent, settings: Settings, show_thinking: bool, opts: Options) {
    let screen = Screen::new(show_thinking);
    agent.sink = Arc::new(TermSink(screen.clone()));
    let (tx, rx) = mpsc::channel(4);
    agent.approvals = Some(tx);

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        prev_hook(info);
    }));
    let _ = crossterm::terminal::enable_raw_mode();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste);

    let mut app = App { agent, screen, keys: Keys::new(), editor: Editor::new(), settings, show_thinking, approvals: rx, context_tokens: 0, images: Vec::new(), catalog: None };
    app.start(opts).await;
    restore();
}

impl App {
    async fn start(&mut self, opts: Options) {
        if self.agent.creds.is_none() && !self.first_sign_in().await {
            return;
        }
        if let Some(c) = self.agent.creds.as_mut() {
            if auth::refresh(c, Duration::from_millis(2500)).await {
                let _ = auth::save(c);
            }
        }
        self.banner();
        if is_too_broad(&self.agent.root) {
            self.screen.line(&format!(
                "  {} {}",
                paint("38;5;180", "!"),
                paint("38;5;180", "You started in your home folder or a drive root: MeasyCode can read everything below it.")
            ));
            self.screen.line(&dim("    cd into a project first, or use /switch <path>."));
            self.screen.blank();
        }
        for e in &self.agent.mcp.config_errors {
            self.screen.notice(&format!("MCP config {e}"));
        }
        for (name, e) in &self.agent.mcp.failed {
            self.screen.error(&format!("MCP server {name} failed: {e}"));
        }
        if let Some(note) = crate::update::notice_if_due(&self.settings).await {
            self.screen.line(&format!("  {} {}", paint(ACCENT, "↑"), note));
            self.screen.blank();
        }
        if let Some(which) = opts.resume {
            let found = match which {
                Some(id) => Session::load(&self.agent.root, &id),
                None => Session::latest(&self.agent.root),
            };
            match found {
                Some(s) => self.resumed(s),
                None => self.screen.notice("No earlier conversation in this folder — starting fresh."),
            }
        }
        if let Some(text) = opts.initial {
            if !self.command(&text).await {
                return;
            }
        }
        self.repl().await;
    }

    fn status_line(&mut self) {
        let mode = self.agent.mode.get();
        let mode_color = match mode {
            Mode::Developer => ERR,
            Mode::Edits => "38;5;180",
            Mode::Plan => "38;5;110",
            Mode::Safe => OK,
            Mode::Balanced => FRAME,
        };
        let mut left = format!("{} {}", paint(mode_color, &format!("⏵⏵ {}", mode.name())), dim("(shift+tab)"));
        left.push_str(&dim(&format!(" · {}", model_short(&self.agent.model))));
        if self.agent.effort != Effort::Medium {
            left.push_str(&dim(&format!(" · {}", self.agent.effort.name())));
        }
        if self.context_tokens > 0 {
            left.push_str(&dim(&format!(" · {} context", auth::compact(self.context_tokens))));
        }
        let mut right = workspace::pretty(&self.agent.root);
        if let Some(b) = workspace::branch(&self.agent.root) {
            right.push_str(&format!(" ({b})"));
        }
        let room = style::term_width().saturating_sub(style::width(&left) + 6);
        self.editor.status = left;
        self.editor.hint = dim(&style::fit_left(&right, room.max(10)));
    }

    async fn repl(&mut self) {
        loop {
            self.status_line();
            let root = self.agent.root.clone();
            match self.editor.read(&mut self.keys, &root).await {
                Outcome::Exit => return,
                Outcome::CycleMode => {
                    let next = self.agent.mode.get().next();
                    self.agent.mode.set(next);
                }
                Outcome::Submit(text, images) => {
                    let text = text.trim().to_string();
                    if text.is_empty() && images.is_empty() {
                        continue;
                    }
                    self.images = images;
                    let go_on = self.command(&text).await;
                    self.images.clear();
                    if !go_on {
                        return;
                    }
                }
            }
        }
    }

    /// Handles a line. Returns false to quit.
    async fn command(&mut self, text: &str) -> bool {
        if let Some(cmd) = text.strip_prefix('!') {
            self.echo(text);
            self.shell(cmd.trim()).await;
            return true;
        }
        if let Some(note) = text.strip_prefix('#') {
            if !note.trim().is_empty() && !note.starts_with('#') {
                self.echo(text);
                match crate::tools::remember(&self.agent.root, note) {
                    Ok(_) => self.screen.ok("Saved to project memory (.measycode/memory.md)"),
                    Err(e) => self.screen.error(&e),
                }
                self.screen.blank();
                return true;
            }
        }
        if !text.starts_with('/') || text.starts_with("//") {
            self.send(text.to_string()).await;
            return true;
        }
        let (verb, arg) = text.split_once(char::is_whitespace).map(|(v, a)| (v, a.trim())).unwrap_or((text, ""));
        self.echo(text);
        match verb {
            "/exit" | "/quit" | "/q" => return false,
            "/help" | "/?" => self.help(),
            "/clear" | "/reset" | "/new" => {
                self.agent.reset();
                self.context_tokens = 0;
                self.screen.ok("New conversation (the old one stays under /resume)");
            }
            "/model" => self.pick_model(arg).await,
            "/effort" | "/think-level" => self.pick_effort(arg).await,
            "/mode" | "/approval" => self.pick_mode(arg).await,
            "/auto" => {
                let m = if self.agent.mode.get() == Mode::Developer { Mode::Balanced } else { Mode::Developer };
                self.agent.mode.set(m);
                self.screen.ok(&format!("{} · {}", m.name(), m.blurb()));
            }
            "/resume" | "/continue" => self.pick_session(arg).await,
            "/usage" => self.usage().await,
            "/whoami" => self.whoami().await,
            "/login" => {
                self.login().await;
            }
            "/logout" => {
                match auth::clear() {
                    Ok(()) => {
                        self.agent.creds = None;
                        self.screen.ok("Signed out on this machine (change your password at measyai.com to end every session)");
                    }
                    Err(e) => self.screen.error(&e),
                }
            }
            "/switch" | "/cd" => self.switch(arg).await,
            "/pwd" => self.screen.line(&format!("  {}", self.agent.root.display())),
            "/git" => self.git(arg).await,
            "/search" => {
                if arg.is_empty() {
                    self.screen.notice("usage: /search <query>");
                } else {
                    self.screen.busy("Searching");
                    let r = crate::web::search(arg).await;
                    self.screen.idle();
                    match r {
                        Ok(hits) if hits.is_empty() => self.screen.notice("No results."),
                        Ok(hits) => {
                            for (i, h) in hits.iter().enumerate() {
                                self.screen.line(&format!("  {} {}\n     {}", paint(ACCENT, &format!("{}.", i + 1)), h.title, dim(&h.url)));
                                if !h.snippet.is_empty() {
                                    self.screen.line(&format!("     {}", dim(&style::fit(&h.snippet, style::term_width().saturating_sub(8)))));
                                }
                            }
                        }
                        Err(e) => self.screen.error(&e),
                    }
                }
            }
            "/memory" => {
                let m = crate::tools::read_memory(&self.agent.root);
                if m.is_empty() {
                    self.screen.notice("No project memory yet. Start a line with # to add a note.");
                } else {
                    self.screen.line(&md::render(&m, &paint(FRAME, "▌ ")));
                }
            }
            "/init" => {
                self.send(INIT_PROMPT.to_string()).await;
                return true;
            }
            "/scan" => self.scan(),
            "/open" => {
                workspace::open_in_file_manager(&self.agent.root);
                self.screen.ok(&format!("Opened {}", self.agent.root.display()));
            }
            "/mcp" => self.mcp_status(),
            "/think" => {
                self.show_thinking = !self.show_thinking;
                self.screen.set_show_thinking(self.show_thinking);
                self.settings.show_thinking = Some(self.show_thinking);
                let _ = self.settings.save();
                self.screen.ok(&format!("Reasoning {}", if self.show_thinking { "shown" } else { "hidden" }));
            }
            "/update" => {
                self.screen.busy("Checking for updates");
                let r = crate::update::update(false).await;
                self.screen.idle();
                match r {
                    Ok(msg) => self.screen.ok(&msg),
                    Err(e) => self.screen.error(&e),
                }
            }
            _ => self.screen.error(&format!("Unknown command {verb} — /help lists them")),
        }
        self.screen.blank();
        true
    }

    fn echo(&self, text: &str) {
        let width = style::term_width().saturating_sub(4);
        let rows: Vec<String> = style::wrap(text, width).into_iter().take(12).collect();
        let mut out = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let mark = if i == 0 { paint(ACCENT, "❯ ") } else { "  ".into() };
            out.push(format!("{mark}{}", dim(r)));
        }
        self.screen.line(&out.join("\n"));
    }

    // ── a turn ────────────────────────────────────────────────────────────

    async fn send(&mut self, text: String) {
        if self.agent.creds.is_none() {
            self.echo(&text);
            self.screen.error("Not signed in — /login");
            self.screen.blank();
            return;
        }
        self.echo(&text);
        let mut effort = None;
        let mut input = text.clone();
        let lower = input.to_lowercase();
        for (word, e) in [("ultracode", Effort::Ultracode), ("ultrathink", Effort::High)] {
            if lower == word || lower.starts_with(&format!("{word} ")) {
                input = input.chars().skip(word.chars().count()).collect::<String>().trim().to_string();
                effort = Some(e);
                self.screen.line(&format!("  {} {}", paint(ACCENT, "✻"), dim(&format!("{word} on for this turn"))));
            }
        }
        let (input, mentioned, problems) = editor::attach_mentions(&input, &self.agent.root);
        let mut images = std::mem::take(&mut self.images);
        images.extend(mentioned);
        for p in &problems {
            self.screen.notice(&format!("Not attached: {p}"));
        }
        if images.len() > crate::image::MAX_PER_MESSAGE {
            self.screen.notice(&format!("Only the first {} images are sent.", crate::image::MAX_PER_MESSAGE));
            images.truncate(crate::image::MAX_PER_MESSAGE);
        }
        if input.trim().is_empty() && images.is_empty() {
            self.screen.notice("Add a message after the keyword.");
            return;
        }
        if !images.is_empty() {
            // A warning, not a stop: the catalogue is conservative, and some
            // models it lists without vision do read images over /v1.
            if let Some(why) = self.cannot_see_images().await {
                self.screen.notice(&why);
            }
            let names: Vec<&str> = images.iter().map(|i| i.source.as_str()).collect();
            self.screen.line(&format!("  {} {}", paint(ACCENT, "⎘"), dim(&format!("{} image(s): {}", images.len(), names.join(", ")))));
        }
        let input = if input.trim().is_empty() { "What do you see in this image?".to_string() } else { input };

        let (stop_tx, stop_rx) = watch::channel(false);
        let mode = self.agent.mode.clone();
        let screen = self.screen.clone();
        let keys = &mut self.keys;
        let approvals = &mut self.approvals;
        let result = {
        let fut = self.agent.turn(&input, TurnOptions { effort, images }, stop_rx);
        tokio::pin!(fut);
        loop {
            tokio::select! {
                r = &mut fut => break r,
                Some(req) = approvals.recv() => {
                    screen.idle();
                    let ans: Answer = dialog::approve(keys, &req.title, &req.detail, &req.always_label).await;
                    let _ = req.reply.send(ans);
                    screen.busy("Working");
                }
                ev = keys.next() => match ev {
                    Some(e) if keys::is_interrupt(&e) => { let _ = stop_tx.send(true); }
                    Some(Event::Key(k)) if k.code == crossterm::event::KeyCode::BackTab => {
                        let next = mode.get().next();
                        mode.set(next);
                        screen.notice(&format!("Mode: {} · {}", next.name(), next.blurb()));
                    }
                    None => { let _ = stop_tx.send(true); }
                    _ => {}
                },
            }
        }
        };
        self.screen.idle();
        if let Err(e) = result {
            self.screen.error(&e);
        }
        self.context_tokens = estimate_context(&self.agent.session);
        self.editor.forget_files();
        self.screen.blank();
    }

    /// Why the current model cannot take images, if the catalogue says so.
    async fn cannot_see_images(&mut self) -> Option<String> {
        if self.catalog.is_none() {
            let c = self.agent.creds.clone()?;
            self.catalog = api::models(&c.root(), c.token()).await.ok();
        }
        let models = self.catalog.as_ref()?;
        let current = models.iter().find(|m| m.id == self.agent.model)?;
        if current.vision != Some(false) {
            return None;
        }
        let able: Vec<&str> = models.iter().filter(|m| m.vision == Some(true) && m.available).map(|m| m.id.as_str()).collect();
        Some(if able.is_empty() {
            format!("{} is not listed as reading images; the reply may ignore the image.", self.agent.model)
        } else {
            format!("{} is not listed as reading images; if the reply ignores it, use /model {}.", self.agent.model, able.join(" or "))
        })
    }

    async fn shell(&mut self, cmd: &str) {
        if cmd.is_empty() {
            return;
        }
        let (tx, mut rx) = watch::channel(false);
        self.screen.busy("Running");
        let root = self.agent.root.clone();
        let fut = crate::tools::run_command(&root, cmd, &mut rx);
        tokio::pin!(fut);
        let r = loop {
            tokio::select! {
                r = &mut fut => break r,
                ev = self.keys.next() => if ev.as_ref().is_none_or(keys::is_interrupt) { let _ = tx.send(true); },
            }
        };
        self.screen.idle();
        match r {
            Ok(out) | Err(out) => self.screen.tool_body(&out, 40),
        }
        self.screen.blank();
    }

    // ── commands ──────────────────────────────────────────────────────────

    fn banner(&self) {
        let width = style::term_width();
        self.screen.blank();
        if width >= 82 && style::color() {
            for l in WORDMARK {
                self.screen.line(&paint(ACCENT, l));
            }
            self.screen.blank();
        }
        let mut lines = vec![
            format!("{} {}{}", paint(ACCENT, "✦"), style::bold("MeasyCode"), dim(&format!("  v{}", crate::VERSION))),
            dim(&format!("  model {}", model_short(&self.agent.model))),
            String::new(),
        ];
        let mut where_ = format!("  {}", workspace::pretty(&self.agent.root));
        if let Some(g) = workspace::git_info(&self.agent.root) {
            where_.push_str(&dim(&format!("  {}", g.line())));
        }
        lines.push(where_);
        if let Some(c) = &self.agent.creds {
            let mut detail = vec![c.label()];
            if !c.plan.is_empty() {
                detail.push(format!("{} plan", auth::plan_label(&c.plan)));
            }
            detail.push(c.auth_label().to_string());
            lines.push(dim(&format!("  {}", detail.join(" · "))));
        }
        if self.agent.mcp.tool_count() > 0 {
            lines.push(dim(&format!("  mcp {} tools · {}", self.agent.mcp.tool_count(), self.agent.mcp.servers_with_tools().join(", "))));
        }
        if let Some((name, _)) = crate::prompt::instructions(&self.agent.root) {
            lines.push(dim(&format!("  reading {name}")));
        }
        let m = self.agent.mode.get();
        lines.push(format!("  {}{}", m.name(), dim(&format!(" · {}", m.blurb()))));
        boxed(&self.screen, &lines);
        self.screen.line(&dim("  /help for commands · @ to add files · ! to run a command · # to remember"));
        self.screen.blank();
    }

    fn help(&self) {
        let s = &self.screen;
        s.line(&format!("  {}", paint(ACCENT, "Commands")));
        for c in editor::COMMANDS {
            let left = format!("{} {}", c.name, c.args);
            s.line(&format!("    {:<36}{}", left, dim(c.help)));
        }
        s.blank();
        s.line(&format!("  {}", paint(ACCENT, "In the prompt")));
        for (k, v) in [
            ("@path", "attach a file (Tab completes)"),
            ("!command", "run a command yourself"),
            ("# note", "save a note to project memory"),
            ("ultrathink …", "think harder for one message"),
            ("ultracode …", "plan with parallel helper agents"),
            ("Alt+V", "attach an image from the clipboard"),
            ("@bild.png / drag a file in", "attach an image"),
            ("Alt+Enter / \\", "new line"),
            ("Shift+Tab", "cycle the approval mode"),
            ("Esc / Ctrl+C", "interrupt a reply · Ctrl+C twice quits"),
            ("↑ / ↓", "history"),
        ] {
            s.line(&format!("    {:<36}{}", k, dim(v)));
        }
    }

    async fn pick_model(&mut self, arg: &str) {
        let Some(c) = self.agent.creds.clone() else {
            self.screen.error("Not signed in — /login");
            return;
        };
        self.screen.busy("Loading models");
        let models = api::models(&c.root(), c.token()).await;
        self.screen.idle();
        let models = match models {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => return self.screen.notice("No models available on this account."),
            Err(e) => return self.screen.error(&e.message),
        };
        let choice = if arg.is_empty() {
            let items: Vec<(String, String)> = models
                .iter()
                .map(|m| {
                    let mut label = m.id.clone();
                    if m.id == self.agent.model {
                        label.push_str(&paint(OK, "  ● current"));
                    }
                    if !m.available {
                        label = format!("🔒 {}", dim(&label));
                    }
                    let mut detail = m.tagline().to_string();
                    if m.context_length > 0 {
                        detail.push_str(&format!(" · {} context", api::human_context(m.context_length)));
                    }
                    if let Some(from) = m.available_from.as_deref().filter(|_| !m.available) {
                        detail.push_str(&format!(" · opens {}", from.chars().take(10).collect::<String>()));
                    }
                    (label, detail)
                })
                .collect();
            let current = models.iter().position(|m| m.id == self.agent.model).unwrap_or(0);
            match dialog::select(&mut self.keys, "Choose a model", &items, current).await {
                Some(i) => models[i].clone(),
                None => return,
            }
        } else {
            match models.iter().find(|m| m.id == arg || m.id.trim_start_matches("measyai/") == arg) {
                Some(m) => m.clone(),
                None => return self.screen.error(&format!("No model called {arg} (/model lists them)")),
            }
        };
        if !choice.available {
            return self.screen.error(&format!("{} is not available on your plan yet", choice.id));
        }
        self.agent.model = choice.id.clone();
        self.settings.model = Some(choice.id.clone());
        let _ = self.settings.save();
        self.screen.ok(&format!("Model → {}", paint(ACCENT, &choice.id)));
    }

    async fn pick_effort(&mut self, arg: &str) {
        let e = match Effort::parse(arg) {
            Some(e) => e,
            None => {
                let all = [Effort::Low, Effort::Medium, Effort::High, Effort::Ultracode];
                let items: Vec<(String, String)> = all
                    .iter()
                    .map(|e| {
                        let d = match e {
                            Effort::Low => "fast answers, little reasoning",
                            Effort::Medium => "the default",
                            Effort::High => "reasons longer before acting",
                            Effort::Ultracode => "high, plus parallel helper agents to explore and review",
                        };
                        (e.name().to_string(), d.to_string())
                    })
                    .collect();
                let cur = all.iter().position(|e| *e == self.agent.effort).unwrap_or(1);
                match dialog::select(&mut self.keys, "Thinking effort", &items, cur).await {
                    Some(i) => all[i],
                    None => return,
                }
            }
        };
        self.agent.effort = e;
        self.settings.effort = Some(e.name().into());
        let _ = self.settings.save();
        self.screen.ok(&format!("Effort → {}", e.name()));
    }

    async fn pick_mode(&mut self, arg: &str) {
        let m = match Mode::parse(arg) {
            Some(m) => m,
            None => {
                let items: Vec<(String, String)> = Mode::ALL.iter().map(|m| (m.name().to_string(), m.blurb().to_string())).collect();
                let cur = Mode::ALL.iter().position(|m| *m == self.agent.mode.get()).unwrap_or(0);
                match dialog::select(&mut self.keys, "Approval mode", &items, cur).await {
                    Some(i) => Mode::ALL[i],
                    None => return,
                }
            }
        };
        self.agent.mode.set(m);
        if m != Mode::Plan {
            self.settings.approval = Some(m.name().to_lowercase());
            let _ = self.settings.save();
        }
        self.screen.ok(&format!("{} · {}", m.name(), m.blurb()));
    }

    async fn pick_session(&mut self, arg: &str) {
        let list = session::list(&self.agent.root);
        if list.is_empty() {
            return self.screen.notice("No saved conversations in this folder yet.");
        }
        let id = if !arg.is_empty() {
            arg.to_string()
        } else {
            let items: Vec<(String, String)> = list
                .iter()
                .take(30)
                .map(|s| {
                    let title = if s.title.is_empty() { "(untitled)".to_string() } else { s.title.clone() };
                    (title, format!("{} · {} messages · {}", session::ago(s.updated), s.turns, s.id))
                })
                .collect();
            match dialog::select(&mut self.keys, "Resume a conversation", &items, 0).await {
                Some(i) => list[i].id.clone(),
                None => return,
            }
        };
        match Session::load(&self.agent.root, &id) {
            Some(s) => self.resumed(s),
            None => self.screen.error(&format!("No conversation {id}")),
        }
    }

    fn resumed(&mut self, s: Session) {
        let title = s.title.clone();
        let turns = s.user_turns();
        self.agent.resume(s);
        self.context_tokens = estimate_context(&self.agent.session);
        self.screen.ok(&format!("Resumed “{}” · {turns} messages", style::fit(&title, 60)));
        // The last exchange, so it is clear where things stand.
        let msgs = &self.agent.session.messages;
        if let Some(last) = msgs.iter().rev().find(|m| m["role"] == "assistant" && m["content"].as_str().is_some_and(|c| !c.trim().is_empty())) {
            let text = last["content"].as_str().unwrap_or("");
            let short: String = text.lines().take(12).collect::<Vec<_>>().join("\n");
            self.screen.line(&md::render(&short, &paint(ACCENT, "● ")));
        }
    }

    async fn usage(&mut self) {
        let Some(c) = self.agent.creds.clone() else { return self.screen.error("Not signed in — /login") };
        self.screen.busy("Checking");
        let id = auth::identity(&c, Duration::from_secs(15)).await;
        self.screen.idle();
        let id = match id {
            Ok(id) => id,
            Err(e) => return self.screen.error(&e.message),
        };
        let a = id.allowance(&self.agent.model);
        if a.unlimited || a.limit == 0 {
            return self.screen.line(&format!("  {}  unlimited", paint(OK, "●")));
        }
        self.screen.line(&format!("  {}", paint(ACCENT, "Usage")));
        let hours = if a.window_hours > 0.0 { format!("{:.0}-hour", a.window_hours) } else { "current".into() };
        self.screen.line(&format!("  {:<10}{}  {}", hours.to_string(), bar(a.used, a.limit), dim(&format!("{} of {} {} · resets {}", auth::compact(a.used), auth::compact(a.limit), if a.unit.is_empty() { "tokens" } else { &a.unit }, auth::until(a.reset_at.as_deref())))));
        if a.week_limit > 0 {
            self.screen.line(&format!("  {:<10}{}  {}", "weekly", bar(a.week_used, a.week_limit), dim(&format!("{} of {} · resets {}", auth::compact(a.week_used), auth::compact(a.week_limit), auth::until(a.week_reset_at.as_deref())))));
        }
        if self.agent.session.tokens > 0 {
            self.screen.line(&dim(&format!("  this conversation used {} tokens", auth::compact(self.agent.session.tokens))));
        }
    }

    async fn whoami(&mut self) {
        let Some(c) = self.agent.creds.clone() else { return self.screen.notice("Not signed in — /login") };
        self.screen.busy("Checking");
        let id = auth::identity(&c, Duration::from_secs(15)).await;
        self.screen.idle();
        match id {
            Err(e) => {
                self.screen.error(&e.message);
                self.screen.notice(&format!("credential {}", c.label()));
            }
            Ok(id) => {
                let name = if id.user.display_name.is_empty() { id.user.email.clone() } else { format!("{} · {}", id.user.display_name, id.user.email) };
                self.screen.line(&format!("  {}  {name}", paint(OK, "●")));
                if let Some(p) = &id.project {
                    self.screen.line(&format!("     {}{}", dim("workspace "), p.name));
                }
                self.screen.line(&format!("     {}{}", dim("plan      "), auth::plan_label(&id.plan)));
                self.screen.line(&format!("     {}{}", dim("auth      "), auth::auth_method_label(&id.auth_method)));
                if !id.scopes.is_empty() {
                    self.screen.line(&format!("     {}{}", dim("scopes    "), id.scopes.join(", ")));
                }
                if let Some(t) = c.expires() {
                    self.screen.line(&format!("     {}{}", dim("expires   "), t.format("%-d %b %Y")));
                }
                if c.from_env {
                    self.screen.line(&dim("     (key from MEASYAI_API_KEY)"));
                }
            }
        }
    }

    async fn first_sign_in(&mut self) -> bool {
        self.screen.blank();
        boxed(&self.screen, &[format!("{} sign in to {}", paint(ACCENT, "✦"), paint(ACCENT, "MeasyAI")), dim("  MeasyCode needs an account before it can run")]);
        loop {
            let items = vec![
                ("Log in with your browser".to_string(), "recommended".to_string()),
                ("Paste an API key".to_string(), "made at measyai.com/app/api-keys".to_string()),
                ("Quit".to_string(), String::new()),
            ];
            match dialog::select(&mut self.keys, "How do you want to sign in?", &items, 0).await {
                Some(0) => {
                    if self.login().await {
                        return true;
                    }
                }
                Some(1) => {
                    let Some(key) = dialog::line(&mut self.keys, "API key ›", true).await else { continue };
                    self.screen.busy("Checking the key");
                    let r = auth::use_key(&key).await;
                    self.screen.idle();
                    match r {
                        Ok(c) => {
                            self.screen.ok(&format!("Signed in as {} · API Key", paint(ACCENT, &c.label())));
                            self.agent.creds = Some(c);
                            return true;
                        }
                        Err(e) => self.screen.error(&e),
                    }
                }
                _ => return false,
            }
        }
    }

    async fn login(&mut self) -> bool {
        let screen = self.screen.clone();
        let show = move |s: &auth::Start| {
            screen.idle();
            screen.blank();
            boxed(&screen, &[format!("open {}", paint(ACCENT, &s.verification_uri)), String::new(), format!("and enter {}", paint(ACCENT, &style::bold(&s.user_code)))]);
            screen.line(&dim("  the browser should open on its own · Esc to cancel"));
            screen.busy("Waiting for approval");
        };
        self.screen.busy("Starting sign-in");
        let fut = auth::browser_login(show);
        tokio::pin!(fut);
        let r = loop {
            tokio::select! {
                r = &mut fut => break Some(r),
                ev = self.keys.next() => if ev.as_ref().is_none_or(keys::is_interrupt) { break None },
            }
        };
        self.screen.idle();
        match r {
            None => {
                self.screen.notice("Sign-in cancelled.");
                false
            }
            Some(Err(e)) => {
                self.screen.error(&e);
                false
            }
            Some(Ok(c)) => {
                self.screen.ok(&format!("Signed in as {} · Browser Session", paint(ACCENT, &c.label())));
                if !c.project_name.is_empty() {
                    self.screen.line(&dim(&format!("     workspace {}", c.project_name)));
                }
                self.agent.creds = Some(c);
                true
            }
        }
    }

    async fn switch(&mut self, arg: &str) {
        let path = if arg.is_empty() || arg.eq_ignore_ascii_case("folder") {
            match dialog::line(&mut self.keys, "New workspace ›", false).await {
                Some(p) if !p.trim().is_empty() => p,
                _ => return,
            }
        } else {
            arg.to_string()
        };
        match workspace::enter(&path) {
            Ok(dir) => {
                self.agent.root = dir.clone();
                // A conversation belongs to its folder.
                self.agent.reset();
                self.agent.mcp = Arc::new(crate::mcp::Registry::load(&dir).await);
                self.editor.forget_files();
                self.screen.ok(&format!("Workspace {}", paint(ACCENT, &dir.display().to_string())));
                if let Some(g) = workspace::git_info(&dir) {
                    self.screen.line(&dim(&format!("     {}", g.line())));
                }
            }
            Err(e) => self.screen.error(&e),
        }
    }

    async fn git(&mut self, arg: &str) {
        let root = self.agent.root.clone();
        let (sub, rest) = arg.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((arg, ""));
        let show = |s: &Screen, r: Result<String, String>| match r {
            Ok(o) if o.trim().is_empty() => s.notice("(nothing)"),
            Ok(o) => s.tool_body(&o, 60),
            Err(e) => s.error(&e),
        };
        match sub {
            "" | "status" => show(&self.screen, workspace::git(&root, &["status", "--short", "--branch"])),
            "diff" => {
                show(&self.screen, workspace::git(&root, &["diff", "--stat"]));
            }
            "log" => show(&self.screen, workspace::git(&root, &["log", "--oneline", "-15"])),
            "commit" => {
                if rest.is_empty() {
                    return self.screen.notice("usage: /git commit <message>");
                }
                let detail = workspace::git(&root, &["status", "--short"]).unwrap_or_default();
                match dialog::approve(&mut self.keys, &format!("git commit -am \"{rest}\""), &detail, "Yes").await {
                    Answer::Yes | Answer::Always => show(&self.screen, workspace::git(&root, &["commit", "-am", rest])),
                    _ => self.screen.notice("Not committed."),
                }
            }
            _ => self.screen.notice("/git status · /git diff · /git log · /git commit <message>"),
        }
    }

    fn scan(&self) {
        let s = workspace::scan(&self.agent.root);
        self.screen.line(&format!("  {}  {}", paint(ACCENT, "Project"), dim(&self.agent.root.display().to_string())));
        if let Some(g) = workspace::git_info(&self.agent.root) {
            self.screen.line(&format!("  {}{}", dim("repository "), g.line()));
        }
        self.screen.line(&format!("  {}{}{}", dim("files      "), s.files, if s.stopped { dim(" (stopped counting)") } else { String::new() }));
        if s.languages.is_empty() {
            self.screen.line(&format!("  {}{}", dim("languages  "), dim("nothing recognisable yet")));
        }
        for (i, (lang, n)) in s.languages.iter().take(6).enumerate() {
            let label = if i == 0 { "languages  " } else { "           " };
            self.screen.line(&format!("  {}{lang}{}", dim(label), dim(&format!("  {n} files"))));
        }
    }

    fn mcp_status(&self) {
        let reg = &self.agent.mcp;
        if !reg.configured() {
            self.screen.notice("No MCP servers configured.");
            self.screen.notice("Add them in ~/.measycode/config.json or .measycode/config.json (\"mcp_servers\").");
            return;
        }
        self.screen.line(&format!("  {}", paint(ACCENT, "MCP servers")));
        for (name, ok, detail) in reg.status() {
            let mark = if ok { paint(OK, "●") } else { paint(ERR, "✗") };
            self.screen.line(&format!("  {mark} {name}  {}", dim(&detail)));
        }
    }
}

const INIT_PROMPT: &str = "Look at this project (structure, build files, README, existing conventions) and write a concise MEASY.md in the project root for future coding sessions: what the project is, how to build, test and run it, the code style and conventions you can see, and anything that must not be touched. If a MEASY.md or AGENTS.md exists, improve it instead. Keep it under 80 lines and only state what you verified.";

const WORDMARK: [&str; 6] = [
    "███╗   ███╗███████╗ █████╗ ███████╗██╗   ██╗ ██████╗ ██████╗ ██████╗ ███████╗",
    "████╗ ████║██╔════╝██╔══██╗██╔════╝╚██╗ ██╔╝██╔════╝██╔═══██╗██╔══██╗██╔════╝",
    "██╔████╔██║█████╗  ███████║███████╗ ╚████╔╝ ██║     ██║   ██║██║  ██║█████╗  ",
    "██║╚██╔╝██║██╔══╝  ██╔══██║╚════██║  ╚██╔╝  ██║     ██║   ██║██║  ██║██╔══╝  ",
    "██║ ╚═╝ ██║███████╗██║  ██║███████║   ██║   ╚██████╗╚██████╔╝██████╔╝███████╗",
    "╚═╝     ╚═╝╚══════╝╚═╝  ╚═╝╚══════╝   ╚═╝    ╚═════╝ ╚═════╝ ╚═════╝ ╚══════╝",
];

fn boxed(screen: &Screen, lines: &[String]) {
    let inner = lines.iter().map(|l| style::width(l)).max().unwrap_or(0).max(44).min(style::term_width().saturating_sub(6));
    let mut out = vec![paint(FRAME, &format!("╭{}╮", "─".repeat(inner + 2)))];
    for l in lines {
        let pad = inner.saturating_sub(style::width(l));
        out.push(format!("{} {l}{} {}", paint(FRAME, "│"), " ".repeat(pad), paint(FRAME, "│")));
    }
    out.push(paint(FRAME, &format!("╰{}╯", "─".repeat(inner + 2))));
    screen.line(&out.join("\n"));
}

fn bar(used: u64, limit: u64) -> String {
    const W: u64 = 28;
    let filled = if limit > 0 { (used * W / limit).min(W) } else { 0 };
    let colour = if filled >= W * 9 / 10 {
        ERR
    } else if filled >= W * 3 / 4 {
        "38;5;180"
    } else {
        OK
    };
    format!("{}{}", paint(colour, &"█".repeat(filled as usize)), dim(&"░".repeat((W - filled) as usize)))
}

pub fn model_short(id: &str) -> String {
    let name = id.strip_prefix("measyai/").unwrap_or(id);
    let mut c = name.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Rough size of what the next request sends, for the status line.
fn estimate_context(s: &Session) -> u64 {
    let chars: usize = s.messages.iter().map(|m| m["content"].as_str().map_or(0, str::len) + m["tool_calls"].to_string().len()).sum();
    (chars / 4 + 3000) as u64
}

/// The home folder or a drive root: far wider than a project.
fn is_too_broad(root: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| {
        let s = p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_string();
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    let r = norm(root);
    r == norm(&crate::config::home()) || root.parent().is_none() || r.is_empty()
}
