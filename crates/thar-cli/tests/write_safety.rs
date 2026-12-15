//! CP7 data-safety matrix: saves, external edits, reloads and recovery.
//!
//! Everything here runs against the real filesystem in a temporary directory,
//! and every time-dependent assertion uses an explicit [`Instant`] or a
//! condition wait; nothing sleeps for a fixed duration.
//!
//! The matrix mirrors the TypeScript oracle's
//! `unit-tests/todo-file-write-safety.test.ts` and
//! `unit-tests/todo-context-lifecycle.test.tsx`:
//!
//! 1. a read-only directory refuses the save and leaves the target untouched;
//! 2. an external edit between load and save is refused, external bytes intact;
//! 3. an external edit reloads into the new list;
//! 4. a touched-but-unchanged file does not reload (the byte compare runs);
//! 5. a save's own bytes do not reload, and a save inside the window is
//!    suppressed;
//! 6. a failed reload keeps the in-memory list, cancels the pending save and
//!    is not retried until the file changes again;
//! 7. a later successful reload clears the error and re-enables writes;
//! 8. a crash before the rename leaves the previous target bytes in place.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use thar_cli::file::{LoadError, LoadedFile, load_with_limits, read_bytes};
use thar_cli::sync::{FileSync, POLL_INTERVAL, RELOAD_DEBOUNCE, SELF_WRITE_WINDOW};
use thar_core::ReadLimits;
use thar_store::BackupPolicy;
use thar_tui::display::MAX_MESSAGE_CHARS;
use thar_tui::{Action, App};

use support::TempDir;

fn todo_texts(app: &App) -> Vec<&str> {
    app.todos().iter().map(|todo| todo.text.as_str()).collect()
}

/// Construct a watcher whose accepted bytes are the file as it is right now.
fn watch(path: &Path, now: Instant) -> FileSync {
    FileSync::new(
        path,
        ReadLimits::DEFAULT,
        std::fs::read(path).expect("read accepted bytes"),
        BackupPolicy::None,
        now,
    )
}

/// Set a file's modification time without changing its bytes.
fn set_modified(path: &Path, modified: SystemTime) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for timestamp");
    file.set_times(std::fs::FileTimes::new().set_modified(modified))
        .expect("set modification time");
}

fn entry_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("read directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
fn set_directory_mode(directory: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode))
        .expect("set directory mode");
}

/// True when the mode bits actually prevent writes.
///
/// Root and some container filesystems ignore the directory mode; the test
/// skips instead of reporting a false failure.
#[cfg(unix)]
fn mode_bits_are_enforced(directory: &Path) -> bool {
    let probe = directory.join(".thar-mode-probe");
    match std::fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            false
        }
        Err(_) => true,
    }
}

#[cfg(unix)]
#[test]
fn a_read_only_directory_refuses_the_save_and_keeps_the_target() {
    let root = TempDir::new("write-safety-readonly-dir");
    let locked = root.join("locked");
    std::fs::create_dir(&locked).expect("create locked directory");
    let target = locked.join("todo.txt");
    std::fs::write(&target, b"Locked\n").expect("seed target");

    set_directory_mode(&locked, 0o555);
    if !mode_bits_are_enforced(&locked) {
        set_directory_mode(&locked, 0o755);
        return;
    }

    let result = std::panic::catch_unwind(|| {
        let start = Instant::now();
        let mut sync = FileSync::new(
            &target,
            ReadLimits::DEFAULT,
            b"Locked\n".to_vec(),
            BackupPolicy::Bak,
            start,
        );
        let mut app = App::fixture(&["Locked"]);
        app.add_todos(&["new".to_owned()], start).expect("edit");

        sync.flush(&mut app, start);

        assert!(app.is_dirty());
        let toast = app.toast_message(start).expect("save failure toast");
        assert!(toast.starts_with("Save failed: "), "{toast:?}");

        // The target is byte-identical and nothing new was created, including
        // no backup and no leftover temporary file.
        assert_eq!(std::fs::read(&target).expect("read target"), b"Locked\n");
        assert_eq!(entry_names(&locked), ["todo.txt"]);
    });

    set_directory_mode(&locked, 0o755);
    result.expect("the read-only directory assertions");
}

