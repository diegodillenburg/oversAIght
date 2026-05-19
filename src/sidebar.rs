//! Sidebar listing the open Claude sessions.
//!
//! For M1 we have exactly one session and no focus state — the widget is
//! intentionally dumb. M3 (multi-session) will turn this into a stateful
//! list with selection and live status updates per row.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Widget},
};

/// One row in the sidebar. We borrow strings rather than own them — the App
/// keeps the canonical data, the widget just points at it for one render.
///
/// The `'a` lifetime says: "the borrowed `name` lives at least as long as
/// the SessionRow value." When we put `SessionRow<'a>` into a Sidebar with
/// its own `'a`, both have to agree, which is what the elided lifetime on
/// `Sidebar<'a>` is doing.
pub struct SessionRow<'a> {
    pub name: &'a str,
    pub status: Status,
}

/// `#[allow(dead_code)]` on the unused variants: the M2 hook receiver will
/// flip sessions into Working / NeedsInput. Without the allow, cargo
/// nags every build. The alternative — gating these behind a feature
/// flag — is overkill for code that's days away from being live.
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum Status {
    Idle,
    Working,
    NeedsInput,
}

impl Status {
    fn dot_color(self) -> Color {
        // `self` is taken by value because Status is Copy — no borrow drama,
        // no allocation, no reason to take a reference.
        match self {
            Status::Idle => Color::DarkGray,
            Status::Working => Color::Cyan,
            Status::NeedsInput => Color::Yellow,
        }
    }
}

pub struct Sidebar<'a> {
    pub sessions: &'a [SessionRow<'a>],
}

impl<'a> Widget for Sidebar<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // ratatui pattern: build a `Block` for the border/title chrome,
        // then render a `Paragraph` *with* that block. Paragraph handles
        // the inner-area math for us — we don't have to call `block.inner()`
        // ourselves.
        let block = Block::default()
            .title(" Sessions ")
            .borders(Borders::ALL);

        let lines: Vec<Line> = self
            .sessions
            .iter()
            .map(|row| {
                Line::from(vec![
                    Span::styled("●", Style::default().fg(row.status.dot_color())),
                    Span::raw(" "),
                    Span::raw(row.name),
                ])
            })
            .collect();

        Paragraph::new(lines).block(block).render(area, buf);
    }
}
