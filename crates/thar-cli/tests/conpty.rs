//! Windows ConPTY integration tests for the `thar-rs` TUI.
//!
//! The Unix suite lives in `tests/pty`; this target drives the same binary
//! through portable-pty's ConPTY backend and covers the Windows-only input
//! paths: raw UTF-8 pastes, lone releases, AltGr normalization, key rollover and
//! Shift+Tab in the delete confirmation.
#![cfg(windows)]

#[path = "pty/session.rs"]
#[allow(dead_code)]
mod session;
#[path = "support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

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

fn open_with(contents: &str) -> (TempDir, PathBuf, Session) {
    let directory = TempDir::new("conpty");
    let path = directory.write("todo.txt", contents.as_bytes());
    let session = Session::open(&path);
    session.wait_todo_text("one");
    (directory, path, session)
}

fn quit_and_read(session: &mut Session, path: &Path) -> String {
    session.send(char_event('q').as_bytes());
    assert_eq!(session.wait_exit(TIMEOUT).exit_code(), 0);
    std::fs::read_to_string(path).expect("read saved file")
}

/// Two busy threads that slow ConPTY reads while a paste arrives.
struct LoadGuard {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl LoadGuard {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..2)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut value = 1u64;
                    while !stop.load(Ordering::Relaxed) {
                        value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        std::hint::black_box(value);
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// The exact first screen row for a search bar holding `query` at [`COLS`].
fn search_row(query: &str) -> String {
    let mut row = format!(" / {query}");
    row.push_str(&" ".repeat(usize::from(COLS) - 3 - row.len()));
    row.push_str(" / ");
    row
}

#[test]
fn quit_wins_over_a_space_in_the_same_write() {
    let (_directory, path, mut session) = open_with("one\n");

    let mut input = char_event('q');
    input.push_str(&char_event(' '));
    session.send(input.as_bytes());

    assert_eq!(session.wait_exit(TIMEOUT).exit_code(), 0);
    assert_eq!(
        std::fs::read_to_string(&path).expect("read saved file"),
        "one\n"
    );
}

#[test]
fn a_multiline_paste_with_smart_quotes_is_one_paste() {
    let (_directory, path, mut session) = open_with("one\n");

    let paste = "“ab” one\nline two — x\nthird …\n";
    session.send(paste.as_bytes());

    for line in ["“ab” one", "line two — x", "third …"] {
        session.wait_todo_text(line);
    }

    let saved = quit_and_read(&mut session, &path);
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
fn a_paste_over_one_kib_keeps_every_line_and_space() {
    let (_directory, path, mut session) = open_with("one\n");
    let _load = LoadGuard::start();

    let lines: Vec<String> = (0..12)
        .map(|index| format!(
            "line {index:02} with enough words to pass one kibibyte together and still keep every trailing space intact"
        ))
        .collect();
    let paste = format!("{}\n", lines.join("\n"));
    assert!(paste.len() > 1024, "paste is {} bytes", paste.len());
    session.send(paste.as_bytes());

    session.wait_text("Paste Multiple Todos");
    session.wait_text("Are you sure you want to paste 12 todos?");
    session.send(key_event(VK_RETURN, SCAN_RETURN, u32::from('\r'), 0).as_bytes());
    session.wait_no_text("Paste Multiple Todos");
    session.wait_todo_text("line 11 with enough words");

    let saved = quit_and_read(&mut session, &path);
    let saved_lines: Vec<&str> = saved.lines().collect();
    assert_eq!(saved_lines.len(), lines.len() + 1, "{saved:?}");
    assert_eq!(saved_lines[0], "one");
    for line in &lines {
        assert!(
            saved_lines.iter().any(|saved| saved.ends_with(line)),
            "missing complete pasted line {line:?}: {saved:?}"
        );
    }
}

#[test]
fn an_emoji_before_an_em_dash_keeps_the_dash() {
    let (_directory, path, mut session) = open_with("one\n");

    session.send("emoji 😀— done\n".as_bytes());
    session.wait_todo_text("emoji");

    let saved = quit_and_read(&mut session, &path);
    assert!(
        saved.lines().any(|line| line.ends_with("emoji 😀— done")),
        "the em dash after the emoji was lost: {saved:?}"
    );
}

#[test]
fn a_tab_inside_a_paste_stays_in_the_todo() {
    let (_directory, path, mut session) = open_with("one\n");

    session.send("alpha\tbeta gamma\n".as_bytes());
    session.wait_todo_text("alpha");

    let saved = quit_and_read(&mut session, &path);
    assert!(
        saved
            .lines()
            .any(|line| line.ends_with("alpha\tbeta gamma")),
        "the tab must stay inside the pasted line: {saved:?}"
    );
}

#[test]
fn cafe_rollover_types_each_character_once() {
    let (_directory, path, mut session) = open_with("one\n");

    session.send(char_event('n').as_bytes());
    session.wait_text("Create new todo");
    session.send(char_event('c').as_bytes());
    session.send(char_event('a').as_bytes());

    // Press f, let its drain time out, press the accented key, then release
    // both in the opposite order.
    session.send(win32_key(0, 0, u32::from('f'), true, 0).as_bytes());
    sleep(Duration::from_millis(40));
    session.send(win32_key(0, 0, u32::from('é'), true, 0).as_bytes());
    sleep(Duration::from_millis(40));
    session.send(win32_key(0, 0, u32::from('f'), false, 0).as_bytes());
    session.send(win32_key(0, 0, u32::from('é'), false, 0).as_bytes());

    session.wait_text("» café");
    session.send(key_event(VK_RETURN, SCAN_RETURN, u32::from('\r'), 0).as_bytes());
    session.wait_no_text("Create new todo");
    session.wait_todo_text("café");

    let saved = quit_and_read(&mut session, &path);
    assert!(
        saved.lines().any(|line| line.ends_with("café")),
        "missing typed todo: {saved:?}"
    );
}

#[test]
fn an_altgr_character_is_normalized_and_not_duplicated() {
    let (_directory, path, mut session) = open_with("one\n");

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
    let _ = quit_and_read(&mut session, &path);
}

#[test]
fn rolled_over_modifiers_do_not_type_an_extra_character() {
    let (_directory, path, mut session) = open_with("one\n");

    session.send(char_event('/').as_bytes());
    session.wait_row(0, &search_row(""));

    let mut shift_rollover = win32_key(0, 0, u32::from('2'), true, SHIFT_PRESSED);
    shift_rollover.push_str(&win32_key(0, 0, u32::from(' '), true, 0));
    shift_rollover.push_str(&win32_key(0, 0, u32::from('é'), false, 0));
    shift_rollover.push_str(&win32_key(0, 0, u32::from(' '), false, 0));
    session.send(shift_rollover.as_bytes());
    session.wait_row(0, &search_row("2 "));

    let escape = key_event(VK_ESCAPE, SCAN_ESCAPE, u32::from('\x1b'), 0);
    session.send(escape.as_bytes());
    session.send(escape.as_bytes());
    session.wait_no_text(" / 2 ");
    session.send(char_event('/').as_bytes());
    session.wait_row(0, &search_row(""));

    let mut altgr_rollover = win32_key(
        0,
        0,
        u32::from('@'),
        true,
        LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED,
    );
    altgr_rollover.push_str(&win32_key(0, 0, u32::from('a'), true, 0));
    altgr_rollover.push_str(&win32_key(0, 0, u32::from('à'), false, 0));
    altgr_rollover.push_str(&win32_key(0, 0, u32::from('a'), false, 0));
    session.send(altgr_rollover.as_bytes());
    session.wait_row(0, &search_row("@a"));
    assert!(
        !session.snapshot().text.contains('à'),
        "the AltGr release must not type a second character:\n{}",
        session.snapshot().text
    );

    session.send(escape.as_bytes());
    session.send(escape.as_bytes());
    session.wait_no_text(" / @a");
    let _ = quit_and_read(&mut session, &path);
}

#[test]
fn shift_tab_moves_the_selection_in_the_delete_confirmation() {
    let (_directory, path, mut session) = open_with("one\ntwo\n");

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

    assert_eq!(quit_and_read(&mut session, &path), "two\n");
}