#[test]
fn an_external_edit_between_load_and_save_is_refused() {
    let directory = TempDir::new("write-safety-external-edit");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let LoadedFile { bytes, .. } = load_with_limits(&path, &ReadLimits::DEFAULT).expect("load");
    let mut sync = FileSync::new(&path, ReadLimits::DEFAULT, bytes, BackupPolicy::None, start);
    let mut app = App::fixture(&["one"]);
    app.add_todos(&["mine".to_owned()], start).expect("edit");

    // Another program changes the file after this session loaded it.
    std::fs::write(&path, b"external\nedit from elsewhere\n").expect("external edit");

    sync.flush(&mut app, start);
    assert_eq!(
        std::fs::read(&path).expect("read target"),
        b"external\nedit from elsewhere\n"
    );
    assert!(app.is_dirty());
    let toast = app.toast_message(start).expect("save failure toast");
    assert!(toast.starts_with("Save failed: "), "{toast:?}");
    assert!(toast.contains("changed on disk"), "{toast:?}");
    assert!(sync.finish(&mut app, start).is_err());
    assert_eq!(
        std::fs::read(&path).expect("read target"),
        b"external\nedit from elsewhere\n"
    );
    assert!(app.is_dirty());
    assert_eq!(entry_names(directory.path()), ["todo.txt"]);
}

#[test]
fn an_external_edit_reloads_into_the_new_list() {
    let directory = TempDir::new("write-safety-reload");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["one"]);
    std::fs::write(&path, b"one\ntwo\nexternal\n").expect("external edit");

    // The first poll sees the new stamp and arms the debounce; it must not read
    // yet, so neither the app nor the list changes before the quiet period ends.
    sync.apply(&mut app, start + POLL_INTERVAL);
    sync.apply(
        &mut app,
        start + POLL_INTERVAL + RELOAD_DEBOUNCE - Duration::from_millis(1),
    );
    assert_eq!(todo_texts(&app), ["one"]);
    assert!(app.load_error().is_none());

    let reloaded_at = apply_until(
        &mut app,
        &mut sync,
        start + POLL_INTERVAL + RELOAD_DEBOUNCE,
        |app| todo_texts(app) == ["one", "two", "external"],
    );
    assert_eq!(app.toast_message(reloaded_at), Some("File reloaded"));
    assert!(!app.is_dirty());
    assert!(app.load_error().is_none());
}

#[test]
fn deleting_an_empty_file_after_startup_is_unreadable() {
    let directory = TempDir::new("write-safety-empty-delete");
    let path = directory.write("todo.txt", b"");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(std::iter::empty::<&str>());

    // The startup comparison accepts the empty file.
    sync.apply(&mut app, start + POLL_INTERVAL);
    sync.apply(&mut app, start + POLL_INTERVAL + RELOAD_DEBOUNCE);
    assert!(app.load_error().is_none());

    // Deleting the (still empty) file is a real difference.
    std::fs::remove_file(&path).expect("delete the file");
    let failed_at = apply_until(
        &mut app,
        &mut sync,
        start + Duration::from_secs(20),
        |app| app.load_error().is_some(),
    );
    assert!(!app.writable());
    assert!(app.toast_message(failed_at).is_some());
    assert!(!path.exists());
}

