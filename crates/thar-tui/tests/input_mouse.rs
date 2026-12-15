//! Mouse parity: row clicks, shift ranges, double clicks, action bar and wheel.
//!
//! Coordinates are 0-based terminal cells, matching crossterm and
//! [`thar_tui::layout::Layout`]. Every event is driven through
//! [`thar_tui::input::handle_mouse_event`], the same handler production uses.

use std::time::{Duration, Instant};

use thar_core::TodoId;
use thar_tui::input::{
    DOUBLE_CLICK_WINDOW, MouseInput, MouseKind, clicked_checkbox, handle_mouse_event,
};
use thar_tui::layout::{self, Layout};
use thar_tui::{App, Modal, ModalId, nav};

fn app_with(lines: &[&str], width: u16, height: u16) -> App {
    App::fixture(lines, width, height)
}

fn two_todos() -> App {
    // 40x12: list rows 0..9, action border at row 10, action content at row
    // 11. Rows: None header (y=0), one (y=1), two (y=2).
    app_with(&["one", "two"], 40, 12)
}

fn click(x: u16, y: u16, shift: bool) -> MouseInput {
    MouseInput {
        kind: MouseKind::LeftClick,
        x,
        y,
        shift,
    }
}

fn move_to(x: u16, y: u16) -> MouseInput {
    MouseInput {
        kind: MouseKind::Move,
        x,
        y,
        shift: false,
    }
}

fn wheel(kind: MouseKind) -> MouseInput {
    MouseInput {
        kind,
        x: 0,
        y: 1,
        shift: false,
    }
}

fn cursor_text(app: &App) -> Option<String> {
    app.selected_todo().map(|todo| todo.text.clone())
}

fn top_modal(app: &App) -> Option<ModalId> {
    app.modals().top().map(Modal::id)
}

#[test]
fn a_left_click_selects_the_todo_under_the_cursor() {
    let mut app = two_todos();
    let now = Instant::now();

    let last = handle_mouse_event(&mut app, click(0, 2, false), None, now);
    assert_eq!(cursor_text(&app).as_deref(), Some("two"));
    let last = last.expect("a click is recorded");
    assert_eq!(last.todo_id, Some(TodoId::new(1)));
    assert_eq!((last.x, last.y), (0, 2));
}

#[test]
fn a_click_on_a_header_or_outside_the_list_is_ignored() {
    let mut app = two_todos();
    let now = Instant::now();
    let before = app.cursor();

    // y=0 is the "None" header.
    let last = handle_mouse_event(&mut app, click(0, 0, false), None, now);
    assert_eq!(app.cursor(), before);
    assert_eq!(last.expect("recorded").todo_id, None);

    // The action-bar border is not the action content row.
    handle_mouse_event(&mut app, click(0, 10, false), None, now);
    assert_eq!(app.cursor(), before);

    // A click beyond the last row of the list.
    handle_mouse_event(&mut app, click(0, 9, false), None, now);
    assert_eq!(app.cursor(), before);
    assert_eq!(top_modal(&app), None);
    assert!(!app.should_quit());
}

#[test]
fn shift_click_extends_the_range_from_the_previous_cursor() {
    let mut app = two_todos();
    let now = Instant::now();

    handle_mouse_event(&mut app, click(0, 2, false), None, now);
    assert_eq!(cursor_text(&app).as_deref(), Some("two"));

    handle_mouse_event(&mut app, click(0, 1, true), None, now);
    assert_eq!(app.anchor(), Some(TodoId::new(1)));
    assert_eq!(app.range(), [TodoId::new(0), TodoId::new(1)]);
    assert_eq!(app.selected_todos().len(), 2);
    assert_eq!(cursor_text(&app).as_deref(), Some("one"));

    // A plain click collapses the range again.
    handle_mouse_event(&mut app, click(0, 2, false), None, now);
    assert!(app.range().is_empty());
    assert_eq!(app.anchor(), None);
}

#[test]
fn a_click_on_a_header_never_extends_a_range() {
    let mut app = two_todos();
    let now = Instant::now();

    nav::move_cursor(&mut app, 1, true);
    assert_eq!(app.range().len(), 2);

    handle_mouse_event(&mut app, click(0, 0, true), None, now);
    assert_eq!(app.range().len(), 2);
}

#[test]
fn a_double_click_on_the_text_opens_the_editor() {
    let mut app = two_todos();
    let now = Instant::now();

    let first = handle_mouse_event(&mut app, click(10, 1, false), None, now);
    assert_eq!(top_modal(&app), None);
    assert_eq!(cursor_text(&app).as_deref(), Some("one"));

    handle_mouse_event(
        &mut app,
        click(10, 1, false),
        first,
        now + DOUBLE_CLICK_WINDOW / 2,
    );
    assert_eq!(top_modal(&app), Some(ModalId::EditTodo));
    assert_eq!(cursor_text(&app).as_deref(), Some("one"));
}

