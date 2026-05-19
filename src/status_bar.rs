//! Single-row status bar across the bottom of the screen.
//!
//! Shows the current working directory and (if we're in a git repo) the
//! active branch. The data is gathered on App startup; live refresh comes
//! when we add filesystem/git watchers in a later milestone.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

pub struct StatusBar<'a> {
    pub cwd: &'a str,
    /// `Option<&str>` rather than `Option<String>` — we never need to own
    /// it here; App owns the canonical String and lends us a view.
    pub branch: Option<&'a str>,
    /// Working tree dirty (uncommitted changes)? Renders as a yellow `•`
    /// suffix after the branch when true. We only show it when `branch`
    /// is `Some` — a dirty marker without a branch context would be noise.
    pub dirty: bool,
}

impl<'a> Widget for StatusBar<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // Build the spans imperatively. A more functional `chain`/`collect`
        // shape works too; this is just easier to scan.
        let mut spans = vec![
            Span::raw(" "),
            Span::styled(self.cwd, Style::default().fg(Color::Cyan)),
        ];
        if let Some(branch) = self.branch {
            spans.push(Span::raw("  ·  "));
            spans.push(Span::styled(branch, Style::default().fg(Color::Magenta)));
            if self.dirty {
                // Tight spacing so the bullet reads as part of the
                // branch token, not a separate field.
                spans.push(Span::raw(" "));
                spans.push(Span::styled("•", Style::default().fg(Color::Yellow)));
            }
        }

        Paragraph::new(Line::from(spans))
            .style(Style::default().bg(Color::Black))
            .render(area, buf);
    }
}
