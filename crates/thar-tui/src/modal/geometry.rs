//! Centred modal geometry and hit-testing.
//!
//! The Ink modal is a 50%-wide (or fixed-width) box with three chrome rows
//! above the body (outer padding, title, body padding) and two below. Mouse
//! coordinates are the 0-based terminal cells of [`MouseInput`].
//!
//! The functions here are pure and independent of the active screen, so a
//! screen's mouse test and the renderer read the same rectangle.

use ratatui::layout::Rect;

use crate::event::MouseInput;
use crate::modal::Modal;

/// Rows above the body: outer padding, the title row, and body padding.
pub const TOP_CHROME: u16 = 3;
/// Rows below the body: body padding and outer padding.
pub const BOTTOM_CHROME: u16 = 2;

/// Width of a modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalWidth {
    /// A percentage of the terminal width, clamped to at least one cell.
    Percent(u16),
    /// A fixed number of cells.
    Cells(u16),
}

impl ModalWidth {
    /// Resolve the width for a terminal `available` cells wide.
    #[must_use]
    pub fn resolve(self, available: u16) -> u16 {
        match self {
            Self::Percent(percent) => {
                let width = u32::from(available) * u32::from(percent) / 100;
                u16::try_from(width).unwrap_or(available).max(1)
            }
            Self::Cells(cells) => cells.max(1),
        }
    }
}

/// The resolved rectangle of one modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModalRect {
    /// The whole modal box, including chrome.
    pub area: Rect,
    /// The body rows, where the screen draws.
    ///
    /// Starts after the outer padding and the accent bar, and includes the
    /// content-padding columns; screens inset one more cell for the text.
    pub body: Rect,
}

impl ModalRect {
    /// The drawable content area inside the body's side padding.
    #[must_use]
    pub fn content(&self) -> Rect {
        Rect::new(
            self.body.x.saturating_add(1),
            self.body.y,
            self.body.width.saturating_sub(2),
            self.body.height,
        )
    }
}

/// Usable text width inside a modal box.
///
/// The box keeps one outer padding column on each side, the accent-bar column,
/// and one content-padding column on each side, so the text is five columns
/// narrower than the box.
#[must_use]
pub fn content_width(width: ModalWidth, terminal_width: u16) -> u16 {
    width.resolve(terminal_width).saturating_sub(5)
}

/// Resolve the centred modal rectangle inside `terminal`.
#[must_use]
pub fn resolve(terminal: Rect, width: ModalWidth, body_rows: u16) -> ModalRect {
    let modal_width = width.resolve(terminal.width).min(terminal.width.max(1));
    let height = TOP_CHROME
        .saturating_add(body_rows)
        .saturating_add(BOTTOM_CHROME)
        .min(terminal.height.max(1));

    let left = terminal.width.saturating_sub(modal_width).saturating_div(2);
    // The Ink box puts the spare row above when the free space is odd.
    let top = terminal
        .height
        .saturating_sub(height)
        .saturating_add(1)
        .saturating_div(2);

    let area = Rect::new(
        terminal.x.saturating_add(left),
        terminal.y.saturating_add(top),
        modal_width,
        height,
    );
    let body_height = height.saturating_sub(TOP_CHROME + BOTTOM_CHROME);
    // The overlay draws a one-cell outer padding and the thick accent bar on
    // the left, so the body starts two columns in. Screens inset one more cell
    // on each side for the content-box padding.
    let body = Rect::new(
        area.x.saturating_add(2),
        area.y.saturating_add(TOP_CHROME),
        area.width.saturating_sub(3).max(1),
        body_height.min(body_rows),
    );
    ModalRect { area, body }
}

/// Resolve the centred modal rectangle for `modal` inside `area`.
#[must_use]
pub fn for_modal(area: Rect, modal: &dyn Modal) -> ModalRect {
    resolve(area, modal.width(), modal.body_rows())
}

/// Body-relative row for a 0-based mouse row, if it lands on a body row.
#[must_use]
pub fn body_row(rect: ModalRect, mouse: MouseInput) -> Option<u16> {
    let start = rect.body.y;
    let end = rect.body.y.saturating_add(rect.body.height);
    (start..end)
        .contains(&mouse.y)
        .then_some(mouse.y.saturating_sub(start))
}

/// Body-relative column for a 0-based mouse column.
#[must_use]
pub fn body_column(rect: ModalRect, mouse: MouseInput) -> Option<u16> {
    let start = rect.body.x;
    let end = rect.body.x.saturating_add(rect.body.width);
    (start..end)
        .contains(&mouse.x)
        .then_some(mouse.x.saturating_sub(start))
}

/// True when the mouse is inside the modal box.
#[must_use]
pub fn contains(rect: ModalRect, mouse: MouseInput) -> bool {
    rect.area
        .contains(ratatui::layout::Position::new(mouse.x, mouse.y))
}

#[cfg(test)]
mod tests {
    use super::{ModalWidth, TOP_CHROME, body_column, body_row, resolve};
    use crate::event::{MouseInput, MouseKind};
    use ratatui::layout::Rect;

    #[test]
    fn percent_widths_and_centring_match_the_ink_box() {
        let rect = resolve(Rect::new(0, 0, 100, 30), ModalWidth::Percent(50), 6);
        assert_eq!(rect.area.width, 50);
        assert_eq!(rect.area.x, 25);
        // 3 + 6 + 2 = 11 rows; (30 - 11 + 1) / 2 = 10.
        assert_eq!(rect.area.height, 11);
        assert_eq!(rect.area.y, 10);
        assert_eq!(rect.body.y, 10 + TOP_CHROME);
        assert_eq!(rect.body.height, 6);
        assert_eq!(rect.body.x, rect.area.x + 2);
        assert_eq!(rect.body.width, rect.area.width - 3);
        assert!(rect.body.x + rect.body.width <= rect.area.x + rect.area.width);
    }

    #[test]
    fn fixed_widths_and_tiny_terminals_are_clamped() {
        let rect = resolve(Rect::new(0, 0, 10, 4), ModalWidth::Cells(40), 20);
        assert_eq!(rect.area.width, 10);
        assert_eq!(rect.area.height, 4);
        assert!(rect.body.height <= rect.area.height);
    }

    #[test]
    fn body_hit_testing_uses_zero_based_coordinates() {
        let rect = resolve(Rect::new(0, 0, 100, 30), ModalWidth::Percent(50), 6);
        let first = MouseInput::at(MouseKind::LeftClick, rect.body.x, rect.body.y);
        assert_eq!(body_row(rect, first), Some(0));
        assert_eq!(body_column(rect, first), Some(0));
        assert_eq!(
            body_row(rect, MouseInput::at(MouseKind::LeftClick, 0, 0)),
            None
        );
    }
}