#[test]
fn a_double_click_on_the_checkbox_toggles_and_marks_dirty() {
    let mut app = two_todos();
    let now = Instant::now();

    let first = handle_mouse_event(&mut app, click(3, 1, false), None, now);
    handle_mouse_event(
        &mut app,
        click(3, 1, false),
        first,
        now + Duration::from_millis(100),
    );
    assert_eq!(top_modal(&app), None);
    assert!(app.todos()[0].is_done());
    assert!(app.is_dirty());
}

#[test]
fn clicks_outside_the_double_click_window_are_two_single_clicks() {
    let mut app = two_todos();
    let now = Instant::now();

    let first = handle_mouse_event(&mut app, click(0, 1, false), None, now);
    handle_mouse_event(
        &mut app,
        click(0, 1, false),
        first,
        now + DOUBLE_CLICK_WINDOW + Duration::from_millis(1),
    );
    assert_eq!(top_modal(&app), None);
    assert!(!app.is_dirty());
}

#[test]
fn a_click_on_another_row_is_not_a_double_click() {
    let mut app = two_todos();
    let now = Instant::now();

    let first = handle_mouse_event(&mut app, click(0, 1, false), None, now);
    handle_mouse_event(
        &mut app,
        click(0, 2, false),
        first,
        now + Duration::from_millis(100),
    );
    assert_eq!(top_modal(&app), None);
    assert_eq!(cursor_text(&app).as_deref(), Some("two"));
}

#[test]
fn a_shift_click_never_counts_as_a_double_click() {
    let mut app = two_todos();
    let now = Instant::now();

    let first = handle_mouse_event(&mut app, click(0, 1, false), None, now);
    handle_mouse_event(
        &mut app,
        click(0, 1, true),
        first,
        now + Duration::from_millis(100),
    );
    assert_eq!(top_modal(&app), None);
    assert_eq!(app.range(), [TodoId::new(0)]);
    assert_eq!(app.anchor(), Some(TodoId::new(0)));
}

#[derive(Clone, Copy)]
enum ActionEffect {
    Menu,
    Quit,
    New,
    Edit,
    Search,
    Nothing,
}

#[test]
fn action_bar_clicks_map_to_their_command() {
    let layout = Layout::new(40, 12, false);
    let y = layout.action_row();
    let cases = [
        (0, ActionEffect::Menu),
        (9, ActionEffect::Quit),
        (18, ActionEffect::New),
        (26, ActionEffect::Edit),
        (35, ActionEffect::Search),
        (46, ActionEffect::Nothing),
    ];

    for (x, effect) in cases {
        let mut app = two_todos();
        let before = app.cursor();
        let last = handle_mouse_event(&mut app, click(x, y, false), None, Instant::now());
        assert!(last.is_none(), "action clicks are not row clicks at {x}");
        assert_eq!(app.cursor(), before, "column {x}");
        match effect {
            ActionEffect::Menu => assert_eq!(top_modal(&app), Some(ModalId::TodoMenu)),
            ActionEffect::Quit => assert!(app.should_quit()),
            ActionEffect::New => assert_eq!(top_modal(&app), Some(ModalId::CreateTodo)),
            ActionEffect::Edit => assert_eq!(top_modal(&app), Some(ModalId::EditTodo)),
            ActionEffect::Search => assert!(app.search().focused()),
            ActionEffect::Nothing => {
                assert_eq!(top_modal(&app), None);
                assert!(!app.should_quit());
            }
        }
    }
}

#[test]
fn action_bar_covers_every_layout_segment() {
    // The hit-test must agree with the shared table, including its boundaries.
    let layout = Layout::new(40, 12, false);
    let row = layout.action_row();
    for (index, (key, label, command)) in layout::ACTION_ITEMS.iter().enumerate() {
        let start: u16 = layout::ACTION_ITEMS[..index]
            .iter()
            .map(|(key, label, _)| layout::action_item_width(key, label))
            .sum();
        let end = start + layout::action_item_width(key, label) - 1;
        assert_eq!(layout.action_item_at_cell(start, row), Some(*command));
        assert_eq!(layout.action_item_at_cell(end, row), Some(*command));
    }
}

