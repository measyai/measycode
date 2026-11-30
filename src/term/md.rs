//! Streaming Markdown for the terminal. Text arrives a few characters at a
//! time; words are printed as soon as they are complete, wrapped to the
//! window, with headings, lists, quotes, inline code, bold, fenced code and
//! tables styled. Nothing is ever redrawn, so scrollback stays intact.

use super::style::{self, paint, ACCENT, CODE, FRAME};

pub struct Markdown {
    width: usize,
    /// The very next row is the message's first: it gets the bullet.
    first: bool,
    bullet: String,
    col: usize,
    row_open: bool,
    /// Prefix for wrapped rows of the current line.
    cont: String,
    cont_w: usize,
    line_start: bool,
    head: String,
    word: String,
    bold: bool,
    code: bool,
    heading: bool,
    fence: bool,
    raw: Option<String>,
    table: Vec<String>,
    last_blank: bool,
    printed: bool,
}

const BASE: usize = 2;

impl Markdown {
    pub fn new(bullet: String) -> Self {
        Markdown {
            width: style::term_width().saturating_sub(1).max(30),
            first: true,
            bullet,
            col: 0,
            row_open: false,
            cont: " ".repeat(BASE),
            cont_w: BASE,
            line_start: true,
            head: String::new(),
            word: String::new(),
            bold: false,
            code: false,
            heading: false,
            fence: false,
            raw: None,
            table: Vec::new(),
            last_blank: true,
            printed: false,
        }
    }

