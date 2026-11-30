//! Everything printed during a session goes through here, so the spinner can
//! step out of the way and output stays in order. The session runs in raw
//! mode, so newlines are written as \r\n.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::md::Markdown;
use super::style::{self, dim, paint, ACCENT, ERR, FRAME, OK, READ, RUN, THINK, WEB, WRITE};
use crate::agent::{Event, Sink};

const FRAMES: [&str; 6] = ["✢", "✳", "✻", "✽", "✻", "✳"];

struct State {
    spinner: Option<(String, Instant)>,
    turn_started: Option<Instant>,
    spinner_drawn: bool,
    frame: usize,
    /// The cursor is mid-row (streamed text without its newline yet).
    partial: bool,
    text: Option<Markdown>,
    thinking: Option<Markdown>,
    show_thinking: bool,
    /// Tool ids whose header was printed, to place results under them.
    last_tool: String,
}

#[derive(Clone)]
pub struct Screen {
    state: Arc<Mutex<State>>,
}

fn write_raw(s: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(s.replace('\n', "\r\n").as_bytes());
    let _ = out.flush();
}

impl Screen {
    pub fn new(show_thinking: bool) -> Self {
        let screen = Screen {
            state: Arc::new(Mutex::new(State {
                spinner: None,
                turn_started: None,
                spinner_drawn: false,
                frame: 0,
                partial: false,
                text: None,
                thinking: None,
                show_thinking,
                last_tool: String::new(),
            })),
        };
        let ticker = screen.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(120));
            loop {
                tick.tick().await;
                ticker.tick();
            }
        });
        screen
    }

    pub fn set_show_thinking(&self, on: bool) {
        self.state.lock().unwrap().show_thinking = on;
    }

    fn tick(&self) {
        let mut st = self.state.lock().unwrap();
        if st.spinner.is_none() || st.partial {
            return;
        }
        st.frame = (st.frame + 1) % FRAMES.len();
        draw_spinner(&mut st);
    }

    /// Prints whole lines (a trailing newline is added).
    pub fn line(&self, s: &str) {
        let mut st = self.state.lock().unwrap();
        let mut out = String::new();
        prepare(&mut st, &mut out);
        out.push_str(s);
        out.push('\n');
        write_raw(&out);
        if st.spinner.is_some() {
            draw_spinner(&mut st);
        }
    }

    pub fn blank(&self) {
        self.line("");
    }

    pub fn busy(&self, label: &str) {
        let mut st = self.state.lock().unwrap();
        let mut out = String::new();
        close_streams(&mut st, &mut out);
        if !out.is_empty() {
            write_raw(&out);
        }
        st.spinner = Some((label.to_string(), Instant::now()));
        if st.turn_started.is_none() {
            st.turn_started = Some(Instant::now());
        }
        if !st.partial {
            draw_spinner(&mut st);
        }
    }

    pub fn idle(&self) {
        let mut st = self.state.lock().unwrap();
        let mut out = String::new();
        close_streams(&mut st, &mut out);
        clear_spinner(&mut st, &mut out);
        st.spinner = None;
        st.turn_started = None;
        if st.partial {
            out.push('\n');
            st.partial = false;
        }
        write_raw(&out);
    }

    fn text(&self, delta: &str, thinking: bool) {
        let mut st = self.state.lock().unwrap();
        if thinking && !st.show_thinking {
            return;
        }
        let mut out = String::new();
        clear_spinner(&mut st, &mut out);
        if thinking {
            if st.text.is_some() {
                return; // reasoning after the answer started is noise
            }
            if st.thinking.is_none() {
                if st.partial {
                    out.push('\n');
                    st.partial = false;
                }
                st.thinking = Some(Markdown::new(paint(THINK, "∴ ")));
            }
            let rendered = st.thinking.as_mut().unwrap().push(delta);
            out.push_str(&paint("2;3", &rendered.replace("\x1b[0m", "\x1b[0m\x1b[2;3m")));
        } else {
            if let Some(mut t) = st.thinking.take() {
                out.push_str(&paint("2;3", &t.finish()));
                st.partial = false;
                out.push('\n');
            }
            if st.text.is_none() {
                if st.partial {
                    out.push('\n');
                    st.partial = false;
                }
                st.text = Some(Markdown::new(paint(ACCENT, "● ")));
            }
            out.push_str(&st.text.as_mut().unwrap().push(delta));
        }
        if !out.is_empty() {
            st.partial = !out.ends_with('\n');
        }
        write_raw(&out);
        if !st.partial && st.spinner.is_some() {
            draw_spinner(&mut st);
        }
    }

    pub fn tool(&self, id: &str, title: &str, arg: &str) {
        let colour = match title {
            "Read" | "List" | "Search" => READ,
            "Web Search" | "Fetch" => WEB,
            "Write" | "Update" | "Remember" => WRITE,
            "Run" => RUN,
            "Agents" | "Agent" => ACCENT,
            _ => RUN,
        };
        let nested = id.contains(':');
        let indent = if nested { "    " } else { "" };
        let width = style::term_width().saturating_sub(title.len() + 8 + indent.len());
        let arg = style::fit(&arg.replace('\n', " "), width.max(10));
        let head = if arg.is_empty() { style::bold(title) } else { format!("{}{}", style::bold(title), dim(&format!("({arg})"))) };
        self.line(&format!("{indent}{} {head}", paint(colour, "●")));
        self.state.lock().unwrap().last_tool = id.to_string();
    }

    pub fn tool_result(&self, id: &str, ok: bool, summary: &str) {
        let indent = if id.contains(':') { "    " } else { "" };
        let mark = if ok { dim("⎿") } else { paint(ERR, "⎿") };
        let text = if ok { dim(summary) } else { paint(ERR, summary) };
        self.line(&format!("{indent}  {mark}  {text}"));
    }

    pub fn tool_body(&self, text: &str, max_lines: usize) {
        let lines: Vec<&str> = text.trim_end().lines().collect();
        if lines.is_empty() {
            return;
        }
        let width = style::term_width().saturating_sub(8);
        let shown = lines.len().min(max_lines);
        let mut out = Vec::new();
        for l in &lines[..shown] {
            out.push(format!("     {}", dim(&style::fit(&l.replace('\t', "  "), width))));
        }
        if lines.len() > shown {
            out.push(format!("     {}", dim(&format!("… +{} lines", lines.len() - shown))));
        }
        self.line(&out.join("\n"));
    }

    pub fn diff(&self, old: &str, new: &str) {
        let width = style::term_width().saturating_sub(10);
        let mut out = Vec::new();
        let (old_l, new_l): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
        // Common lines at the start and end are context, not change.
        let pre = old_l.iter().zip(&new_l).take_while(|(a, b)| a == b).count();
        let post = old_l[pre..].iter().rev().zip(new_l[pre..].iter().rev()).take_while(|(a, b)| a == b).count();
        let limit = 16;
        let mut n = 0;
        for l in &old_l[..pre] {
            out.push(format!("     {}", dim(&format!("  {}", style::fit(l, width)))));
        }
        for l in &old_l[pre..old_l.len() - post] {
            if n < limit {
                out.push(format!("     {}", paint(style::DIFF_DEL, &format!("- {}", style::fit(l, width)))));
            }
            n += 1;
        }
        for l in &new_l[pre..new_l.len() - post] {
            if n < limit {
                out.push(format!("     {}", paint(style::DIFF_ADD, &format!("+ {}", style::fit(l, width)))));
            }
            n += 1;
        }
        if n > limit {
            out.push(format!("     {}", dim(&format!("… +{} more changed lines", n - limit))));
        }
        for l in &old_l[old_l.len() - post..] {
            out.push(format!("     {}", dim(&format!("  {}", style::fit(l, width)))));
        }
        if !out.is_empty() {
            self.line(&out.join("\n"));
        }
    }

    pub fn notice(&self, text: &str) {
        self.line(&format!("  {}", dim(&format!("· {text}"))));
    }

    pub fn error(&self, text: &str) {
        self.line(&format!("  {}", paint(ERR, &format!("✗ {text}"))));
    }

    pub fn ok(&self, text: &str) {
        self.line(&format!("  {}  {text}", paint(OK, "✓")));
    }

    pub fn turn_end(&self, millis: u128, tokens: u64) {
        self.idle();
        let mut s = format!("{:.1}s", millis as f64 / 1000.0);
        if tokens > 0 {
            s.push_str(&format!(" · {} tokens", crate::auth::compact(tokens)));
        }
        self.line(&format!("  {}", paint(FRAME, &s)));
    }
}

