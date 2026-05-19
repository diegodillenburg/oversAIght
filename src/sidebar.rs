//! Sidebar listing the open Claude sessions.
//!
//! Each row reflects three things at once:
//!   - the session's status (dot color from Status::dot_color)
//!   - whether it's the focused session (background highlight)
//!   - whether it pinged while not focused (yellow star + bold name)

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Widget},
};

/// One row in the sidebar. We borrow strings rather than own them — the App
/// keeps the canonical data, the widget just points at it for one render.
pub struct SessionRow<'a> {
    pub name: &'a str,
    pub status: Status,
    /// `true` for exactly one row at a time — the visible terminal pane's
    /// session. We highlight its row with a background fill.
    pub focused: bool,
    /// `true` if a hook event landed for this session while it wasn't the
    /// focused one. Cleared the moment the user Tabs to it. The visual is
    /// a bold name + leading star, so the unfocused session can pull your
    /// eye to itself without making noise.
    pub pinged: bool,
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum Status {
    Idle,
    Working,
    NeedsInput,
}

impl Status {
    fn dot_color(self) -> Color {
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
        let block = Block::default()
            .title(" Sessions ")
            .borders(Borders::ALL);

        // Switched from Paragraph to List in M3. The crucial reason:
        // `ListItem::style` colors the *entire row width* (including
        // padding past the text), which is what we need for a focused-row
        // background highlight. A Line's style only colors its spans.
        let items: Vec<ListItem> = self
            .sessions
            .iter()
            .map(|row| {
                let mut spans = vec![
                    Span::styled("●", Style::default().fg(row.status.dot_color())),
                    Span::raw(" "),
                ];

                // Pinged-but-not-focused decorations: yellow star + bold
                // name. We deliberately skip these when focused — once
                // you're looking at it, the ping marker would just be
                // visual noise.
                if row.pinged && !row.focused {
                    spans.push(Span::styled("★ ", Style::default().fg(Color::Yellow)));
                }
                let name_style = if row.pinged && !row.focused {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                spans.push(Span::styled(row.name, name_style));

                let mut item = ListItem::new(Line::from(spans));
                if row.focused {
                    item = item.style(Style::default().bg(Color::DarkGray));
                }
                item
            })
            .collect();

        List::new(items).block(block).render(area, buf);
    }
}
