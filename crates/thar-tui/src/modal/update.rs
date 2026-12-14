//! The update-available screen.
//!
//! Ported from `components/UpdateModal.tsx`. This build has no update check and
//! no self-update: the screen renders an [`UpdateModel`] the host supplies, and
//! "Update now" only records intent with a bounded toast. The network work,
//! the skip cache and `thar update` arrive with a future release.
//!
//! Layout: four content lines (version, install method, command, release
//! notes), a blank margin row, then the button row. The width is 70% and the
//! mouse map splits the button row proportionally between the visible actions.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};

use crate::event::MouseInput;
use crate::modal::buttons::Row;
use crate::modal::geometry::ModalRect;
use crate::modal::text;
use crate::modal::{Action, Modal, ModalId, ModalWidth, Outcome, message_modal};
use crate::theme;

/// Toast shown by "Update now" while the updater is unavailable in this build.
pub const SELF_UPDATE_MESSAGE: &str = "Self-update is not available in this build";

/// How the running binary was installed, mirroring `logic/install-method.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// `npm install -g`.
    NpmGlobal,
    /// `pnpm add -g`.
    PnpmGlobal,
    /// `yarn global add`.
    YarnGlobal,
    /// `bun add -g`.
    BunGlobal,
    /// Volta.
    Volta,
    /// `npx`.
    Npx,
    /// `pnpm dlx`.
    PnpmDlx,
    /// `bunx`.
    Bunx,
    /// Homebrew.
    Homebrew,
    /// Scoop.
    Scoop,
    /// A source checkout.
    Dev,
    /// A single executable.
    Sea,
    /// Not detected.
    Unknown,
}

impl InstallKind {
    /// The label the Ink modal shows.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::NpmGlobal => "npm (global)",
            Self::PnpmGlobal => "pnpm (global)",
            Self::YarnGlobal => "yarn (global)",
            Self::BunGlobal => "bun (global)",
            Self::Volta => "Volta",
            Self::Npx => "npx (ephemeral)",
            Self::PnpmDlx => "pnpm dlx (ephemeral)",
            Self::Bunx => "bunx (ephemeral)",
            Self::Homebrew => "Homebrew",
            Self::Scoop => "Scoop",
            Self::Dev => "development checkout",
            Self::Sea => "single executable",
            Self::Unknown => "unknown",
        }
    }
}

/// Everything the update screen needs, supplied by the host.
///
/// `App::update_model` is `None` by default; the list's `u` key only opens the
/// screen when the host has set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateModel {
    /// Running version.
    pub current_version: String,
    /// Latest published version, when known.
    pub latest_version: Option<String>,
    /// Detected install method.
    pub install_kind: InstallKind,
    /// Command that would update this install.
    pub command: String,
    /// Release-notes URL.
    pub release_url: String,
    /// True when this install can update itself.
    pub can_self_update: bool,
}

impl Default for UpdateModel {
    fn default() -> Self {
        Self {
            current_version: "0.0.0".to_owned(),
            latest_version: None,
            install_kind: InstallKind::Unknown,
            command: String::new(),
            release_url: String::new(),
            can_self_update: false,
        }
    }
}

impl UpdateModel {
    /// The four content lines, in the Ink order.
    #[must_use]
    pub fn content(&self) -> String {
        self.source_lines().join("\n")
    }

    fn source_lines(&self) -> [String; 4] {
        let latest = self.latest_version.as_deref().unwrap_or("unknown");
        [
            format!("Current: v{}  →  Latest: v{latest}", self.current_version),
            format!("Install method: {}", self.install_kind.describe()),
            format!("Command: {}", self.command),
            format!("Release notes: {}", self.release_url),
        ]
    }
}

/// One button on the update screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateAction {
    UpdateNow,
    Later,
    Skip,
}

impl UpdateAction {
    const fn label(self) -> &'static str {
        match self {
            Self::UpdateNow => "Update now",
            Self::Later => "Later",
            Self::Skip => "Skip this version",
        }
    }
}

/// The update-available screen.
pub struct UpdateModal {
    model: UpdateModel,
    /// Shared button row, in [`UpdateModal::actions`] order.
    buttons: Row,
    terminal_width: u16,
}

impl UpdateModal {
    /// An update screen sized for the terminal it will open in.
    #[must_use]
    pub fn new(model: UpdateModel, terminal_width: u16) -> Self {
        Self {
            model,
            buttons: Row::default(),
            terminal_width,
        }
    }

    /// The model this screen renders.
    #[must_use]
    pub fn model(&self) -> &UpdateModel {
        &self.model
    }

    fn width_for(&self) -> ModalWidth {
        ModalWidth::Percent(70)
    }