fn close_streams(st: &mut State, out: &mut String) {
    if st.text.is_none() && st.thinking.is_none() {
        return;
    }
    clear_spinner(st, out);
    if let Some(mut t) = st.thinking.take() {
        out.push_str(&paint("2;3", &t.finish()));
    }
    if let Some(mut t) = st.text.take() {
        out.push_str(&t.finish());
    }
    if st.partial && !out.ends_with('\n') {
        out.push('\n');
    }
    st.partial = false;
}

/// Gets the cursor to the start of a clean row.
fn prepare(st: &mut State, out: &mut String) {
    close_streams(st, out);
    clear_spinner(st, out);
    if st.partial {
        out.push('\n');
        st.partial = false;
    }
}

fn clear_spinner(st: &mut State, out: &mut String) {
    if st.spinner_drawn {
        out.push_str("\r\x1b[2K");
        st.spinner_drawn = false;
    }
}

fn draw_spinner(st: &mut State) {
    let Some((label, since)) = &st.spinner else { return };
    let total = st.turn_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
    let step = since.elapsed().as_secs();
    let time = if total >= 60 { format!("{}m {}s", total / 60, total % 60) } else { format!("{total}s") };
    let extra = if step >= 2 && step != total { format!(" · {step}s on this step") } else { String::new() };
    // Fit the plain text first: a spinner that wraps leaves a copy of
    // itself on every redraw.
    let room = style::term_width().saturating_sub(4);
    let label = style::fit(&format!("{label}…"), room);
    let mut tail = format!(" ({time}{extra} · esc to interrupt)");
    if unicode_width::UnicodeWidthStr::width(label.as_str()) + unicode_width::UnicodeWidthStr::width(tail.as_str()) > room {
        tail = format!(" ({time})");
    }
    if unicode_width::UnicodeWidthStr::width(label.as_str()) + unicode_width::UnicodeWidthStr::width(tail.as_str()) > room {
        tail.clear();
    }
    let line = format!("\r\x1b[2K{} {}{}", paint(ACCENT, FRAMES[st.frame]), paint(ACCENT, &label), dim(&tail));
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
    st.spinner_drawn = true;
}

/// The terminal front end's view of agent events.
pub struct TermSink(pub Screen);

impl Sink for TermSink {
    fn send(&self, e: Event) {
        let s = &self.0;
        match e {
            Event::Busy(label) => s.busy(&label),
            Event::Text(t) => s.text(&t, false),
            Event::Reasoning(t) => s.text(&t, true),
            Event::Tool { id, title, arg } => s.tool(&id, &title, &arg),
            Event::ToolBody { text, max_lines } => s.tool_body(&text, max_lines),
            Event::ToolDiff { old, new } => s.diff(&old, &new),
            Event::ToolResult { id, ok, summary } => s.tool_result(&id, ok, &summary),
            Event::Notice(t) => s.notice(&t),
            Event::TurnEnd { millis, tokens } => s.turn_end(millis, tokens),
        }
    }
}
