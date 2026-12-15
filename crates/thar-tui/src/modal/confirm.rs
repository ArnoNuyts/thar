//! The yes/no confirmation screen.
//!
//! Ported from `components/ConfirmModal.tsx` and `components/Button.tsx`. The
//! screen is data-carrying: [`ConfirmRequest`] holds the follow-up [`Action`]s,
//! so the app can apply them after the modal releases its borrow. That keeps
//! the confirmation generic (delete, archive, paste) without a callback or a
//! second modal registry entry.
//!
//! Layout follows the Ink body: one row per wrapped message line, one blank
//! margin row, then the button row (`body_rows = lines + 2`). The buttons use
//! the shared [`super::buttons`] row, so the whole left half confirms and the
//! whole right half cancels, and hover/click behave like the create/edit and
//! update screens.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use thar_core::TodoId;

use crate::event::MouseInput;
use crate::modal::buttons::Row;
use crate::modal::geometry::ModalRect;
use crate::modal::text;
use crate::modal::{Action, Modal, ModalId, Outcome, message_modal};
use crate::theme;

/// One confirmation, including what to do on either answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// Title on the modal border.
    pub title: String,
    /// Question shown above the buttons.
    pub message: String,
    /// Action applied after the confirmation closes.
    pub confirm: Box<Action>,
    /// Optional action applied after a cancel.
    pub cancel: Option<Box<Action>>,
}

impl ConfirmRequest {
    /// A confirmation with a follow-up action.
    #[must_use]
    pub fn new(title: impl Into<String>, message: impl Into<String>, confirm: Action) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm: Box::new(confirm),
            cancel: None,
        }
    }

    /// The delete confirmation, with the Ink wording for one or many todos.
    #[must_use]
    pub fn delete(ids: Vec<TodoId>) -> Self {
        let many = ids.len() > 1;
        let title = if many { "Delete Todos" } else { "Delete Todo" };
        let message = if many {
            format!("Are you sure you want to delete {} todos?", ids.len())
        } else {
            "Are you sure you want to delete this todo?".to_owned()
        };
        Self::new(title, message, Action::Delete { ids })
    }

    /// The archive confirmation.
    #[must_use]
    pub fn archive() -> Self {
        Self::new(
            "Archive Completed",
            "Archive all completed todos to done.txt?",
            Action::ArchiveCompleted,
        )
    }

    /// The multi-line paste confirmation shown above ten lines.
    #[must_use]
    pub fn paste(lines: Vec<String>) -> Self {
        Self::new(
            "Paste Multiple Todos",
            format!("Are you sure you want to paste {} todos?", lines.len()),
            Action::PasteLines { lines },
        )
    }
}

/// Labels of the two buttons, in order.
pub const BUTTON_LABELS: [&str; 2] = ["Confirm", "Cancel"];

/// The confirmation screen.
pub struct ConfirmModal {
    request: ConfirmRequest,
    /// Shared button row: 0 confirms, 1 cancels.
    buttons: Row,
    terminal_width: u16,
}

impl ConfirmModal {
    /// A confirmation sized for the terminal it will open in.
    #[must_use]
    pub fn new(request: ConfirmRequest, terminal_width: u16) -> Self {
        Self {
            request,
            buttons: Row::default(),
            terminal_width,
        }
    }

    /// The request this screen will apply.
    #[must_use]
    pub fn request(&self) -> &ConfirmRequest {
        &self.request
    }

    /// Highlighted button (0 confirm, 1 cancel).
    #[must_use]
    pub fn selected(&self) -> usize {
        self.buttons.selected
    }

    /// Message lines at the current terminal width.
    fn message_lines(&self) -> Vec<String> {
        text::wrap(&self.request.message, self.content_width())
    }

    fn content_width(&self) -> u16 {
        message_modal::content_width(self.width(), self.terminal_width)
    }

    fn button_row(&self) -> u16 {
        message_modal::button_row(self.message_lines().len())
    }

    fn activate(&self, index: usize) -> Outcome {
        if index == 0 {
            Outcome::Actions(vec![Action::Close, (*self.request.confirm).clone()])
        } else if let Some(cancel) = self.request.cancel.as_deref() {
            Outcome::Actions(vec![Action::Close, cancel.clone()])
        } else {
            Outcome::Close
        }
    }
}

impl Modal for ConfirmModal {
    fn id(&self) -> ModalId {
        ModalId::Confirm
    }

    fn title(&self) -> &str {
        &self.request.title
    }

    fn body_rows(&self) -> u16 {
        u16::try_from(self.message_lines().len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
    }

    fn resize(&mut self, width: u16) {
        self.terminal_width = width;
    }

    fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if key.code == KeyCode::Esc {
            return self.activate(1);
        }
        self.buttons
            .on_key(key, BUTTON_LABELS.len())
            .map_or(Outcome::Continue, |index| self.activate(index))
    }

