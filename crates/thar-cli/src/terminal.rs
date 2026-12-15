//! Terminal lifecycle and the event loop for `thar-rs`.
//!
//! The process owns exactly one terminal session. Raw mode, the alternate
//! screen, mouse capture, bracketed paste and cursor visibility are enabled
//! together and restored together: on a normal exit through
//! [`TerminalSession`]'s `Drop`, and on a panic through the installed hook. A
//! panic must never leave the user's terminal in raw mode, which is why the
//! restore path does not depend on unwinding reaching the end of the event
//! loop.
//!
//! The loop is deliberately small: draw, wait for one event (with a timeout for
//! the nearest toast expiry, save debounce, local midnight or file-watch poll),
//! apply it, repeat. All state transitions live in `thar-tui`; this module only
//! translates crossterm and the filesystem.
//!
//! File watching and reload policy live in [`sync`](crate::sync).

use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::panic;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use thar_core::TodoDate;
use thar_tui::event::{MouseInput, MouseKind};
use thar_tui::input;
use thar_tui::{App, Effect, view};

use crate::clipboard::{copy, paste};
use crate::sync::FileSync;
#[cfg(windows)]
use crate::win_input::{CrosstermSource, WinInput};

/// Poll timeout used only when the host clock cannot produce a midnight.
const CLOCK_FALLBACK: Duration = Duration::from_secs(60);

/// Never wait zero for a due timer: it must wake the loop, not spin it.
const MIN_POLL: Duration = Duration::from_millis(1);

/// Test-only trigger that panics after the session has entered.
///
/// A PTY test sets this to `1` to prove the panic hook restores the terminal.
/// It is inert unless the value is exactly `1`, and the trigger is compiled
/// out of release builds.
const PANIC_ENV: &str = "THAR_TUI_PANIC";

/// A panic hook owned by the session so it can be restored after the TUI exits.
type PanicHook = Arc<dyn Fn(&panic::PanicHookInfo<'_>) + Send + Sync>;

/// Today's local calendar day.
///
/// The session needs only `YYYY-MM-DD`, so the date is taken from the host's
/// local zone and converted into the strict domain type. The fallback is the
/// epoch only if the local zone reports an out-of-range year, which a correct
/// host clock cannot do.
#[must_use]
pub fn today_local() -> TodoDate {
    let date = jiff::Zoned::now().date();
    let year = u16::try_from(date.year()).unwrap_or(1970);
    let month = u8::try_from(date.month()).unwrap_or(1);
    let day = u8::try_from(date.day()).unwrap_or(1);
    TodoDate::new(year, month, day)
        .or_else(|| TodoDate::new(1970, 1, 1))
        .expect("the epoch is a valid date")
}

/// Time until the next local midnight, computed from the zone in `now`.
///
/// The result is an exact duration to the first instant of tomorrow in that
/// zone, including a DST transition. `None` means the host clock cannot
/// produce a representable instant (near the calendar bounds), not that there
/// is no midnight.
fn until_next_local_midnight(now: &jiff::Zoned) -> Option<Duration> {
    let tomorrow = now.date().tomorrow().ok()?;
    let midnight = tomorrow.to_zoned(now.time_zone().clone()).ok()?;
    let remaining = midnight.timestamp().duration_since(now.timestamp());
    Duration::try_from(remaining).ok()
}

/// Poll timeout: the nearest of the toast expiry, the save debounce, the file
/// watcher's next metadata check or reload deadline, and the next local
/// midnight.
fn next_poll_timeout(app: &App, now: Instant, sync: &FileSync) -> Duration {
    let midnight = until_next_local_midnight(&jiff::Zoned::now()).unwrap_or(CLOCK_FALLBACK);
    let timeout = app
        .toast_timeout(now)
        .map_or(midnight, |toast| midnight.min(toast));
    let timeout = app
        .save_timeout(now)
        .map_or(timeout, |save| timeout.min(save));
    timeout.min(sync.poll_timeout(now)).max(MIN_POLL)
}

/// Restore everything the TUI may have changed, including the cursor.
fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        Show,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    );
}

struct Input {
    #[cfg(windows)]
    win: WinInput<CrosstermSource>,
}

