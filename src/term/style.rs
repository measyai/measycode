//! Colours. Raw SGR so painting is a string concat. NO_COLOR turns it off.

use std::sync::atomic::{AtomicBool, Ordering};

static COLOR: AtomicBool = AtomicBool::new(true);

pub fn set_color(on: bool) {
    COLOR.store(on, Ordering::Relaxed);
}

pub fn color() -> bool {
    COLOR.load(Ordering::Relaxed)
}

pub const ACCENT: &str = "38;5;215"; // warm orange
pub const READ: &str = "38;5;110"; // blue
pub const WEB: &str = "38;5;73"; // cyan
pub const WRITE: &str = "38;5;180"; // sand
pub const RUN: &str = "38;5;140"; // violet
pub const OK: &str = "38;5;114"; // green
pub const ERR: &str = "38;5;203"; // red
pub const FRAME: &str = "38;5;240";
pub const THINK: &str = "38;5;245";
pub const CODE: &str = "38;5;180";
pub const DIFF_DEL: &str = "38;5;203;48;5;52";
pub const DIFF_ADD: &str = "38;5;114;48;5;22";

pub fn paint(code: &str, s: &str) -> String {
    if !color() || s.is_empty() {
        return s.to_string();
    }
    format!("\x1b[{code}m{s}\x1b[0m")
}

pub fn dim(s: &str) -> String {
    paint("2", s)
}

pub fn bold(s: &str) -> String {
    paint("1", s)
}

/// The visible width of a string with escapes in it.
pub fn width(s: &str) -> usize {
    let mut w = 0;
    let mut in_esc = false;
    for c in s.chars() {
        if in_esc {
            if c.is_ascii_alphabetic() {
                in_esc = false;
            }
            continue;
        }
        if c == '\x1b' {
            in_esc = true;
            continue;
        }
        w += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
    }
    w
}

/// Cuts plain text to `max` columns.
pub fn fit(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw > max {
            if max > 0 {
                out.pop();
                out.push('…');
            }
            return out;
        }
        w += cw;
        out.push(c);
    }
    out
}

/// Cuts from the left: "…/projects/app".
pub fn fit_left(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    format!("…{}", chars[chars.len() - keep..].iter().collect::<String>())
}

pub fn term_width() -> usize {
    crossterm::terminal::size().map(|(w, _)| w as usize).unwrap_or(100).clamp(20, 400)
}

pub fn term_height() -> usize {
    crossterm::terminal::size().map(|(_, h)| h as usize).unwrap_or(40).max(10)
}

/// Wraps plain text (no escapes) to `width`, breaking on spaces.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(10);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut w = 0;
        for word in line.split(' ') {
            let ww = unicode_width::UnicodeWidthStr::width(word);
            if w > 0 && w + 1 + ww > width {
                rows.push(std::mem::take(&mut row));
                w = 0;
            }
            if w > 0 {
                row.push(' ');
                w += 1;
            }
            if ww > width {
                // A word longer than the row: hard break it.
                for c in word.chars() {
                    let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                    if w + cw > width {
                        rows.push(std::mem::take(&mut row));
                        w = 0;
                    }
                    row.push(c);
                    w += cw;
                }
            } else {
                row.push_str(word);
                w += ww;
            }
        }
        rows.push(row);
    }
    rows
}