#[test]
fn wheel_scrolls_only_while_the_list_owns_focus() {
    let lines: Vec<String> = (1..=20).map(|n| format!("task {n:02}")).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let mut app = app_with(&refs, 40, 12);
    // 10 list rows, 21 row-model rows, so the maximum offset is 11.
    let now = Instant::now();

    app.set_offset(5);
    handle_mouse_event(&mut app, wheel(MouseKind::WheelUp), None, now);
    assert_eq!(app.offset(), 4);
    handle_mouse_event(&mut app, wheel(MouseKind::WheelDown), None, now);
    assert_eq!(app.offset(), 5);

    app.set_offset(0);
    handle_mouse_event(&mut app, wheel(MouseKind::WheelUp), None, now);
    assert_eq!(app.offset(), 0);

    app.set_offset(app.max_offset());
    assert_eq!(app.offset(), 11);
    handle_mouse_event(&mut app, wheel(MouseKind::WheelDown), None, now);
    assert_eq!(app.offset(), 11);

    app.set_search_focused(true);
    app.set_offset(5);
    handle_mouse_event(&mut app, wheel(MouseKind::WheelUp), None, now);
    assert_eq!(app.offset(), 5);
    handle_mouse_event(&mut app, wheel(MouseKind::WheelDown), None, now);
    assert_eq!(app.offset(), 5);
}

#[test]
fn mouse_motion_tracks_the_action_bar_hover_without_a_command() {
    let mut app = two_todos();
    let y = app.layout().action_row();
    let cursor = app.cursor();

    let last = handle_mouse_event(&mut app, move_to(0, y), None, Instant::now());
    assert!(last.is_none());
    assert_eq!(app.hovered_action_index(app.layout()), Some(0));
    assert_eq!(app.cursor(), cursor);

    // Each boundary uses the same window as the click hit-test.
    handle_mouse_event(&mut app, move_to(9, y), None, Instant::now());
    assert_eq!(app.hovered_action_index(app.layout()), Some(1));
    handle_mouse_event(&mut app, move_to(35, y), None, Instant::now());
    assert_eq!(app.hovered_action_index(app.layout()), Some(4));

    // Wheel events scroll without moving the pointer, so the hover stays.
    handle_mouse_event(&mut app, wheel(MouseKind::WheelDown), None, Instant::now());
    assert_eq!(app.hovered_action_index(app.layout()), Some(4));

    // Leaving the action row clears the hover and keeps the list untouched.
    handle_mouse_event(&mut app, move_to(0, 0), None, Instant::now());
    assert_eq!(app.hovered_action_index(app.layout()), None);
    assert_eq!(app.cursor(), cursor);
}

#[test]
fn a_left_click_tracks_the_action_bar_hover() {
    let mut app = two_todos();
    let y = app.layout().action_row();

    handle_mouse_event(&mut app, click(9, y, false), None, Instant::now());
    assert_eq!(app.hovered_action_index(app.layout()), Some(1));
}

#[test]
fn an_open_modal_suppresses_the_action_bar_hover() {
    let mut app = two_todos();
    let y = app.layout().action_row();
    handle_mouse_event(&mut app, move_to(35, y), None, Instant::now());
    assert_eq!(app.hovered_action_index(app.layout()), Some(4));

    app.open_modal(ModalId::CreateTodo);
    assert_eq!(app.hovered_action_index(app.layout()), None);
}

#[test]
fn clicked_checkbox_matches_the_layout_table() {
    let app = app_with(&["one"], 40, 12);
    let columns = layout::checkbox_columns(app.max_todo_number_digits());
    assert_eq!(columns, 3..=5);

    assert!(clicked_checkbox(&app, 3));
    assert!(clicked_checkbox(&app, 4));
    assert!(clicked_checkbox(&app, 5));
    assert!(!clicked_checkbox(&app, 0));
    assert!(!clicked_checkbox(&app, 2));
    assert!(!clicked_checkbox(&app, 6));
}

#[test]
fn clicked_checkbox_follows_the_widest_todo_number() {
    let lines: Vec<String> = (1..=100).map(|n| format!("task {n:03}")).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let app = app_with(&refs, 40, 12);
    assert_eq!(app.max_todo_number_digits(), 3);

    let columns = layout::checkbox_columns(3);
    assert_eq!(columns, 5..=7);
    for column in columns.clone() {
        assert!(clicked_checkbox(&app, column), "column {column}");
    }
    assert!(!clicked_checkbox(&app, columns.start() - 1));
    assert!(!clicked_checkbox(&app, columns.end() + 1));
}

#[test]
fn clicking_a_row_while_search_is_focused_focuses_the_list() {
    let mut app = app_with(&["one"], 40, 12);
    app.set_search_focused(true);
    // With the search bar visible the list starts on row 2.
    assert_eq!(app.layout().list_top, 2);

    handle_mouse_event(&mut app, click(0, 3, false), None, Instant::now());
    assert!(!app.search().focused());
    assert_eq!(cursor_text(&app).as_deref(), Some("one"));
}

#[test]
fn a_search_bar_click_is_not_a_row_click() {
    let mut app = app_with(&["one", "two"], 40, 12);
    app.set_search_focused(true);
    let before = app.cursor();

    handle_mouse_event(&mut app, click(0, 0, false), None, Instant::now());
    assert_eq!(app.cursor(), before);
    assert!(app.search().focused());
}