#[test]
fn a_touched_but_unchanged_file_is_read_once_and_does_not_reload() {
    let directory = TempDir::new("write-safety-touch");
    let path = directory.write("todo.txt", b"one\ntwo\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["one", "two"]);
    app.add_todos(&["queued".to_owned()], start).expect("edit");

    // An editor or sync client rewrites the same bytes. The stamp changes, so
    // the watcher reads the file and rejects it by content comparison.
    set_modified(&path, SystemTime::now() + Duration::from_secs(60));

    sync.apply(&mut app, start + POLL_INTERVAL);
    let checked_at = start + POLL_INTERVAL + RELOAD_DEBOUNCE;
    sync.apply(&mut app, checked_at);

    assert_eq!(todo_texts(&app), ["one", "two", "queued"]);
    assert!(
        app.is_dirty(),
        "an identical-bytes touch must not reload or clear unsaved edits"
    );
    assert!(app.load_error().is_none());
    assert!(app.toast_message(checked_at).is_none());
}

#[test]
fn a_save_does_not_reload_its_own_bytes() {
    let directory = TempDir::new("write-safety-self-write");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let saved_at = start + Duration::from_millis(10);
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["one"]);
    app.add_todos(&["two".to_owned()], start).expect("edit");

    sync.flush(&mut app, saved_at);
    assert!(!app.is_dirty());

    sync.apply(&mut app, saved_at + POLL_INTERVAL);
    assert_eq!(todo_texts(&app), ["one", "two"]);
    assert!(app.toast_message(saved_at + POLL_INTERVAL).is_none());

    let after_window = saved_at + SELF_WRITE_WINDOW;
    sync.apply(&mut app, after_window);
    assert_eq!(todo_texts(&app), ["one", "two"]);
    assert!(!app.is_dirty());
    assert!(app.toast_message(after_window).is_none());

    let written = std::fs::read(&path).expect("read target");
    let text = String::from_utf8_lossy(&written);
    assert!(text.starts_with("one\n"), "{text:?}");
    assert!(text.contains("two"), "{text:?}");
}

#[test]
fn flush_saves_and_adopts_the_written_bytes() {
    let directory = TempDir::new("write-safety-flush");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["one"]);
    app.add_todos(&["mine".to_owned()], start).expect("edit");
    assert!(app.is_dirty());

    sync.flush(&mut app, start);

    assert!(!app.is_dirty());
    let written = std::fs::read(&path).expect("read target");
    let text = String::from_utf8_lossy(&written);
    assert!(text.starts_with("one\n"), "{text:?}");
    assert!(text.contains("mine"), "{text:?}");

    app.add_todos(&["more".to_owned()], start + Duration::from_millis(10))
        .expect("edit again");
    sync.flush(&mut app, start + Duration::from_millis(20));
    assert!(!app.is_dirty());
    let text = String::from_utf8_lossy(&std::fs::read(&path).expect("read target")).into_owned();
    assert!(text.contains("more"), "{text:?}");
}

#[test]
fn flush_refuses_an_external_edit_and_keeps_the_app_dirty() {
    let directory = TempDir::new("write-safety-flush-refused");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["one"]);
    app.add_todos(&["mine".to_owned()], start).expect("edit");
    std::fs::write(&path, b"external\n").expect("external edit");

    sync.flush(&mut app, start);

    assert_eq!(std::fs::read(&path).expect("read target"), b"external\n");
    assert!(app.is_dirty());
    let toast = app.toast_message(start).expect("save failure toast");
    assert!(toast.starts_with("Save failed: "), "{toast:?}");
    assert!(toast.contains("changed on disk"), "{toast:?}");
    assert!(sync.finish(&mut app, start).is_err());
    assert_eq!(std::fs::read(&path).expect("read target"), b"external\n");
    assert!(app.is_dirty());
}

#[test]
fn an_external_edit_inside_the_self_write_window_waits() {
    let directory = TempDir::new("write-safety-suppress");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let saved_at = start + Duration::from_millis(10);
    let mut app = App::fixture(&["one"]);
    app.add_todos(&["mine".to_owned()], start).expect("edit");
    sync.flush(&mut app, saved_at);
    std::fs::write(&path, b"external\nedit\n").expect("external edit");

    sync.apply(&mut app, saved_at + POLL_INTERVAL);
    assert_eq!(
        todo_texts(&app),
        ["one", "mine"],
        "the change is suppressed inside the self-write window"
    );
    sync.apply(
        &mut app,
        saved_at + SELF_WRITE_WINDOW - Duration::from_millis(1),
    );
    assert_eq!(
        todo_texts(&app),
        ["one", "mine"],
        "the window has not elapsed yet"
    );

    let reloaded_at = apply_until(&mut app, &mut sync, saved_at + SELF_WRITE_WINDOW, |app| {
        todo_texts(app) == ["external", "edit"]
    });
    assert_eq!(app.toast_message(reloaded_at), Some("File reloaded"));
    assert!(!app.is_dirty());
    assert!(app.load_error().is_none());
}