    /// The visible actions, which depend on whether self-update is possible.
    fn actions(&self) -> Vec<UpdateAction> {
        if self.model.can_self_update {
            vec![
                UpdateAction::UpdateNow,
                UpdateAction::Later,
                UpdateAction::Skip,
            ]
        } else {
            vec![UpdateAction::Later, UpdateAction::Skip]
        }
    }

    fn styled_content_lines(&self) -> Vec<(String, Style)> {
        let base = Style::default()
            .fg(theme::FOREGROUND)
            .bg(theme::MODAL_BACKGROUND);
        let styles = [
            base,
            base.fg(theme::MUTED).add_modifier(Modifier::DIM),
            base,
            base.fg(theme::INFO),
        ];
        let width = self.content_width();
        self.model
            .source_lines()
            .into_iter()
            .zip(styles)
            .flat_map(|(line, style)| {
                text::wrap(line.as_str(), width)
                    .into_iter()
                    .map(move |wrapped| (wrapped, style))
            })
            .collect()
    }

    fn content_lines(&self) -> Vec<String> {
        self.styled_content_lines()
            .into_iter()
            .map(|(line, _)| line)
            .collect()
    }

    fn content_width(&self) -> u16 {
        message_modal::content_width(self.width_for(), self.terminal_width)
    }

    fn button_row(&self) -> u16 {
        message_modal::button_row(self.content_lines().len())
    }

    fn activate(&self, index: usize) -> Outcome {
        match self.actions().get(index) {
            Some(UpdateAction::UpdateNow) => Outcome::Actions(vec![
                Action::Close,
                Action::Toast(SELF_UPDATE_MESSAGE.to_owned()),
            ]),
            Some(UpdateAction::Skip) => {
                let version = self
                    .model
                    .latest_version
                    .as_deref()
                    .unwrap_or("this version");
                Outcome::Actions(vec![
                    Action::Close,
                    Action::Toast(format!("Skipped v{version}")),
                ])
            }
            Some(UpdateAction::Later) => Outcome::Close,
            None => Outcome::Continue,
        }
    }
}

impl Modal for UpdateModal {
    fn id(&self) -> ModalId {
        ModalId::Update
    }

    fn title(&self) -> &str {
        "Update available"
    }

    fn width(&self) -> ModalWidth {
        self.width_for()
    }

    fn body_rows(&self) -> u16 {
        u16::try_from(self.content_lines().len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
    }

    fn resize(&mut self, width: u16, _height: u16) {
        self.terminal_width = width;
    }

    fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if key.code == KeyCode::Esc {
            return Outcome::Close;
        }
        self.buttons
            .on_key(key, self.actions().len())
            .map_or(Outcome::Continue, |index| self.activate(index))
    }

    fn handle_mouse(&mut self, rect: ModalRect, mouse: MouseInput) -> Outcome {
        self.buttons
            .on_mouse(rect, self.button_row(), self.actions().len(), mouse)
            .map_or(Outcome::Continue, |index| self.activate(index))
    }

