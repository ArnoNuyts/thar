//! Shared layout helpers for the message-and-buttons modals.
//!
//! The confirmation and update screens both wrap message lines above one
//! button row, so they share the same content width, row placement and line
//! renderer.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;

use crate::modal::ModalWidth;
use crate::modal::geometry::{self, ModalRect};

/// Usable text width inside a modal box.
pub(crate) fn content_width(width: ModalWidth, terminal_width: u16) -> u16 {
    geometry::content_width(width, terminal_width)
}

/// Body row of the button row below `lines` wrapped message lines.
///
/// One blank margin row separates the message from the buttons.
pub(crate) fn button_row(lines: usize) -> u16 {
    u16::try_from(lines).unwrap_or(u16::MAX).saturating_add(1)
}

/// Draw styled lines from the top of the body.
pub(crate) fn render_lines(frame: &mut Frame, rect: ModalRect, lines: &[(String, Style)]) {
    let content = rect.content();
    for (index, (line, style)) in lines.iter().enumerate() {
        let offset = u16::try_from(index).unwrap_or(u16::MAX);
        if offset >= rect.body.height {
            break;
        }
        let area = Rect::new(
            content.x,
            rect.body.y.saturating_add(offset),
            content.width,
            1,
        );
        frame.render_widget(Paragraph::new(Span::styled(line.as_str(), *style)), area);
    }
}