impl Input {
    fn new() -> Self {
        Self {
            #[cfg(windows)]
            win: WinInput::new(CrosstermSource),
        }
    }

    fn events(&mut self, event: Event, now: Instant) -> io::Result<Vec<(Event, Instant)>> {
        #[cfg(windows)]
        {
            self.win.events(event, now)
        }
        #[cfg(not(windows))]
        {
            Ok(vec![(event, now)])
        }
    }
}

/// A live terminal session; dropping it restores the terminal.
pub struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    previous_hook: Option<PanicHook>,
}

impl TerminalSession {
    /// Enter raw mode, the alternate screen, mouse capture, and bracketed
    /// paste, and install a restore-on-panic hook.
    ///
    /// # Errors
    ///
    /// Propagates terminal setup failures. A partially enabled session is
    /// restored before the error is returned.
    ///
    /// # Panics
    ///
    /// Panics only when the test-only `THAR_TUI_PANIC=1` trigger is set; the
    /// panic hook restores the terminal before the previous hook runs.
    pub fn start() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(error) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            restore_terminal();
            return Err(error);
        }

        // Build the terminal before installing the hook so a setup failure can
        // restore the modes without leaking a hook that points at a session
        // that was never constructed.
        let terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
            Ok(terminal) => terminal,
            Err(error) => {
                restore_terminal();
                return Err(error);
            }
        };

        let previous = panic::take_hook();
        let shared: PanicHook = Arc::from(previous);
        let hook = Arc::clone(&shared);
        panic::set_hook(Box::new(move |info| {
            restore_terminal();
            // The previous hook prints the message and backtrace; restoring
            // first keeps that output readable on a normal screen.
            hook(info);
        }));

        let session = Self {
            terminal,
            previous_hook: Some(shared),
        };

        // Debug builds only: the PTY suite needs a deterministic panic, but a
        // release binary must never crash because an environment variable is
        // set. CI runs the PTY tests in the development profile.
        if cfg!(debug_assertions) && std::env::var_os(PANIC_ENV).is_some_and(|value| value == "1") {
            panic!("{PANIC_ENV}=1: deliberately panicking to test terminal restore");
        }

        Ok(session)
    }

    /// Run the event loop until the app quits, saving through `sync`.
    ///
    /// # Errors
    ///
    /// Propagates draw, event-read, and size failures.
    pub fn run(&mut self, app: &mut App, mut sync: FileSync) -> io::Result<()> {
        let mut input = Input::new();
        let mut pending: VecDeque<(Event, Instant)> = VecDeque::new();

        loop {
            let size = self.terminal.size()?;
            app.resize(size.width, size.height);

            let now = Instant::now();
            app.expire_toast(now);
            if app.save_due(now) {
                sync.flush(app, now);
            }
            self.terminal.draw(|frame| view::render(frame, app))?;

            if app.should_quit() {
                return sync.finish(app, now);
            }

            // The search cursor is painted as an inverse cell by the view, so
            // the terminal's own cursor stays hidden on every frame.
            self.terminal.hide_cursor()?;

            let timeout = if pending.is_empty() {
                next_poll_timeout(app, Instant::now(), &sync)
            } else {
                Duration::ZERO
            };
            if event::poll(timeout)? {
                let event = event::read()?;
                // Timestamp the event after the read: `poll` may have waited
                // most of the timeout, and an early stamp would misjudge
                // double clicks, the save debounce and toast expiry. The
                // earlier `now` stays the frame clock for draw and timers.
                let event_now = Instant::now();
                pending.extend(input.events(event, event_now)?);
            }

            let event_at = pending.pop_front().map(|(event, at)| {
                dispatch_event(app, event, at);
                at
            });

            // Apply the effects queued by this event before the reload: an
            // effect was gated by the app state when the key was handled, and
            // a reload first could flip the session into save-blocked recovery
            // between the queue and the host step (for example, archiving to
            // `done.txt` after the file became unreadable).
            process_effects(app, event_at.unwrap_or(now));

            // After every event or timeout: reload an externally edited file.
            // A reload that lands while a save is pending drops the in-memory
            // edit (the external file wins) because `App::reloaded` clears the
            // pending save, which is the Ink hook's `onLoad` behaviour.
            sync.apply(app, Instant::now());

            // A timeout at (or past) midnight lands here and re-derives the
            // local day, rebuilding overdue/threshold verdicts exactly once.
            app.set_today(today_local());
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        restore_terminal();
        let _ = self.terminal.show_cursor();
        // During unwinding std forbids changing the panic hook; the panic hook
        // installed by `start` already restored the terminal, and the default
        // hook stays in place for the rest of the unwind.
        if let Some(previous) = self.previous_hook.take()
            && !std::thread::panicking()
        {
            panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

/// Enter the TUI, run it until quit, and restore the terminal.
///
/// # Errors
///
/// Propagates terminal setup and draw errors.
pub fn run_tui(app: &mut App, sync: FileSync) -> io::Result<()> {
    let mut session = TerminalSession::start()?;
    session.run(app, sync)
}

/// Drain the host effects queued by commands.
///
/// The host performs only the I/O (clipboard process, archive append) and hands
/// the outcome back to the app, which owns every toast and the list update.
fn process_effects(app: &mut App, now: Instant) {
    for effect in app.take_effects() {
        match effect {
            Effect::Archive(todos) => archive(app, todos, now),
            Effect::Copy { text, count } => copy_to_clipboard(app, &text, count, now),
            Effect::Paste => paste_from_clipboard(app, now),
        }
    }
}

/// Append the completed todos to `done.txt` and report the outcome.
///
/// `App` owns the archive gate (a healthy save state) and passes the completed
/// todos in the effect; this host half only performs the file append and hands
/// the result back for removal and the toast.
fn archive(app: &mut App, todos: Vec<thar_core::Todo>, now: Instant) {
    let ids: Vec<_> = todos.iter().map(|todo| todo.id).collect();
    let done = thar_store::done_path(app.filename());
    let result = thar_store::append_done(&done, &todos).map_err(|error| error.to_string());
    app.archive_finished(&ids, result, now);
}

/// Copy `text` to the clipboard and report the outcome; the app owns the toast.
fn copy_to_clipboard(app: &mut App, text: &str, count: usize, now: Instant) {
    app.copy_finished(count, copy(text).map_err(|error| error.to_string()), now);
}

/// Read the clipboard and report the outcome; the app owns the paste policy and
/// the failure toast.
fn paste_from_clipboard(app: &mut App, now: Instant) {
    app.paste_finished(paste().map_err(|error| error.to_string()), now);
}

fn mouse_kind(kind: MouseEventKind) -> Option<MouseKind> {
    match kind {
        MouseEventKind::ScrollUp => Some(MouseKind::WheelUp),
        MouseEventKind::ScrollDown => Some(MouseKind::WheelDown),
        MouseEventKind::Down(MouseButton::Left) => Some(MouseKind::LeftClick),
        MouseEventKind::Moved => Some(MouseKind::Move),
        _ => None,
    }
}

/// Apply one event to the app.
pub(crate) fn dispatch_event(app: &mut App, event: Event, now: Instant) {
    match event {
        Event::Key(key) => input::handle_key(app, key, now),
        Event::Mouse(mouse) => {
            if let Some(kind) = mouse_kind(mouse.kind) {
                let input = MouseInput {
                    kind,
                    x: mouse.column,
                    y: mouse.row,
                    shift: mouse
                        .modifiers
                        .contains(ratatui::crossterm::event::KeyModifiers::SHIFT),
                };
                input::handle_mouse_event(app, input, now);
            }
        }
        Event::Resize(width, height) => app.resize(width, height),
        Event::Paste(text) => input::handle_paste(app, &text, now),
        // Focus does not change any save state. The next iteration redraws and
        // re-checks the local day.
        Event::FocusGained | Event::FocusLost => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{dispatch_event, process_effects, until_next_local_midnight};
    use crate::sync::FileSync;
    use crate::win_input::{EventSource, WinInput};
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use std::collections::VecDeque;
    use std::io;
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use thar_core::{ReadLimits, TodoDate, todos_from_lines};
    use thar_store::BackupPolicy;
    use thar_tui::App;

    fn key(character: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
    }

    fn release(character: char) -> Event {
        Event::Key(KeyEvent {
            kind: KeyEventKind::Release,
            ..KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)
        })
    }

    struct ScriptedSource {
        now: Instant,
        queued: VecDeque<(Instant, Event)>,
    }

    impl ScriptedSource {
        fn with_gaps(start: Instant, gaps: &[(Duration, Event)]) -> Self {
            let mut at = start;
            let queued = gaps
                .iter()
                .map(|(gap, event)| {
                    at += *gap;
                    (at, event.clone())
                })
                .collect();
            Self { now: start, queued }
        }
    }

    impl EventSource for ScriptedSource {
        fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
            let deadline = self.now + timeout;
            match self.queued.front() {
                Some((at, _)) if *at <= deadline => {
                    self.now = self.now.max(*at);
                    Ok(true)
                }
                _ => {
                    self.now = deadline;
                    Ok(false)
                }
            }
        }

        fn read(&mut self) -> io::Result<Event> {
            self.queued
                .pop_front()
                .map(|(_, event)| event)
                .ok_or_else(|| io::Error::other("empty scripted source"))
        }

        fn now(&self) -> Instant {
            self.now
        }
    }

    fn temp_path(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "thar-terminal-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn next_midnight_is_computed_exactly() {
        for ((hour, minute, second), expected) in [((23, 59, 59), 1), ((12, 0, 0), 12 * 60 * 60)] {
            let now = jiff::civil::date(2026, 11, 15)
                .at(hour, minute, second, 0)
                .in_tz("UTC")
                .expect("valid zoned datetime");
            assert_eq!(
                until_next_local_midnight(&now),
                Some(Duration::from_secs(expected)),
                "{hour:02}:{minute:02}:{second:02}"
            );
        }
    }

    #[test]
    fn quit_wins_over_later_keys_in_one_drain() {
        let start = Instant::now();
        let source = ScriptedSource::with_gaps(start, &[(Duration::from_millis(10), key(' '))]);
        let mut input = WinInput::new(source);
        let events = input.events(key('q'), start).expect("events");
        assert_eq!(events.len(), 2);

        let path = temp_path("quit");
        std::fs::write(&path, b"one\n").expect("seed");
        let mut app = App::new(
            &path,
            todos_from_lines(["one"]),
            TodoDate::new(2026, 11, 15).expect("valid date"),
        );
        let mut sync = FileSync::new(
            &path,
            ReadLimits::DEFAULT,
            b"one\n".to_vec(),
            BackupPolicy::None,
            start,
        );
        for (event, at) in events {
            dispatch_event(&mut app, event, at);
            process_effects(&mut app, at);
            sync.apply(&mut app, at);
            if app.should_quit() {
                sync.finish(&mut app, at).expect("finish");
                break;
            }
        }
        assert!(!app.is_dirty());
        assert!(!app.todos()[0].is_done());
        assert_eq!(std::fs::read(&path).expect("read"), b"one\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_windows_pipeline_pastes_a_burst_in_the_list() {
        let start = Instant::now();
        let mut app = App::fixture(["one"]);
        let source = ScriptedSource::with_gaps(
            start,
            &[
                (Duration::from_millis(1), release('h')),
                (Duration::from_millis(1), key('l')),
                (Duration::from_millis(1), release('l')),
                (Duration::from_millis(1), key('o')),
                (Duration::from_millis(1), release('o')),
                (Duration::from_millis(1), key(' ')),
                (Duration::from_millis(1), release(' ')),
                (Duration::from_millis(1), key('😀')),
                (Duration::from_millis(1), release('😀')),
                (Duration::from_millis(1), key('q')),
                (Duration::from_millis(1), release('q')),
            ],
        );
        let mut input = WinInput::new(source);
        let events = input.events(key('h'), start).expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, Event::Paste("hlo 😀q".to_owned()));
        for (event, at) in events {
            dispatch_event(&mut app, event, at);
        }
        assert!(!app.should_quit());
        assert_eq!(app.todos()[1].text, "hlo 😀q");
    }
}