    fn render(&self, frame: &mut Frame, rect: ModalRect) {
        let styled = self.styled_content_lines();
        let (lines, styles): (Vec<String>, Vec<Style>) = styled.into_iter().unzip();
        let base = Style::default()
            .fg(theme::FOREGROUND)
            .bg(theme::MODAL_BACKGROUND);
        message_modal::render_lines(frame, rect, &lines, |index| {
            styles.get(index).copied().unwrap_or(base)
        });

        let labels: Vec<&str> = self.actions().iter().map(|action| action.label()).collect();
        super::buttons::render(
            frame,
            rect,
            self.button_row(),
            &labels,
            self.buttons.selected,
            self.buttons.hovered,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{InstallKind, SELF_UPDATE_MESSAGE, UpdateModal, UpdateModel};
    use crate::event::{MouseInput, MouseKind};
    use crate::modal::{Action, Modal, ModalId, Outcome, message_modal};
    use crate::theme;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Modifier;

    fn model(can_self_update: bool) -> UpdateModel {
        UpdateModel {
            current_version: "0.4.0".to_owned(),
            latest_version: Some("0.5.0".to_owned()),
            install_kind: InstallKind::NpmGlobal,
            command: "npm install -g @arnoarnoarno/thar@latest".to_owned(),
            release_url: "https://github.com/ArnoNuyts/thar/releases/tag/v0.5.0".to_owned(),
            can_self_update,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn actions(outcome: Outcome) -> Vec<Action> {
        match outcome {
            Outcome::Actions(actions) => actions,
            _ => panic!("expected actions"),
        }
    }

    #[test]
    fn the_content_lines_match_the_ink_modal() {
        let content = model(true).content();
        assert!(content.contains("Current: v0.4.0  →  Latest: v0.5.0"));
        assert!(content.contains("Install method: npm (global)"));
        assert!(content.contains("Command: npm install -g"));
        assert!(content.contains("Release notes: https://github.com/"));
        assert_eq!(InstallKind::Npx.describe(), "npx (ephemeral)");
        assert_eq!(InstallKind::Homebrew.describe(), "Homebrew");
        assert_eq!(InstallKind::Unknown.describe(), "unknown");
    }

    #[test]
    fn the_screen_is_seventy_percent_wide_and_has_four_chrome_rows() {
        let modal = UpdateModal::new(model(true), 100);
        assert_eq!(modal.id(), ModalId::Update);
        assert_eq!(modal.title(), "Update available");
        assert_eq!(modal.width().resolve(100), 70);
        // The long release URL wraps at 65 content columns, so the body is five
        // content lines plus the margin and button rows.
        assert_eq!(modal.body_rows(), 7);
    }

    #[test]
    fn self_updatable_installs_offer_three_actions() {
        let mut modal = UpdateModal::new(model(true), 100);
        assert_eq!(modal.actions().len(), 3);
        assert_eq!(
            actions(modal.handle_key(key(KeyCode::Enter))),
            vec![Action::Close, Action::Toast(SELF_UPDATE_MESSAGE.to_owned())]
        );

        // Later is the second action and only closes.
        let mut modal = UpdateModal::new(model(true), 100);
        modal.handle_key(key(KeyCode::Tab));
        assert!(matches!(
            modal.handle_key(key(KeyCode::Enter)),
            Outcome::Close
        ));

        // Skip is the third and reports the version.
        let mut modal = UpdateModal::new(model(true), 100);
        modal.handle_key(key(KeyCode::Tab));
        modal.handle_key(key(KeyCode::Tab));
        assert_eq!(
            actions(modal.handle_key(key(KeyCode::Enter))),
            vec![Action::Close, Action::Toast("Skipped v0.5.0".to_owned())]
        );
    }

    #[test]
    fn ephemeral_installs_have_no_update_now() {
        let mut modal = UpdateModal::new(model(false), 100);
        assert_eq!(modal.actions().len(), 2);
        // The first action is Later.
        assert!(matches!(
            modal.handle_key(key(KeyCode::Enter)),
            Outcome::Close
        ));
        modal.handle_key(key(KeyCode::Tab));
        assert_eq!(
            actions(modal.handle_key(key(KeyCode::Enter))),
            vec![Action::Close, Action::Toast("Skipped v0.5.0".to_owned())]
        );
    }

    #[test]
    fn escape_closes_and_tab_wraps() {
        let mut modal = UpdateModal::new(model(true), 100);
        modal.handle_key(key(KeyCode::Left));
        assert_eq!(modal.buttons.selected, 2);
        modal.handle_key(key(KeyCode::Right));
        assert_eq!(modal.buttons.selected, 0);
        assert!(matches!(
            modal.handle_key(key(KeyCode::Esc)),
            Outcome::Close
        ));
    }

    #[test]
    fn the_mouse_map_is_proportional() {
        let mut modal = UpdateModal::new(model(true), 100);
        let rect = message_modal::geometry(100, 30, modal.width(), modal.body_rows());
        let button_y = rect.body.y + modal.button_row();
        // 70 wide with three actions over the 65 content columns: 0..=20
        // update, 21..=41 later, 42..=64 skip.
        let hover = MouseInput {
            kind: MouseKind::Move,
            x: rect.area.x + 50,
            y: button_y + 1,
            shift: false,
        };
        assert!(matches!(modal.handle_mouse(rect, hover), Outcome::Continue));
        assert_eq!(modal.buttons.hovered, Some(2));

        let click = MouseInput {
            kind: MouseKind::LeftClick,
            x: rect.area.x + 10,
            y: button_y + 1,
            shift: false,
        };
        assert_eq!(
            actions(modal.handle_mouse(rect, click)),
            vec![Action::Close, Action::Toast(SELF_UPDATE_MESSAGE.to_owned())]
        );
    }

    #[test]
    fn styles_follow_the_source_lines_when_the_first_line_wraps() {
        let modal = UpdateModal::new(model(true), 40);
        assert!(modal.body_rows() > 6, "the first source line must wrap");
        let rect = message_modal::geometry(40, 30, modal.width(), modal.body_rows());
        let mut terminal = Terminal::new(TestBackend::new(40, 30)).expect("test terminal");
        terminal
            .draw(|frame| modal.render(frame, rect))
            .expect("draw succeeds");
        let buffer = terminal.backend().buffer();
        let row_text = |y: u16| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        let y = (0..buffer.area.height)
            .find(|&y| row_text(y).contains("Install method"))
            .expect("second source line is rendered");
        let x = (0..buffer.area.width)
            .find(|&x| buffer[(x, y)].symbol() == "I")
            .expect("first cell of the install line");
        assert_eq!(buffer[(x, y)].style().fg, Some(theme::MUTED));
        assert!(
            buffer[(x, y)].style().add_modifier.contains(Modifier::DIM),
            "the install-method line must be dim"
        );
    }
}