    pub fn push(&mut self, text: &str) -> String {
        let mut out = String::new();
        for c in text.chars() {
            if c == '\r' {
                continue;
            }
            self.char(c, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if let Some(raw) = self.raw.take() {
            self.raw_line(raw, &mut out);
        }
        if !self.head.is_empty() {
            let head = std::mem::take(&mut self.head);
            self.classify(head, '\n', &mut out);
        } else {
            self.flush_word(&mut out);
            self.end_line(&mut out);
        }
        self.flush_table(&mut out);
        out
    }

    fn char(&mut self, c: char, out: &mut String) {
        if let Some(raw) = self.raw.as_mut() {
            if c == '\n' {
                let raw = self.raw.take().unwrap();
                self.raw_line(raw, out);
            } else {
                raw.push(c);
            }
            return;
        }
        if self.line_start {
            if c == '\n' {
                if self.head.trim().is_empty() {
                    self.head.clear();
                    self.flush_table(out);
                    self.blank(out);
                    return;
                }
                let head = std::mem::take(&mut self.head);
                self.classify(head, '\n', out);
                return;
            }
            if c == ' ' && self.head.trim().is_empty() {
                self.head.push(c);
                return;
            }
            if c == ' ' {
                let head = std::mem::take(&mut self.head);
                self.classify(head, ' ', out);
                return;
            }
            self.head.push(c);
            // A fence or table is known from its first characters.
            let t = self.head.trim_start();
            if self.fence || t.starts_with("```") || t.starts_with('|') {
                let head = std::mem::take(&mut self.head);
                self.raw = Some(head);
            }
            return;
        }
        match c {
            ' ' => self.flush_word(out),
            '\n' => {
                self.flush_word(out);
                self.end_line(out);
            }
            c => self.word.push(c),
        }
    }

    /// The first token of a line decides what kind of line it is.
    fn classify(&mut self, head: String, term: char, out: &mut String) {
        self.flush_table(out);
        self.line_start = false;
        let lead = head.len() - head.trim_start().len();
        let token = head.trim_start().to_string();
        let indent = BASE + lead.min(12);
        self.cont = " ".repeat(indent);
        self.cont_w = indent;

        // By characters, not bytes: the token can be "“Hallo" or "Ä.".
        let numbered = match token.strip_suffix(['.', ')']) {
            Some(digits) => !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()),
            None => false,
        };
        if term == ' ' && matches!(token.as_str(), "-" | "*" | "+") {
            self.emit_marker(&paint(ACCENT, "•"), 1, indent, out);
        } else if term == ' ' && numbered {
            let w = token.chars().count();
            self.emit_marker(&paint(ACCENT, &token), w, indent, out);
        } else if token.starts_with('#') && token.chars().all(|c| c == '#') && term == ' ' {
            self.heading = true;
            self.bold = false;
            if !self.last_blank && self.printed {
                out.push('\n');
            }
        } else if token == ">" {
            self.cont = format!("{}{} ", " ".repeat(indent), paint(FRAME, "│"));
            self.cont_w = indent + 2;
            self.emit_marker(&paint(FRAME, "│"), 1, indent, out);
        } else if term == '\n' && (token.starts_with("---") || token.starts_with("***") || token.starts_with("___")) && token.chars().all(|c| matches!(c, '-' | '*' | '_')) {
            self.open_row(indent, out);
            out.push_str(&paint(FRAME, &"─".repeat((self.width - indent).min(48))));
            self.row_open = true;
            self.end_line(out);
            return;
        } else {
            self.word = token;
        }
        self.flush_word(out);
        if term == '\n' {
            self.end_line(out);
        }
    }

    fn emit_marker(&mut self, marker: &str, w: usize, indent: usize, out: &mut String) {
        self.open_row(indent, out);
        out.push_str(marker);
        self.col += w;
        self.row_open = true;
        // Wrapped rows hang under the text, not under the bullet.
        self.cont = " ".repeat(indent + w + 1);
        self.cont_w = indent + w + 1;
    }

    fn open_row(&mut self, indent: usize, out: &mut String) {
        if self.row_open {
            return;
        }
        if self.first {
            self.first = false;
            out.push_str(&self.bullet);
            let bw = style::width(&self.bullet);
            out.push_str(&" ".repeat(indent.saturating_sub(bw)));
            self.col = indent.max(bw);
        } else {
            out.push_str(&" ".repeat(indent));
            self.col = indent;
        }
        self.printed = true;
        self.last_blank = false;
    }

    fn flush_word(&mut self, out: &mut String) {
        if self.word.is_empty() {
            return;
        }
        let word = std::mem::take(&mut self.word);
        let visible: String = strip_markers(&word);
        let w = unicode_width::UnicodeWidthStr::width(visible.as_str());
        if self.row_open && self.col + 1 + w > self.width && self.col > self.cont_w {
            out.push_str(&self.reset());
            out.push('\n');
            out.push_str(&self.cont);
            self.col = self.cont_w;
            out.push_str(&self.current_style());
        } else if self.row_open {
            out.push(' ');
            self.col += 1;
        } else {
            let indent = self.cont_w;
            if self.first {
                self.open_row(indent, out);
            } else {
                out.push_str(&self.cont.clone());
                self.col = self.cont_w;
                self.printed = true;
                self.last_blank = false;
            }
            self.row_open = true;
        }
        self.row_open = true;
        out.push_str(&self.styled(&word));
        self.col += w;
    }

    fn current_style(&self) -> String {
        if !style::color() {
            return String::new();
        }
        let mut s = String::new();
        if self.heading || self.bold {
            s.push_str("\x1b[1m");
        }
        if self.heading {
            s.push_str(&format!("\x1b[{ACCENT}m"));
        }
        if self.code {
            s.push_str(&format!("\x1b[{CODE}m"));
        }
        s
    }

    fn reset(&self) -> String {
        if style::color() && (self.heading || self.bold || self.code) {
            "\x1b[0m".into()
        } else {
            String::new()
        }
    }

    fn styled(&mut self, word: &str) -> String {
        let mut out = self.current_style();
        let chars: Vec<char> = word.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '`' {
                self.code = !self.code;
                out.push_str(&self.reset_all());
                out.push_str(&self.current_style());
                i += 1;
                continue;
            }
            if !self.code && c == '*' && chars.get(i + 1) == Some(&'*') {
                self.bold = !self.bold;
                out.push_str(&self.reset_all());
                out.push_str(&self.current_style());
                i += 2;
                continue;
            }
            out.push(c);
            i += 1;
        }
        out.push_str(&self.reset_all());
        out
    }

    fn reset_all(&self) -> String {
        if style::color() {
            "\x1b[0m".into()
        } else {
            String::new()
        }
    }

    fn end_line(&mut self, out: &mut String) {
        if self.row_open {
            out.push('\n');
        }
        self.row_open = false;
        self.col = 0;
        self.line_start = true;
        self.heading = false;
        self.bold = false;
        self.code = false;
        self.cont = " ".repeat(BASE);
        self.cont_w = BASE;
    }

    fn blank(&mut self, out: &mut String) {
        self.flush_word(out);
        if self.row_open {
            self.end_line(out);
        }
        if !self.last_blank && !self.first {
            out.push('\n');
            self.last_blank = true;
        }
    }

    fn raw_line(&mut self, raw: String, out: &mut String) {
        let t = raw.trim();
        if t.starts_with("```") {
            self.flush_table(out);
            self.fence = !self.fence;
            if self.fence {
                let lang = t.trim_start_matches('`').trim();
                if !lang.is_empty() {
                    self.open_row(BASE, out);
                    out.push_str(&style::dim(lang));
                    out.push('\n');
                }
            }
            self.line_start = true;
            return;
        }
        if self.fence {
            self.open_row(BASE, out);
            out.push_str("  ");
            out.push_str(&paint(CODE, raw.trim_end()));
            out.push('\n');
            self.line_start = true;
            return;
        }
        if t.starts_with('|') {
            self.table.push(t.to_string());
            self.line_start = true;
            return;
        }
        // Not actually raw: hand it back as a normal line.
        self.line_start = true;
        for c in raw.chars().chain(std::iter::once('\n')) {
            self.char(c, out);
        }
    }

