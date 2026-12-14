//! Windows ConPTY integration tests for the `thar-rs` TUI.
//!
//! The Unix suite lives in `tests/pty`; this target drives the same binary
//! through portable-pty's ConPTY backend and covers the Windows-only input
//! paths: a paste split across ConPTY delivery gaps, AltGr normalization and
//! Shift+Tab in the delete confirmation.
#![cfg(windows)]

#[path = "pty/session.rs"]
#[allow(dead_code)]
mod session;
#[path = "support/mod.rs"]
mod support;

use session::{COLS, Session, TIMEOUT};
use support::TempDir;

const VK_ESCAPE: u16 = 0x1B;
const VK_RETURN: u16 = 0x0D;
const VK_TAB: u16 = 0x09;
const VK_DELETE: u16 = 0x2E;
const SCAN_ESCAPE: u16 = 0x01;
const SCAN_RETURN: u16 = 0x1C;
const SCAN_TAB: u16 = 0x0F;
const SCAN_DELETE: u16 = 0x53;
const SHIFT_PRESSED: u32 = 0x0010;
const LEFT_CTRL_PRESSED: u32 = 0x0008;
const RIGHT_ALT_PRESSED: u32 = 0x0001;

/// One win32-input-mode key record (`ESC[Vk;Sc;Uc;Kd;Cs;Rc_`).
fn win32_key(vk: u16, scan: u16, ch: u32, down: bool, modifiers: u32) -> String {
    format!("\x1b[{vk};{scan};{ch};{};{modifiers};1_", u8::from(down))
}

/// A press and release pair for one key.
fn key_event(vk: u16, scan: u16, ch: u32, modifiers: u32) -> String {
    let mut bytes = win32_key(vk, scan, ch, true, modifiers);
    bytes.push_str(&win32_key(vk, scan, ch, false, modifiers));
    bytes
}

/// A printable character typed without modifiers.
fn char_event(character: char) -> String {
    key_event(0, 0, u32::from(character), 0)
}

/// The key records a Windows paste delivers for `text`, with `\n` on Enter.
fn text_events(text: &str) -> String {
    let mut bytes = String::new();
    for character in text.chars() {
        match character {
            '\n' => bytes.push_str(&key_event(VK_RETURN, SCAN_RETURN, u32::from('\r'), 0)),
            character => bytes.push_str(&char_event(character)),
        }
    }
    bytes
}

/// The exact first screen row for a search bar holding `query` at [`COLS`].
fn search_row(query: &str) -> String {
    let mut row = format!(" / {query}");
    row.push_str(&" ".repeat(usize::from(COLS) - 3 - row.len()));
    row.push_str(" / ");
    row
}

#[test]
fn a_multiline_paste_with_smart_quotes_is_one_paste() {
    let directory = TempDir::new("conpty-paste");
    let path = directory.write("todo.txt", b"one\n");
    let mut session = Session::open(&path);
    session.wait_todo_text("one");

    let paste = "“ab” one\nline two — x\nthird …\n";
    session.send(text_events(paste).as_bytes());

    for line in ["“ab” one", "line two — x", "third …"] {
        session.wait_todo_text(line);
    }

    session.send(char_event('q').as_bytes());
    assert_eq!(session.wait_exit(TIMEOUT).exit_code(), 0);
    let saved = std::fs::read_to_string(&path).expect("read saved file");
    let lines: Vec<&str> = saved.lines().collect();
    assert_eq!(lines.len(), 4, "unexpected saved file: {saved:?}");
    assert_eq!(lines[0], "one", "unexpected saved file: {saved:?}");
    for expected in ["“ab” one", "line two — x", "third …"] {
        assert!(
            lines.iter().any(|line| line.ends_with(expected)),
            "missing pasted line {expected:?}: {saved:?}"
        );
    }
}

#[test]
fn an_altgr_character_is_normalized_and_not_duplicated() {
    let directory = TempDir::new("conpty-altgr");
    let path = directory.write("todo.txt", b"one\n");
    let mut session = Session::open(&path);
    session.wait_todo_text("one");

    session.send(char_event('/').as_bytes());
    session.wait_row(0, &search_row(""));

    // AZERTY AltGr+à types `@`; if AltGr is released first, the key-up carries
    // `à` instead. The normalized press must type `@` once and drop the
    // mismatched release.
    let mut altgr = win32_key(
        0,
        0,
        u32::from('@'),
        true,
        LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED,
    );
    altgr.push_str(&win32_key(0, 0, u32::from('à'), false, 0));
    session.send(altgr.as_bytes());
    session.wait_row(0, &search_row("@"));
    assert!(
        !session.snapshot().text.contains('à'),
        "the AltGr release must not type a second character:\n{}",
        session.snapshot().text
    );

    // Two escapes: the first closes any open suggestion list, the second
    // clears and blurs the search bar so `q` reaches the list keymap.
    let escape = key_event(VK_ESCAPE, SCAN_ESCAPE, u32::from('\x1b'), 0);
    session.send(escape.as_bytes());
    session.send(escape.as_bytes());
    session.wait_no_text(" / @");
    session.send(char_event('q').as_bytes());
    assert_eq!(session.wait_exit(TIMEOUT).exit_code(), 0);
}

#[test]
fn shift_tab_moves_the_selection_in_the_delete_confirmation() {
    let directory = TempDir::new("conpty-shift-tab");
    let path = directory.write("todo.txt", b"one\ntwo\n");
    let mut session = Session::open(&path);
    session.wait_todo_text("one");

    // Delete opens the confirmation with Confirm selected; Shift+Tab moves
    // backwards to Cancel, so Enter cancels without touching the file.
    session.send(key_event(VK_DELETE, SCAN_DELETE, 0, 0).as_bytes());
    session.wait_text("Delete Todo");
    session.wait_text("« Confirm »");
    session.send(key_event(VK_TAB, SCAN_TAB, u32::from('\t'), SHIFT_PRESSED).as_bytes());
    session.wait_text("« Cancel »");
    session.send(key_event(VK_RETURN, SCAN_RETURN, u32::from('\r'), 0).as_bytes());
    session.wait_no_text("Delete Todo");
    session.wait_todo_text("one");

    // Reopen, Tab to Cancel and Shift+Tab back to Confirm; Enter deletes.
    session.send(key_event(VK_DELETE, SCAN_DELETE, 0, 0).as_bytes());
    session.wait_text("Delete Todo");
    session.send(key_event(VK_TAB, SCAN_TAB, u32::from('\t'), 0).as_bytes());
    session.wait_text("« Cancel »");
    session.send(key_event(VK_TAB, SCAN_TAB, u32::from('\t'), SHIFT_PRESSED).as_bytes());
    session.wait_text("« Confirm »");
    session.send(key_event(VK_RETURN, SCAN_RETURN, u32::from('\r'), 0).as_bytes());
    session.wait_no_todo_text("one");
    session.wait_todo_text("two");

    session.send(char_event('q').as_bytes());
    assert_eq!(session.wait_exit(TIMEOUT).exit_code(), 0);
    assert_eq!(
        std::fs::read_to_string(&path).expect("read saved file"),
        "two\n"
    );
}
