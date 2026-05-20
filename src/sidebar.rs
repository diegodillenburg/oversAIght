//! Sidebar listing the open Claude sessions.
//!
//! Each session renders as 3 lines + 1 blank separator:
//!   1. `<marker> <dot> <name> [★]`   — name + status dot
//!   2. `<marker>     <branch> [•] [· dev:N]`  — git + dev runner state
//!   3. `<marker>     <cwd-short>`     — where Claude is actually running
//!
//! Focused session: `<marker>` is a cyan `▌` on every line. Unfocused
//! sessions get a single space so the alignment stays steady. This
//! replaces the M3-era background highlight, which colored over the
//! status dot when its color happened to match (the idle gray vs.
//! dark-gray bg collision flagged at M6).

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Widget},
};

/// One row in the sidebar. Owned strings — N is small, allocations
/// per frame are cheap, and the lifetime parameter that used to thread
/// through Sidebar<'a>/SessionRow<'a> made the new richer payload
/// awkward to assemble.
pub struct SessionRow {
    pub name: String,
    pub status: Status,
    pub focused: bool,
    /// `true` if a hook event landed for this session while it wasn't
    /// the focused one. Cleared when the user Tabs to it.
    pub pinged: bool,
    /// Current git branch, queried from the *effective* cwd (the
    /// worktree dir for worktree sessions). For new worktree sessions
    /// the worktree dir may not yet exist; this stays `None` until
    /// the focus-change refresh fills it in.
    pub branch: Option<String>,
    /// Working tree has uncommitted changes.
    pub dirty: bool,
    /// Effective cwd, already passed through `shorten_home`. Owned so
    /// the widget can render it without borrowing back to App.
    pub cwd_short: String,
    /// `Some(port)` while a dev runner is alive for this session.
    pub dev_port: Option<u16>,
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
    pub sessions: &'a [SessionRow],
}

impl<'a> Widget for Sidebar<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::default()
            .title(" Sessions ")
            .borders(Borders::ALL);

        let marker_style = Style::default().fg(Color::Cyan);
        let dim = Style::default().fg(Color::DarkGray);

        let mut lines: Vec<Line> = Vec::new();
        let last_idx = self.sessions.len().saturating_sub(1);

        for (i, row) in self.sessions.iter().enumerate() {
            // Left-edge focus marker. The `▌` (left half block) is
            // standard in terminal UIs for "active item" and survives
            // most fonts; the unfocused case is a single space so the
            // following content stays column-aligned regardless.
            let marker = if row.focused { "▌" } else { " " };
            // 4-cell gutter past the marker: " ● " on line 1 has the
            // dot + spaces taking 3 cells; lines 2 and 3 indent the
            // same width so secondary info sits under the name.
            let indent = "   ";

            // --- Line 1: marker · dot · name · [★] ---
            let name_style = if row.pinged && !row.focused {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let mut name_spans = vec![
                Span::styled(marker, marker_style),
                Span::raw(" "),
                Span::styled("●", Style::default().fg(row.status.dot_color())),
                Span::raw(" "),
                Span::styled(row.name.clone(), name_style),
            ];
            if row.pinged && !row.focused {
                name_spans.push(Span::raw(" "));
                name_spans.push(Span::styled("★", Style::default().fg(Color::Yellow)));
            }
            lines.push(Line::from(name_spans));

            // --- Line 2: marker · indent · branch [•] [· dev:N] ---
            let mut info_spans: Vec<Span> = vec![
                Span::styled(marker, marker_style),
                Span::raw(indent),
            ];
            let mut has_branch = false;
            if let Some(b) = &row.branch {
                info_spans.push(Span::styled(
                    b.clone(),
                    Style::default().fg(Color::Magenta),
                ));
                if row.dirty {
                    // Tight bullet right after the branch — reads as
                    // part of the same token, like a git status hint.
                    info_spans.push(Span::raw(" "));
                    info_spans.push(Span::styled(
                        "•",
                        Style::default().fg(Color::Yellow),
                    ));
                }
                has_branch = true;
            }
            if let Some(port) = row.dev_port {
                if has_branch {
                    info_spans.push(Span::raw(" · "));
                }
                info_spans.push(Span::styled(
                    format!("dev:{}", port),
                    Style::default().fg(Color::Green),
                ));
            }
            lines.push(Line::from(info_spans));

            // --- Line 3: marker · indent · short cwd ---
            lines.push(Line::from(vec![
                Span::styled(marker, marker_style),
                Span::raw(indent),
                Span::styled(row.cwd_short.clone(), dim),
            ]));

            // Blank line between sessions; skip after the last one
            // so the trailing border doesn't get extra padding.
            if i < last_idx {
                lines.push(Line::raw(""));
            }
        }

        Paragraph::new(lines).block(block).render(area, buf);
    }
}
