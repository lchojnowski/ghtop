//! OSC 8 terminal hyperlinks via post-draw overlay.
//!
//! ratatui renders into a cell buffer with one grapheme per cell, so OSC 8
//! escape sequences can't ride inside a `Span` — they'd be split across
//! cells and interleaved with cursor positioning commands. Instead, draw
//! functions queue requests with `push(x, y, url, text)` and the main loop
//! calls `flush()` right after `terminal.draw()` to paint the OSC 8 escapes
//! on top. The visible text in `text` must already have been drawn by
//! ratatui at the same `(x, y)` with the same display width — the overlay
//! reprints it wrapped in zero-width OSC 8 escapes.

use std::cell::RefCell;
use std::io::{self, Write};

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{Attribute, Print, SetAttribute};

#[derive(Clone)]
struct PendingLink {
    x: u16,
    y: u16,
    url: String,
    text: String,
}

thread_local! {
    static PENDING: RefCell<Vec<PendingLink>> = const { RefCell::new(Vec::new()) };
}

/// Queue a hyperlink to be painted after the next `terminal.draw()`.
pub(crate) fn push(x: u16, y: u16, url: impl Into<String>, text: impl Into<String>) {
    PENDING.with(|q| {
        q.borrow_mut().push(PendingLink {
            x,
            y,
            url: url.into(),
            text: text.into(),
        });
    });
}

/// Paint all queued hyperlinks and clear the queue. Safe to call when
/// the queue is empty.
pub fn flush() -> io::Result<()> {
    let links: Vec<PendingLink> = PENDING.with(|q| q.borrow_mut().drain(..).collect());
    if links.is_empty() {
        return Ok(());
    }
    let mut out = io::stdout();
    for link in links {
        // OSC 8 ; ; <url> BEL <text> OSC 8 ; ; BEL
        // BEL (\x07) is broadly supported as the OSC terminator.
        let wrapped = format!("\x1b]8;;{}\x07{}\x1b]8;;\x07", link.url, link.text);
        queue!(
            out,
            MoveTo(link.x, link.y),
            SetAttribute(Attribute::Reset),
            Print(wrapped),
        )?;
    }
    out.flush()?;
    Ok(())
}

/// Drop any queued hyperlinks without painting (used on shutdown to avoid
/// writing escapes after the alternate screen has been torn down).
#[allow(dead_code)]
pub fn discard() {
    PENDING.with(|q| q.borrow_mut().clear());
}
