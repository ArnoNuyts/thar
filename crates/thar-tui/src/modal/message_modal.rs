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
use crate::modal::geometry::ModalRect;

/// Usable text width inside a modal box.
///
/// The box keeps one outer padding column on each side, the accent-bar column,
/// and one content-padding column on each side, so the text is five columns
/// narrower than the box.
pub(crate) fn content_width(width: ModalWidth, terminal_width: u16) -> u16 {
    width.resolve(terminal_width).saturating_sub(5)
}

/// Body row of the button row below `lines` wrapped message lines.
///
/// One blank margin row separates the message from the buttons.
pub(crate) fn button_row(lines: usize) -> u16 {
    u16::try_from(lines).unwrap_or(u16::MAX).saturating_add(1)
}

/// Resolve the centred modal rectangle for a terminal size.
#[cfg(test)]
pub(crate) fn geometry(
    terminal_width: u16,
    terminal_height: u16,
    width: ModalWidth,
    body_rows: u16,
) -> ModalRect {
    crate::modal::geometry::resolve(
        Rect::new(0, 0, terminal_width, terminal_height),
        width,
        body_rows,
    )
}

/// Draw `lines` from the top of the body, styled by their line index.
pub(crate) fn render_lines(
    frame: &mut Frame,
    rect: ModalRect,
    lines: &[String],
    style_for_index: impl Fn(usize) -> Style,
) {
    let content_x = rect.body.x.saturating_add(1);
    let content_width = rect.body.width.saturating_sub(2);
    for (index, line) in lines.iter().enumerate() {
        let offset = u16::try_from(index).unwrap_or(u16::MAX);
        if offset >= rect.body.height {
            break;
        }
        let area = Rect::new(
            content_x,
            rect.body.y.saturating_add(offset),
            content_width,
            1,
        );
        frame.render_widget(
            Paragraph::new(Span::styled(line.as_str(), style_for_index(index))),
            area,
        );
    }
}
