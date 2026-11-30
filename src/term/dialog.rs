//! Small inline dialogs: pick one of a list, approve an action, type a line.
//! Drawn below the output and erased when answered.

use std::io::Write;

use crossterm::event::{Event, KeyCode};

use super::keys::{is_ctrl, Keys};
use super::style::{self, dim, paint, ACCENT, FRAME, WRITE};
use crate::agent::Answer;

struct Block {
    rows: usize,
}

impl Block {
    fn new() -> Self {
        Block { rows: 0 }
    }

    /// Replaces what this block drew last time with `lines`.
    fn draw(&mut self, lines: &[String]) {
        let mut out = String::new();
        if self.rows > 0 {
            out.push_str(&format!("\x1b[{}A", self.rows));
        }
        out.push_str("\r\x1b[J");
        let width = style::term_width().saturating_sub(1);
        let mut rows = 0;
        for l in lines {
            out.push_str(l);
            out.push_str("\r\n");
            rows += 1 + style::width(l).saturating_sub(1) / width.max(1);
        }
        self.rows = rows;
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(out.as_bytes());
        let _ = o.flush();
    }

    fn clear(&mut self) {
        self.draw(&[]);
    }
}

/// A list to pick from with ↑/↓, a number, or Enter. None on Esc.
pub async fn select(keys: &mut Keys, title: &str, items: &[(String, String)], current: usize) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let mut sel = current.min(items.len() - 1);
    let mut block = Block::new();
    let height = style::term_height().saturating_sub(4).max(5);
    let per_item = if items.iter().any(|i| !i.1.is_empty()) { 2 } else { 1 };
    let visible = (height / per_item).max(3);
    loop {
        let start = sel.saturating_sub(visible.saturating_sub(1));
        let mut lines = vec![format!("  {}", paint(ACCENT, title)), String::new()];
        for (i, (label, detail)) in items.iter().enumerate().skip(start).take(visible) {
            let n = format!("{:>2}.", i + 1);
            if i == sel {
                lines.push(format!("  {} {} {}", paint(ACCENT, "❯"), paint(ACCENT, &n), label));
            } else {
                lines.push(format!("    {} {label}", dim(&n)));
            }
            if !detail.is_empty() {
                lines.push(format!("        {}", dim(&style::fit(detail, style::term_width().saturating_sub(10)))));
            }
        }
        lines.push(String::new());
        lines.push(format!("  {}", dim("↑/↓ to move · Enter to choose · Esc to cancel")));
        block.draw(&lines);
        let Some(ev) = keys.next().await else {
            block.clear();
            return None;
        };
        if let Event::Key(k) = ev {
            match k.code {
                _ if is_ctrl(&k, 'c') => {
                    block.clear();
                    return None;
                }
                KeyCode::Esc => {
                    block.clear();
                    return None;
                }
                KeyCode::Up => sel = (sel + items.len() - 1) % items.len(),
                KeyCode::Down | KeyCode::Tab => sel = (sel + 1) % items.len(),
                KeyCode::Enter => {
                    block.clear();
                    return Some(sel);
                }
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let n = c.to_digit(10).unwrap() as usize;
                    if n >= 1 && n <= items.len() && items.len() < 10 {
                        block.clear();
                        return Some(n - 1);
                    }
                }
                _ => {}
            }
        }
    }
}

/// One line of text. None on Esc. `secret` hides what is typed.
pub async fn line(keys: &mut Keys, prompt: &str, secret: bool) -> Option<String> {
    let mut buf = String::new();
    let mut block = Block::new();
    loop {
        let shown = if secret { "•".repeat(buf.chars().count()) } else { buf.clone() };
        block.draw(&[format!("  {} {shown}", paint(ACCENT, prompt)), format!("  {}", dim("Enter to confirm · Esc to cancel"))]);
        let ev = keys.next().await?;
        match ev {
            Event::Paste(t) => buf.push_str(t.trim()),
            Event::Key(k) => match k.code {
                _ if is_ctrl(&k, 'c') => {
                    block.clear();
                    return None;
                }
                KeyCode::Esc => {
                    block.clear();
                    return None;
                }
                KeyCode::Enter => {
                    block.clear();
                    return Some(buf);
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) => buf.push(c),
                _ => {}
            },
            _ => {}
        }
    }
}

/// Asks whether the agent may do something.
pub async fn approve(keys: &mut Keys, title: &str, detail: &str, always: &str) -> Answer {
    let options = [
        "Yes".to_string(),
        always.to_string(),
        "No, and tell MeasyCode what to do differently".to_string(),
    ];
    let mut sel = 0usize;
    let mut block = Block::new();
    let width = style::term_width().saturating_sub(6);
    loop {
        let mut lines = vec![
            paint(FRAME, &format!("╭{}", "─".repeat(width.min(70)))).to_string(),
            format!("{} {}", paint(FRAME, "│"), paint(WRITE, &format!("Allow {title}?"))),
        ];
        let detail_lines: Vec<&str> = detail.lines().collect();
        for l in detail_lines.iter().take(8) {
            lines.push(format!("{} {}", paint(FRAME, "│"), dim(&style::fit(l, width.saturating_sub(2)))));
        }
        if detail_lines.len() > 8 {
            lines.push(format!("{} {}", paint(FRAME, "│"), dim(&format!("… +{} lines", detail_lines.len() - 8))));
        }
        lines.push(paint(FRAME, "│"));
        for (i, o) in options.iter().enumerate() {
            let text = format!("{}. {o}", i + 1);
            if i == sel {
                lines.push(format!("{} {} {}", paint(FRAME, "│"), paint(ACCENT, "❯"), paint(ACCENT, &text)));
            } else {
                lines.push(format!("{}   {text}", paint(FRAME, "│")));
            }
        }
        lines.push(paint(FRAME, &format!("╰{}", "─".repeat(width.min(70)))));
        lines.push(format!("  {}", dim("↑/↓ or 1-3 · Enter · Esc = no")));
        block.draw(&lines);

        let Some(ev) = keys.next().await else {
            block.clear();
            return Answer::No(None);
        };
        let Event::Key(k) = ev else { continue };
        let pick = match k.code {
            _ if is_ctrl(&k, 'c') => Some(2),
            KeyCode::Esc => Some(2),
            KeyCode::Up => {
                sel = (sel + 2) % 3;
                None
            }
            KeyCode::Down | KeyCode::Tab => {
                sel = (sel + 1) % 3;
                None
            }
            KeyCode::Enter => Some(sel),
            KeyCode::Char('1') | KeyCode::Char('y') => Some(0),
            KeyCode::Char('2') | KeyCode::Char('a') => Some(1),
            KeyCode::Char('3') | KeyCode::Char('n') => Some(2),
            _ => None,
        };
        match pick {
            Some(0) => {
                block.clear();
                return Answer::Yes;
            }
            Some(1) => {
                block.clear();
                return Answer::Always;
            }
            Some(_) => {
                block.clear();
                // Esc means a plain no; option 3 asks what to do instead.
                if matches!(k.code, KeyCode::Esc) || is_ctrl(&k, 'c') {
                    return Answer::No(None);
                }
                let why = line(keys, "What should MeasyCode do instead?", false).await;
                return Answer::No(why.filter(|w| !w.trim().is_empty()));
            }
            None => {}
        }
    }
}