#[test]
fn a_failed_reload_keeps_the_list_cancels_the_save_and_is_not_retried() {
    let directory = TempDir::new("write-safety-failed-reload");
    let path = directory.write("todo.txt", b"Original\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["Original"]);
    app.add_todos(&["Queued".to_owned()], start)
        .expect("queued");
    assert!(app.is_dirty(), "the in-memory edit is pending");

    // An external writer poisons the file with a rejected control character.
    std::fs::write(&path, b"RELOAD_POISON\x00\n").expect("poison the file");

    let failed_at = apply_until(&mut app, &mut sync, start + POLL_INTERVAL, |app| {
        app.load_error().is_some()
    });

    // The list survives; the pending save does not; the session stops writing.
    assert_eq!(todo_texts(&app), ["Original", "Queued"]);
    assert!(!app.is_dirty());
    assert!(app.save_timeout(failed_at).is_none());
    assert!(!app.writable());
    assert!(app.load_error().is_some());
    assert!(app.toast_message(failed_at).is_some());

    // The message is bounded and never carries the poisoned content.
    let message = app.load_error().expect("load error").to_owned();
    assert!(!message.contains('\u{0}'), "{message:?}");
    assert!(!message.contains("RELOAD_POISON"), "{message:?}");
    assert!(message.chars().count() <= MAX_MESSAGE_CHARS + 3);

    // A rejected reload is not retried on a timer: no second attempt until the
    // metadata changes again, so a broken file cannot toast in a loop.
    let later = failed_at + Duration::from_secs(5);
    sync.apply(&mut app, later);
    assert!(app.toast_message(later).is_none());
    assert!(app.load_error().is_some());
    assert_eq!(
        std::fs::read(&path).expect("read target"),
        b"RELOAD_POISON\x00\n"
    );
}

#[test]
fn a_reload_lossily_decodes_invalid_utf8() {
    // The Node reader uses `String::from_utf8_lossy`, and `file::load` follows
    // it. A reload must not reject a file the startup read would have accepted.
    let directory = TempDir::new("write-safety-lossy");
    let path = directory.write("todo.txt", b"one\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["one"]);

    std::fs::write(&path, b"one\n\xFF\xFE external\n").expect("write invalid UTF-8");
    let reloaded_at = apply_until(&mut app, &mut sync, start + POLL_INTERVAL, |app| {
        app.todos().len() == 2
    });
    let todos = todo_texts(&app);
    assert_eq!(todos.len(), 2);
    assert!(
        todos[1].contains('\u{FFFD}'),
        "invalid UTF-8 becomes U+FFFD: {:?}",
        todos[1]
    );
    assert!(app.load_error().is_none());
    assert_eq!(app.toast_message(reloaded_at), Some("File reloaded"));
}

#[test]
fn a_later_reload_recovers_the_session_and_re_enables_writes() {
    let directory = TempDir::new("write-safety-recovery");
    let path = directory.write("todo.txt", b"Original\n");
    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["Original"]);

    // Enter save-blocked recovery with one undo step outstanding, as a failed
    // reload would after an unsaved edit.
    let _ = app.add_todos(&["Unsaved".to_owned()], start);
    assert_eq!(app.undo_len(), 1);
    app.reload_failed("Cannot read the todo file: rejected", start);
    assert!(!app.writable());

    // Fixing the file externally must be seen once the quiet period ends.
    std::fs::write(&path, b"Recovered\nsecond\n").expect("fix the file");
    let reloaded_at = apply_until(&mut app, &mut sync, start + POLL_INTERVAL, |app| {
        app.load_error().is_none()
    });
    assert_eq!(app.toast_message(reloaded_at), Some("File reloaded"));

    assert!(app.load_error().is_none());
    assert!(app.writable(), "recovery must re-enable writes");
    assert_eq!(todo_texts(&app), ["Recovered", "second"]);
    assert_eq!(app.undo_len(), 0, "a reload clears the undo history");
    assert!(
        !app.undo(reloaded_at),
        "nothing is left to undo after a reload"
    );

    // Saving works again and the guard accepts the reloaded content.
    app.add_todos(&["Persisted".to_owned()], reloaded_at)
        .expect("persisted");
    assert!(app.is_dirty());
    sync.flush(&mut app, reloaded_at + Duration::from_millis(10));
    assert!(!app.is_dirty());
    let saved = std::fs::read_to_string(&path).expect("read saved");
    // New todos are stamped with the session's creation date, matching the Ink
    // app, so assert the rows rather than a hand-written byte string.
    assert!(saved.starts_with("Recovered\nsecond\n"), "{saved:?}");
    assert!(saved.contains("Persisted"), "{saved:?}");
}

/// Drive [`FileSync::apply`] on a synthetic clock until `condition` holds.
///
/// No sleeping: `apply` takes the instant, so the test moves time forward as
/// fast as the assertions need.
fn apply_until(
    app: &mut App,
    sync: &mut FileSync,
    start: Instant,
    condition: impl Fn(&App) -> bool,
) -> Instant {
    let mut now = start;
    for _ in 0..64 {
        sync.apply(app, now);
        if condition(app) {
            return now;
        }
        now += POLL_INTERVAL;
    }
    panic!(
        "FileSync::apply never reached the expected state; load_error: {:?}",
        app.load_error()
    );
}

/// The recovery step: restored bytes re-parse the accepted content instead of
/// marking the in-memory edit saved.
#[test]
fn recovery_with_restored_bytes_replaces_unsaved_edits() {
    let directory = TempDir::new("write-safety-recovery-unchanged");
    let path = directory.write("todo.txt", b"a\n");

    let start = Instant::now();
    let mut sync = watch(&path, start);
    let mut app = App::fixture(&["a"]);

    // The file disappears: the watcher reports it unreadable and the app enters
    // save-blocked recovery.
    std::fs::remove_file(&path).expect("delete");
    let at = apply_until(&mut app, &mut sync, start + POLL_INTERVAL, |app| {
        app.load_error().is_some()
    });
    assert!(!app.writable());

    // A mutation still lands in memory, but recovery mode refuses to schedule
    // a save for it.
    let id = app.todos()[0].id;
    app.apply_action(Action::Toggle { ids: vec![id] }, Instant::now());
    assert!(app.todos()[0].is_done());
    assert!(!app.is_dirty());

    // Restoring the accepted bytes is the recovery signal: the watcher reports
    // `Unchanged` and `apply` re-parses the accepted content. The in-memory
    // toggle must not survive as a falsely clean list.
    std::fs::write(&path, b"a\n").expect("restore");
    set_modified(&path, SystemTime::now() + Duration::from_secs(60));
    apply_until(&mut app, &mut sync, at + POLL_INTERVAL, |app| {
        app.load_error().is_none()
    });

    assert!(app.writable(), "recovery re-enables writes");
    assert!(!app.is_dirty());
    assert_eq!(todo_texts(&app), ["a"]);
    assert!(
        !app.todos()[0].is_done(),
        "the list matches disk instead of hiding an unsaved edit"
    );
    assert_eq!(std::fs::read(&path).expect("read target"), b"a\n");
}

/// A change between the load and the watcher must not be mistaken for this
/// session's own state.
///
/// The watcher is built by the same helper `run_editor` uses, from the load
/// result rather than a second read, so the save compares against the bytes
/// that were actually loaded and the first poll still sees the external edit.
#[test]
fn a_file_deleted_between_load_and_watcher_construction_is_unreadable() {
    let directory = TempDir::new("write-safety-startup-delete");
    let path = directory.write("todo.txt", b"a\n");
    let limits = ReadLimits::DEFAULT;

    // The load sees the file, then it disappears before the watcher exists.
    let LoadedFile { bytes, .. } = load_with_limits(&path, &limits).expect("load");
    std::fs::remove_file(&path).expect("delete");

    let start = Instant::now();
    let mut sync = FileSync::new(&path, limits, bytes, BackupPolicy::None, start);
    let mut app = App::fixture(&["a"]);
    let failed_at = apply_until(&mut app, &mut sync, start, |app| app.load_error().is_some());

    assert!(!app.writable());
    assert_eq!(todo_texts(&app), ["a"]);
    assert!(app.toast_message(failed_at).is_some());
    assert!(!path.exists());
}

#[test]
fn a_change_between_load_and_watcher_construction_is_detected() {
    let directory = TempDir::new("write-safety-startup-race");
    let path = directory.write("todo.txt", b"a\n");
    let limits = ReadLimits::DEFAULT;

    let LoadedFile { bytes, .. } = load_with_limits(&path, &limits).expect("load");
    std::fs::write(&path, b"external\n").expect("external edit");
    let start = Instant::now();
    let mut sync = FileSync::new(&path, limits, bytes, BackupPolicy::None, start);
    let mut app = App::fixture(&["a"]);
    app.add_todos(&["mine".to_owned()], start).expect("edit");

    sync.flush(&mut app, start);
    assert_eq!(
        std::fs::read(&path).expect("read target"),
        b"external\n",
        "the refused save leaves the external bytes intact"
    );
    assert!(app.is_dirty());
    let toast = app.toast_message(start).expect("save failure toast");
    assert!(toast.contains("changed on disk"), "{toast:?}");

    // The first poll reloads the external bytes, so the change is not lost.
    let reloaded_at = apply_until(&mut app, &mut sync, start + POLL_INTERVAL, |app| {
        todo_texts(app) == ["external"]
    });
    assert_eq!(app.toast_message(reloaded_at), Some("File reloaded"));
    assert!(!app.is_dirty());
    assert!(app.load_error().is_none());
    assert_eq!(std::fs::read(&path).expect("read target"), b"external\n");
}

#[test]
fn a_missing_file_is_a_reload_error_not_an_empty_list() {
    let directory = TempDir::new("write-safety-missing");
    let path: PathBuf = directory.join("todo.txt");
    let error = read_bytes(&path, &ReadLimits::DEFAULT).expect_err("missing file");
    assert!(matches!(error, LoadError::Io(_)), "{error:?}");
}

#[test]
#[ignore = "helper process: spawned by crash_before_rename_leaves_the_previous_target"]
fn crash_before_rename_child() {
    let target = std::env::var_os("THAR_CRASH_TARGET").expect("THAR_CRASH_TARGET is set");
    thar_store::write_atomic(Path::new(&target), b"new\n").expect("write");
}

/// A crash between the temp-file flush and the rename must leave the old file.
///
/// The child is this same test binary, rerun for the ignored helper above with
/// `THAR_SAVE_CRASH=before-rename`; it aborts inside `thar_store::atomic`. The
/// hook is compiled out of release builds, so the test is skipped when the
/// profile has no debug assertions.
#[test]
fn crash_before_rename_leaves_the_previous_target() {
    if !cfg!(debug_assertions) {
        return;
    }

    let directory = TempDir::new("write-safety-crash");
    let target = directory.write("todo.txt", b"old\n");

    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--ignored", "--exact", "crash_before_rename_child"])
        .current_dir(directory.path())
        .env("THAR_SAVE_CRASH", "before-rename")
        .env("THAR_CRASH_TARGET", &target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run the crash child");
    // The hook exits with the TypeScript oracle's status before the rename.
    assert_eq!(
        status.code(),
        Some(9),
        "the child must stop before the rename"
    );

    // Old or new, never partial or empty: the rename never ran, so it is old.
    assert_eq!(std::fs::read(&target).expect("read target"), b"old\n");

    // The fully written temporary file is inert. It is never renamed into
    // place, and the next save writes a fresh one.
    let temporaries: Vec<String> = entry_names(directory.path())
        .into_iter()
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert_eq!(temporaries.len(), 1, "{temporaries:?}");

    thar_store::write_atomic(&target, b"after\n").expect("next save");
    assert_eq!(std::fs::read(&target).expect("read target"), b"after\n");
}
