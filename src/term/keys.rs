//! Keyboard input. One reader for the whole session; whoever is active
//! (prompt, approval dialog, the turn's interrupt watch) pulls from it.

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;

pub struct Keys {
    stream: EventStream,
}

impl Keys {
    pub fn new() -> Self {
        Keys { stream: EventStream::new() }
    }

    /// The next key press, paste or resize. None when input is gone.
    pub async fn next(&mut self) -> Option<Event> {
        loop {
            match self.stream.next().await? {
                Ok(Event::Key(k)) if k.kind == KeyEventKind::Release => continue,
                Ok(e @ (Event::Key(_) | Event::Paste(_) | Event::Resize(_, _))) => return Some(e),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }
}

pub fn is_ctrl(k: &KeyEvent, c: char) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char(c)
}

/// Esc or Ctrl-C: stop what is running.
pub fn is_interrupt(e: &Event) -> bool {
    matches!(e, Event::Key(k) if k.code == KeyCode::Esc || is_ctrl(k, 'c'))
}