    fn handle_mouse(&mut self, rect: ModalRect, mouse: MouseInput) -> Outcome {
        self.buttons
            .on_mouse(rect, self.button_row(), BUTTON_LABELS.len(), mouse)
            .map_or(Outcome::Continue, |index| self.activate(index))
    }

    fn render(&self, frame: &mut Frame, rect: ModalRect) {
        let base = Style::default()
            .fg(theme::FOREGROUND)
            .bg(theme::MODAL_BACKGROUND);
        let lines: Vec<_> = self
            .message_lines()
            .into_iter()
            .map(|line| (line, base))
            .collect();
        message_modal::render_lines(frame, rect, &lines);

        super::buttons::render(
            frame,
            rect,
            self.button_row(),
            &BUTTON_LABELS,
            self.buttons.selected,
            self.buttons.hovered,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{BUTTON_LABELS, ConfirmModal, ConfirmRequest};
    use crate::event::{MouseInput, MouseKind};
    use crate::modal::geometry;
    use crate::modal::{Action, Modal, ModalId, Outcome};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    use thar_core::TodoId;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn modal() -> ConfirmModal {
        ConfirmModal::new(ConfirmRequest::archive(), 100)
    }

    fn actions(outcome: Outcome) -> Vec<Action> {
        match outcome {
            Outcome::Actions(actions) => actions,
            _ => panic!("expected actions"),
        }
    }

    #[test]
    fn the_exact_confirmation_strings_match_the_ink_commands() {
        let one = ConfirmRequest::delete(vec![TodoId::new(1)]);
        assert_eq!(one.title, "Delete Todo");
        assert_eq!(one.message, "Are you sure you want to delete this todo?");
        assert_eq!(
            *one.confirm,
            Action::Delete {
                ids: vec![TodoId::new(1)]
            }
        );

        let many = ConfirmRequest::delete(vec![TodoId::new(1), TodoId::new(2)]);
        assert_eq!(many.title, "Delete Todos");
        assert_eq!(many.message, "Are you sure you want to delete 2 todos?");

        let archive = ConfirmRequest::archive();
        assert_eq!(archive.title, "Archive Completed");
        assert_eq!(archive.message, "Archive all completed todos to done.txt?");

        let paste = ConfirmRequest::paste((0..12).map(|index| format!("todo {index}")).collect());
        assert_eq!(paste.title, "Paste Multiple Todos");
        assert_eq!(paste.message, "Are you sure you want to paste 12 todos?");
    }

    #[test]
    fn enter_confirms_and_escape_cancels() {
        let mut modal = modal();
        assert_eq!(modal.id(), ModalId::Confirm);
        assert_eq!(modal.title(), "Archive Completed");
        assert_eq!(modal.body_rows(), 3); // message, margin, buttons

        assert_eq!(
            actions(modal.handle_key(key(KeyCode::Enter))),
            vec![Action::Close, Action::ArchiveCompleted]
        );
        assert!(matches!(
            modal.handle_key(key(KeyCode::Esc)),
            Outcome::Close
        ));
    }

    #[test]
    fn tab_left_and_right_navigate_and_space_activates() {
        let mut modal = modal();
        assert_eq!(modal.selected(), 0);
        modal.handle_key(key(KeyCode::Tab));
        assert_eq!(modal.selected(), 1);
        modal.handle_key(key(KeyCode::Tab));
        assert_eq!(modal.selected(), 0);
        modal.handle_key(key(KeyCode::Left));
        assert_eq!(modal.selected(), 1);
        modal.handle_key(key(KeyCode::Right));
        assert_eq!(modal.selected(), 0);

        modal.handle_key(key(KeyCode::Tab));
        assert!(matches!(
            modal.handle_key(key(KeyCode::Char(' '))),
            Outcome::Close
        ));
        assert_eq!(BUTTON_LABELS, ["Confirm", "Cancel"]);
    }

    #[test]
    fn message_wrapping_sets_the_button_row() {
        let long = "a ".repeat(80);
        let modal = ConfirmModal::new(
            ConfirmRequest::new("Long", long, Action::ToggleHiddenView),
            80,
        );
        // 50% of 80 = 40 wide, 35 content columns, so 160 characters need 5
        // lines (79 * 2 = 158 plus the trailing space). The body is 5 + 2.
        assert_eq!(modal.body_rows(), 7);
    }

    #[test]
    fn clicking_the_left_half_confirms_and_the_right_half_cancels() {
        let mut modal = modal();
        let rect = geometry::for_modal(Rect::new(0, 0, 100, 30), &modal);
        let button_y = rect.body.y + modal.button_row();
        let content = rect.content();
        let left = MouseInput::at(MouseKind::LeftClick, content.x + 1, button_y);
        assert_eq!(
            actions(modal.handle_mouse(rect, left)),
            vec![Action::Close, Action::ArchiveCompleted]
        );

        let right = MouseInput::at(
            MouseKind::LeftClick,
            content.x + content.width - 1,
            button_y,
        );
        assert!(matches!(modal.handle_mouse(rect, right), Outcome::Close));
    }
}