    fn flush_table(&mut self, out: &mut String) {
        if self.table.is_empty() {
            return;
        }
        let rows: Vec<Vec<String>> = std::mem::take(&mut self.table)
            .iter()
            .filter(|r| !r.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')))
            .map(|r| {
                let inner = r.trim().trim_start_matches('|').trim_end_matches('|');
                inner.split('|').map(|c| c.trim().to_string()).collect()
            })
            .collect();
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let mut widths = vec![0usize; cols];
        for r in &rows {
            for (i, c) in r.iter().enumerate() {
                widths[i] = widths[i].max(unicode_width::UnicodeWidthStr::width(strip_markers(c).as_str()));
            }
        }
        // Too wide: shrink the widest columns until it fits.
        let avail = self.width.saturating_sub(BASE + 1 + cols * 3);
        while widths.iter().sum::<usize>() > avail && widths.iter().any(|w| *w > 8) {
            let i = (0..cols).max_by_key(|i| widths[*i]).unwrap();
            widths[i] -= 1;
        }
        let line = |l: &str, m: &str, r: &str| {
            let segs: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            format!("{}{}\n", " ".repeat(BASE), paint(FRAME, &format!("{l}{}{r}", segs.join(m))))
        };
        if self.first {
            self.first = false;
            out.push_str(&self.bullet);
            out.push('\n');
        }
        out.push_str(&line("┌", "┬", "┐"));
        for (n, r) in rows.iter().enumerate() {
            out.push_str(&" ".repeat(BASE));
            out.push_str(&paint(FRAME, "│"));
            for (i, w) in widths.iter().enumerate() {
                let cell = strip_markers(r.get(i).map(String::as_str).unwrap_or(""));
                let cell = style::fit(&cell, *w);
                let pad = w - unicode_width::UnicodeWidthStr::width(cell.as_str());
                let shown = if n == 0 { style::bold(&cell) } else { cell };
                out.push_str(&format!(" {shown}{} ", " ".repeat(pad)));
                out.push_str(&paint(FRAME, "│"));
            }
            out.push('\n');
            if n == 0 && rows.len() > 1 {
                out.push_str(&line("├", "┼", "┤"));
            }
        }
        out.push_str(&line("└", "┴", "┘"));
        self.printed = true;
        self.last_blank = false;
    }
}

fn strip_markers(s: &str) -> String {
    s.replace("**", "").replace('`', "")
}

/// Renders a finished piece of Markdown in one go.
pub fn render(text: &str, bullet: &str) -> String {
    let mut md = Markdown::new(bullet.to_string());
    let mut out = md.push(text);
    out.push_str(&md.finish());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> String {
        style::set_color(false);
        let mut md = Markdown::new("● ".into());
        md.width = 40;
        // Feed it in awkward pieces, the way a stream does.
        let mut out = String::new();
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(3) {
            out.push_str(&md.push(&chunk.iter().collect::<String>()));
        }
        out.push_str(&md.finish());
        out
    }

    #[test]
    fn wraps_and_bullets() {
        let out = plain("Hello **world**, this is a long sentence that has to wrap somewhere.\n\n- one\n- two");
        assert!(out.starts_with("● Hello world,"), "{out}");
        assert!(out.lines().all(|l| l.chars().count() <= 40), "{out}");
        assert!(out.contains("  • one\n  • two"), "{out}");
    }

    #[test]
    fn code_blocks_and_tables() {
        let out = plain("Look:\n```rust\nfn main() {}\n```\n| a | b |\n|---|---|\n| 1 | 22 |\ndone");
        assert!(out.contains("fn main() {}"), "{out}");
        assert!(out.contains("│ a │ b  │"), "{out}");
        assert!(out.contains("│ 1 │ 22 │"), "{out}");
        assert!(out.trim_end().ends_with("done"), "{out}");
    }

    #[test]
    fn multibyte_at_line_start() {
        // Panicked in 2.0.0: a line starting with a quote mark or umlaut.
        let out = plain("„Plan-Modus“ war falsch.
“Hallo” 1. ok
Ä. Punkt
…
€) teuer");
        assert!(out.contains("Plan-Modus“"), "{out}");
        assert!(out.contains("Ä. Punkt"), "{out}");
    }

    #[test]
    fn headings_and_numbers() {
        let out = plain("# Title\n1. first\n2. second");
        assert!(out.contains("Title"), "{out}");
        assert!(!out.contains('#'), "{out}");
        assert!(out.contains("1. first"), "{out}");
    }
}
