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
//! # File sync
//!
//! The loop owns one [`FileSync`]: after every event (or timeout) it applies
//! the watcher, and a debounced external change replaces the list, clears the
//! undo history, refreshes the save baseline and toasts "File reloaded". A
//! failed reload keeps the last good list, cancels a pending save and enters
//! the save-blocked recovery state; the next successful reload clears it. The
//! policy lives in `crates/thar-cli/src/sync.rs`, mirrored by the file-sync
//! design notes under `docs/rust-port/`.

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
use thar_store::SaveGuard;
use thar_tui::event::{LastClick, MouseInput, MouseKind};
use thar_tui::input;
use thar_tui::{App, Effect, view};

use crate::clipboard::{copy, paste};
use crate::sync::FileSync;

/// Poll timeout used only when the host clock cannot produce a midnight.
const CLOCK_FALLBACK: Duration = Duration::from_secs(60);

/// Never poll for exactly zero: a due timer must wake the loop, not spin it.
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

/// True when the test-only panic trigger is set to exactly `1`.
fn panic_value_is_trigger(value: Option<&str>) -> bool {
    value == Some("1")
}

fn panic_trigger_requested() -> bool {
    let raw = std::env::var_os(PANIC_ENV);
    panic_value_is_trigger(raw.as_deref().and_then(std::ffi::OsStr::to_str))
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
        if cfg!(debug_assertions) && panic_trigger_requested() {
            panic!("{PANIC_ENV}=1: deliberately panicking to test terminal restore");
        }

        Ok(session)
    }

    /// Run the event loop until the app quits, saving through `store`.
    ///
    /// `sync` is the session's file watcher; see [`FileSync::new`].
    ///
    /// # Errors
    ///
    /// Propagates draw, event-read, and size failures.
    pub fn run(
        &mut self,
        app: &mut App,
        store: &mut SaveGuard,
        mut sync: FileSync,
    ) -> io::Result<()> {
        let mut last_click: Option<LastClick> = None;
        // One decoder for the whole session: a press and its key-up can arrive
        // in separate event-loop iterations, and a per-batch decoder would
        // mistake the release for an unmatched Alt+numpad character.
        #[cfg(windows)]
        let mut keys = win::WinKeys::default();

        loop {
            let size = self.terminal.size()?;
            app.resize(size.width, size.height);

            let now = Instant::now();
            app.expire_toast(now);
            if app.save_due(now) {
                sync.flush(app, store, now);
            }
            self.terminal.draw(|frame| view::render(frame, app))?;

            if app.should_quit() {
                return finish(app, store, &mut sync, now);
            }

            // The search cursor is painted as an inverse cell by the view, so
            // the terminal's own cursor stays hidden on every frame.
            self.terminal.hide_cursor()?;

            let timeout = next_poll_timeout(app, Instant::now(), &sync);
            let event_now = if event::poll(timeout)? {
                let event = event::read()?;
                // Timestamp the event after the read: `poll` may have waited
                // most of the timeout, and an early stamp would misjudge
                // double clicks, the save debounce and toast expiry. The
                // earlier `now` stays the frame clock for draw and timers.
                let event_now = Instant::now();
                #[cfg(windows)]
                handle_event(app, event, event_now, &mut last_click, &mut keys)?;
                #[cfg(not(windows))]
                handle_event(app, event, event_now, &mut last_click)?;
                event_now
            } else {
                now
            };

            // Apply the effects queued by this event before the reload: an
            // effect was gated by the app state when the key was handled, and
            // a reload first could flip the session into save-blocked recovery
            // between the queue and the host step (for example, archiving to
            // `done.txt` after the file became unreadable).
            process_effects(app, event_now);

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
pub fn run_tui(app: &mut App, store: &mut SaveGuard, sync: FileSync) -> io::Result<()> {
    let mut session = TerminalSession::start()?;
    session.run(app, store, sync)
}

/// Flush a dirty list before quitting, then fail if it is still dirty so the
/// process exits non-zero rather than losing the last edit.
fn finish(
    app: &mut App,
    store: &mut SaveGuard,
    sync: &mut FileSync,
    now: Instant,
) -> io::Result<()> {
    if app.is_dirty() {
        sync.flush(app, store, now);
    }
    if app.is_dirty() {
        return Err(io::Error::other(
            "unsaved changes: the last save failed; the file was left untouched",
        ));
    }
    Ok(())
}

/// Drain the host effects queued by commands.
///
/// The host performs only the I/O (clipboard process, archive append) and hands
/// the outcome back to the app, which owns every toast and the list update.
fn process_effects(app: &mut App, now: Instant) {
    for effect in app.take_effects() {
        match effect {
            Effect::Archive(todos) => archive(app, todos, now),
            Effect::Copy { text, count } => copy_to_clipboard(app, &text, count),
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
fn copy_to_clipboard(app: &mut App, text: &str, count: usize) {
    app.copy_finished(count, copy(text).map_err(|error| error.to_string()));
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

/// Apply one crossterm event at `now`.
///
/// On Windows `crossterm` does not report a bracketed paste as
/// [`Event::Paste`], so a paste arrives as individual key presses and would
/// otherwise run the single-key list commands (`q` quits, space toggles, …).
/// A key press is therefore extended with events drained over a short gap
/// window: a burst of three or more distinct printable presses is delivered as
/// one paste.
///
/// # Errors
///
/// Propagates event-read failures from draining the queue on Windows.
#[cfg(windows)]
fn handle_event(
    app: &mut App,
    event: Event,
    now: Instant,
    last_click: &mut Option<LastClick>,
    keys: &mut win::WinKeys,
) -> io::Result<()> {
    // Normalize and decode every event before the burst check and before
    // dispatch, so a typed `@` or `€` never reaches the keymap as a command.
    // The decoder owns the session so a press from an earlier iteration is
    // still visible when its key-up arrives.
    let Some(event) = keys.decode(event) else {
        return Ok(());
    };

    let burst_key = match &event {
        Event::Key(key) if burst::is_burst_key(key) => Some(key.code),
        _ => None,
    };
    if let Some(code) = burst_key {
        let mut queued = vec![event];
        let drained = burst::drain_queued()?;
        if drained.is_empty() {
            keys.retain_only(code);
        }
        for event in drained {
            if let Some(event) = keys.decode(event) {
                queued.push(event);
            }
        }
        for event in burst::coalesce_burst(&queued) {
            dispatch_event(app, event, now, last_click);
        }
        return Ok(());
    }
    dispatch_event(app, event, now, last_click);
    Ok(())
}

/// Apply one event to the app.
///
/// Unix terminals report a bracketed paste as [`Event::Paste`], so there is no
/// key decoding or burst coalescing on this path.
///
/// # Errors
///
/// Currently infallible; the signature matches the Windows host so the event
/// loop has one call site.
#[cfg(not(windows))]
fn handle_event(
    app: &mut App,
    event: Event,
    now: Instant,
    last_click: &mut Option<LastClick>,
) -> io::Result<()> {
    dispatch_event(app, event, now, last_click);
    Ok(())
}

/// Apply one event to the app.
fn dispatch_event(app: &mut App, event: Event, now: Instant, last_click: &mut Option<LastClick>) {
    match event {
        Event::Key(key) => input::handle_key(app, key, now),
        Event::Mouse(mouse) => {
            if let Some(kind) = mouse_kind(mouse.kind) {
                let input = MouseInput {
                    kind,
                    x: mouse.column.saturating_add(1),
                    y: mouse.row.saturating_add(1),
                    shift: mouse
                        .modifiers
                        .contains(ratatui::crossterm::event::KeyModifiers::SHIFT),
                };
                *last_click = input::handle_mouse_event(app, input, *last_click, now);
            }
        }
        Event::Resize(width, height) => app.resize(width, height),
        Event::Paste(text) => input::handle_paste(app, &text, now),
        // Focus does not change any save state. The next iteration redraws and
        // re-checks the local day.
        Event::FocusGained | Event::FocusLost => {}
    }
}

/// Windows key normalization and decoding, compiled in for unit tests on every
/// host.
#[cfg(any(windows, test))]
mod win {
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    /// Clear the Ctrl+Alt that crossterm reports instead of AltGr.
    ///
    /// Windows reports AltGr as `Ctrl+Alt` plus the composed character. The
    /// keymap reads Ctrl or Alt as a command, so the pair is stripped for
    /// non-alphanumeric characters (where AltGr produces symbols) and kept for
    /// ASCII letters and digits so shortcuts such as `Ctrl+Alt+q` survive.
    pub(super) fn normalize(mut key: KeyEvent) -> KeyEvent {
        if let KeyCode::Char(character) = key.code
            && !character.is_control()
            && !character.is_ascii_alphanumeric()
            && key
                .modifiers
                .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            key.modifiers
                .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
        }
        key
    }

    fn same_key(left: KeyCode, right: KeyCode) -> bool {
        match (left, right) {
            (KeyCode::Char(left), KeyCode::Char(right)) => {
                left == right || left.to_lowercase().eq(right.to_lowercase())
            }
            _ => left == right,
        }
    }

    /// Session-scoped decoder for Windows key events.
    ///
    /// conhost reports characters that are not on the layout (Alt+numpad) as a
    /// lone `Release` of the composed character, with no matching press. The
    /// decoder records presses so ordinary key-ups are dropped, and promotes
    /// an unmatched non-ASCII release to a press only when no key is down.
    /// When a key is down, an unmatched release pops the most recent press:
    /// rollover changes the key-up character when Shift or AltGr is released
    /// first, and that release must not turn into a second character.
    ///
    /// Matching is by character because crossterm exposes no virtual-key code.
    /// Dead keys and IME composition do not produce the press/release pairs
    /// this heuristic expects, so their key-ups can still be misclassified.
    ///
    /// The state lives for the whole session, not one drained batch: crossterm
    /// can deliver a press in one event-loop iteration and its key-up in the
    /// next, and a batch-scoped decoder would promote that ordinary key-up.
    #[derive(Default)]
    pub(super) struct WinKeys {
        down: Vec<KeyCode>,
    }

    impl WinKeys {
        /// Decode one event; `None` means the event was only a key-up.
        pub(super) fn decode(&mut self, event: Event) -> Option<Event> {
            let mut key = match event {
                Event::Key(key) => normalize(key),
                Event::FocusLost => {
                    self.down.clear();
                    return Some(Event::FocusLost);
                }
                Event::FocusGained => {
                    self.down.clear();
                    return Some(Event::FocusGained);
                }
                other => return Some(other),
            };

            if key.kind != KeyEventKind::Release {
                if !self.down.iter().any(|code| same_key(*code, key.code)) {
                    self.down.push(key.code);
                }
                return Some(Event::Key(key));
            }

            if let Some(index) = self.down.iter().rposition(|code| same_key(*code, key.code)) {
                self.down.remove(index);
                return None;
            }

            if !self.down.is_empty() {
                self.down.pop();
                return None;
            }

            if !matches!(key.code, KeyCode::Char(character) if !character.is_ascii()) {
                return None;
            }

            // An Alt+numpad character: turn its lone key-up into the press that
            // types it. The Alt that produced the character must not survive,
            // or the keymap would read it as a command.
            key.kind = KeyEventKind::Press;
            key.modifiers
                .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
            Some(Event::Key(key))
        }

        /// Drop pending presses except `code`, for an isolated key whose drain
        /// came back empty.
        pub(super) fn retain_only(&mut self, code: KeyCode) {
            self.down.retain(|down| same_key(*down, code));
        }
    }

    /// Normalize and decode a drained batch before paste coalescing.
    ///
    /// Test-only: the session uses one [`WinKeys`] across iterations, while a
    /// test often wants to describe a whole batch as one call.
    #[cfg(test)]
    pub(super) fn decode_batch(events: Vec<Event>) -> Vec<Event> {
        let mut keys = WinKeys::default();
        events
            .into_iter()
            .filter_map(|event| keys.decode(event))
            .collect()
    }
}

/// Windows paste-burst detection, compiled in for unit tests on every host.
#[cfg(any(windows, test))]
mod burst {
    use std::io;
    use std::time::{Duration, Instant};

    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    /// Windows: the minimum printable presses in one burst that are a paste.
    const BURST_PASTE_MIN: usize = 3;

    /// Longest wait for the next key after a burst has started.
    pub(super) const BURST_GAP: Duration = Duration::from_millis(15);

    /// Upper bound on how long one burst may keep draining the queue.
    pub(super) const BURST_DRAIN_CAP: Duration = Duration::from_millis(250);

    /// Upper bound on how many events one burst may drain.
    pub(super) const BURST_MAX_EVENTS: usize = 1024;

    /// Event and clock source behind [`drain`]; tests inject timed gaps.
    pub(super) trait EventSource {
        /// Wait up to `timeout` for an event, advancing the clock by what passed.
        fn poll(&mut self, timeout: Duration) -> io::Result<bool>;

        /// Read the event announced by [`EventSource::poll`].
        fn read(&mut self) -> io::Result<Event>;

        /// The current instant on this source's clock.
        fn now(&self) -> Instant;
    }

    /// True for a key press that can be part of a Windows paste.
    ///
    /// Enter qualifies without Alt, so the `Ctrl+Enter` that a pasted LF
    /// produces on Windows does not split the run. A printable character
    /// qualifies unless either Ctrl or Alt is held; AltGr is normalized at the
    /// host boundary before this runs. Navigation keys and function keys stay
    /// single keys.
    pub(super) fn is_burst_key(key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Enter => !key.modifiers.intersects(KeyModifiers::ALT),
            KeyCode::Char(character) => {
                !key.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control()
            }
            _ => false,
        }
    }

    /// Drain queued events after a burst key, waiting at most `gap` for each
    /// one and stopping at `cap` or `max_events`.
    pub(super) fn drain(
        source: &mut impl EventSource,
        gap: Duration,
        cap: Duration,
        max_events: usize,
    ) -> io::Result<Vec<Event>> {
        let start = source.now();
        let mut drained = Vec::new();
        while drained.len() < max_events {
            let elapsed = source.now().saturating_duration_since(start);
            let Some(remaining) = cap.checked_sub(elapsed) else {
                break;
            };
            let wait = gap.min(remaining);
            if wait.is_zero() || !source.poll(wait)? {
                break;
            }
            drained.push(source.read()?);
        }
        Ok(drained)
    }

    #[cfg(windows)]
    struct CrosstermSource;

    #[cfg(windows)]
    impl EventSource for CrosstermSource {
        fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
            ratatui::crossterm::event::poll(timeout)
        }

        fn read(&mut self) -> io::Result<Event> {
            ratatui::crossterm::event::read()
        }

        fn now(&self) -> Instant {
            Instant::now()
        }
    }

    /// Windows: queued events after a burst key, waiting briefly between gaps
    /// and bounding the total time so the loop stays responsive.
    #[cfg(windows)]
    pub(super) fn drain_queued() -> io::Result<Vec<Event>> {
        drain(
            &mut CrosstermSource,
            BURST_GAP,
            BURST_DRAIN_CAP,
            BURST_MAX_EVENTS,
        )
    }

    /// Coalesce a burst of key presses into one paste event.
    ///
    /// A run of at least [`BURST_PASTE_MIN`] presses with a second distinct
    /// [`KeyCode`] becomes `Event::Paste(text)` with `\n` for Enter; shorter
    /// runs, auto-repeat of one key, and every other event pass through
    /// unchanged.
    pub(super) fn coalesce_burst(events: &[Event]) -> Vec<Event> {
        let mut coalesced = Vec::with_capacity(events.len());
        let mut run = Vec::new();
        for event in events {
            match event {
                Event::Key(key) if is_burst_key(key) => run.push(*key),
                event => {
                    flush_burst(&mut run, &mut coalesced);
                    coalesced.push(event.clone());
                }
            }
        }
        flush_burst(&mut run, &mut coalesced);
        coalesced
    }

    /// Append one run of burst keys, as a paste when it is long enough.
    fn flush_burst(run: &mut Vec<KeyEvent>, coalesced: &mut Vec<Event>) {
        // Auto-repeat of one key is not a paste: a real burst types at least
        // two different characters.
        let coalesce =
            run.len() >= BURST_PASTE_MIN && run.iter().skip(1).any(|key| key.code != run[0].code);
        if coalesce {
            let mut text = String::with_capacity(run.len());
            for key in run.drain(..) {
                match key.code {
                    KeyCode::Enter => text.push('\n'),
                    KeyCode::Char(character) => text.push(character),
                    _ => unreachable!("is_burst_key admits only Enter and Char"),
                }
            }
            coalesced.push(Event::Paste(text));
        } else {
            coalesced.extend(run.drain(..).map(Event::Key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::burst::{self, EventSource, coalesce_burst};
    use super::win::{WinKeys, decode_batch, normalize};
    use super::{finish, panic_value_is_trigger, today_local, until_next_local_midnight};
    use std::collections::VecDeque;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use thar_core::{ReadLimits, Todo, TodoDate, TodoId};
    use thar_store::{BackupPolicy, SaveGuard};
    use thar_tui::{Action, App};

    use crate::sync::FileSync;

    #[test]
    fn today_is_a_valid_calendar_date() {
        let date = today_local();
        assert!(date.year() >= 1970);
        assert!((1..=12).contains(&date.month()));
        assert!((1..=31).contains(&date.day()));
    }

    #[test]
    fn next_midnight_is_computed_exactly() {
        let now = jiff::civil::date(2026, 11, 15)
            .at(23, 59, 59, 0)
            .in_tz("UTC")
            .expect("valid zoned datetime");
        assert_eq!(
            until_next_local_midnight(&now),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn next_midnight_from_noon_is_twelve_hours() {
        let now = jiff::civil::date(2026, 11, 15)
            .at(12, 0, 0, 0)
            .in_tz("UTC")
            .expect("valid zoned datetime");
        assert_eq!(
            until_next_local_midnight(&now),
            Some(Duration::from_secs(12 * 60 * 60))
        );
    }

    #[test]
    fn only_the_exact_value_one_triggers_the_panic() {
        assert!(panic_value_is_trigger(Some("1")));
        for value in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
            assert!(!panic_value_is_trigger(value), "value {value:?}");
        }
    }

    #[test]
    fn a_burst_of_three_or_more_presses_is_one_paste() {
        let events = [
            key('q'),
            key('u'),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            key('x'),
        ];
        assert_eq!(
            coalesce_burst(&events),
            [Event::Paste("qu\nx".to_owned())],
            "a pasted 'qu\\nx' must not run 'q' or Enter as list commands"
        );
    }

    #[test]
    fn a_lone_press_stays_a_key() {
        let events = [key('z')];
        assert_eq!(coalesce_burst(&events), events, "one key is not a paste");
    }

    #[test]
    fn a_short_burst_stays_keys() {
        let events = [key('h'), key('i')];
        assert_eq!(coalesce_burst(&events), events, "two keys are not a paste");
    }

    #[test]
    fn a_burst_ends_at_the_first_non_key_event() {
        let events = [
            key('a'),
            key('b'),
            key('c'),
            Event::Resize(80, 24),
            key('d'),
            key('e'),
            key('f'),
        ];
        assert_eq!(
            coalesce_burst(&events),
            [
                Event::Paste("abc".to_owned()),
                Event::Resize(80, 24),
                Event::Paste("def".to_owned()),
            ]
        );
    }

    #[test]
    fn modified_keys_and_navigation_stay_single_keys() {
        let events = [
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            key('b'),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT)),
        ];
        assert_eq!(coalesce_burst(&events), events);
    }

    #[test]
    fn auto_repeat_is_not_a_paste() {
        // Holding one key produces a run of the same character, not a paste.
        let events = [key('z'), key('z'), key('z')];
        assert_eq!(coalesce_burst(&events), events);
    }

    #[test]
    fn altgr_characters_join_a_burst() {
        // Normalization happens at the host boundary; the burst only sees the
        // typed character, with no Ctrl+Alt left to read as a command.
        let events = decode_batch(vec![key('a'), altgr('@'), key('b')]);
        assert_eq!(coalesce_burst(&events), [Event::Paste("a@b".to_owned())]);
    }

    #[test]
    fn altgr_is_normalized_to_a_typed_character() {
        let altgr = KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(
            normalize(altgr),
            KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE),
            "AltGr must type '@' instead of running a command"
        );

        let ctrl = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(
            normalize(ctrl),
            ctrl,
            "Ctrl without Alt stays a command shortcut"
        );
    }

    #[test]
    fn ctrl_alt_keeps_alphanumeric_shortcuts_but_types_symbols() {
        for character in ['q', 'a', 'Z', '0', '9'] {
            let shortcut = KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            );
            assert_eq!(normalize(shortcut), shortcut, "{character:?}");
        }
        let symbol = KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(
            normalize(symbol),
            KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)
        );
    }

    #[test]
    fn an_alt_numpad_release_becomes_a_press() {
        let decoded = decode_batch(vec![key('a'), r('a'), r('“'), key('b'), r('b')]);
        assert_eq!(
            coalesce_burst(&decoded),
            [Event::Paste("a“b".to_owned())],
            "the Alt+numpad '“' must join the paste instead of leaving 'a b'"
        );
    }

    #[test]
    fn a_matched_release_is_dropped_by_the_decoder() {
        let decoded = decode_batch(vec![key('a'), r('a'), key('b'), r('b')]);
        assert_eq!(decoded, [key('a'), key('b')]);
    }

    #[test]
    fn a_release_is_matched_across_event_loop_iterations() {
        // crossterm can deliver a press and its key-up in separate reads. The
        // decoder must remember the press so the ordinary non-ASCII key-up is
        // dropped instead of promoted into a second character.
        let mut keys = WinKeys::default();
        assert_eq!(
            keys.decode(key('é')),
            Some(key('é')),
            "the press is dispatched once"
        );
        assert_eq!(
            keys.decode(r('é')),
            None,
            "the later key-up must not type 'é' again"
        );
    }

    #[test]
    fn altgr_and_shift_rollover_do_not_type_extra_characters() {
        for (press, release) in [('@', 'à'), ('~', 'é'), ('`', 'è'), ('^', 'ç')] {
            let decoded = decode_batch(vec![altgr(press), r(release)]);
            assert_eq!(decoded, [key(press)], "press {press:?} release {release:?}");
        }
        for (press, release) in [('2', 'é'), ('7', 'è'), ('9', 'ç'), ('0', 'à')] {
            let decoded = decode_batch(vec![key(press), r(release)]);
            assert_eq!(decoded, [key(press)], "press {press:?} release {release:?}");
        }
    }

    #[test]
    fn case_changing_rollover_drops_the_release() {
        let cases = [
            (
                Event::Key(KeyEvent::new(KeyCode::Char('Ü'), KeyModifiers::SHIFT)),
                r('ü'),
            ),
            (key('é'), release('É', KeyModifiers::NONE)),
        ];
        for (press, release) in cases {
            let decoded = decode_batch(vec![press.clone(), release]);
            assert_eq!(decoded, [press]);
        }
    }

    #[test]
    fn a_stale_press_does_not_swallow_a_later_alt_numpad_release() {
        let decoded = decode_batch(vec![
            key('é'),
            release('2', KeyModifiers::SHIFT),
            release('é', KeyModifiers::ALT),
        ]);
        assert_eq!(decoded, [key('é'), key('é')]);
    }

    #[test]
    fn focus_changes_clear_pending_presses() {
        for focus in [Event::FocusLost, Event::FocusGained] {
            let mut keys = WinKeys::default();
            assert_eq!(keys.decode(key('é')), Some(key('é')));
            assert_eq!(keys.decode(focus.clone()), Some(focus));
            assert_eq!(
                keys.decode(r('é')),
                Some(key('é')),
                "focus clears the pending press so a lone release is promoted"
            );
        }
    }

    #[test]
    fn an_empty_drain_clears_stale_presses_but_keeps_the_current_one() {
        let mut keys = WinKeys::default();
        assert_eq!(keys.decode(key('é')), Some(key('é')));
        assert_eq!(keys.decode(key('a')), Some(key('a')));
        keys.retain_only(KeyCode::Char('a'));
        assert_eq!(keys.decode(r('a')), None);
        assert_eq!(
            keys.decode(r('é')),
            Some(key('é')),
            "the cleared stale press must not swallow the Alt+numpad release"
        );

        let mut keys = WinKeys::default();
        assert_eq!(keys.decode(key('é')), Some(key('é')));
        keys.retain_only(KeyCode::Char('é'));
        assert_eq!(
            keys.decode(r('é')),
            None,
            "the current press still matches its later release"
        );
    }

    #[test]
    fn a_lone_alt_numpad_release_decodes_to_a_press() {
        // A single Alt+numpad character can arrive as one lone `Release`, with
        // no press in the same batch. Decoding the initial event promotes it so
        // the character still types.
        assert_eq!(
            decode_batch(vec![r('“')]),
            [Event::Key(KeyEvent::new(
                KeyCode::Char('“'),
                KeyModifiers::NONE
            ))]
        );
        // An ordinary lone key-up has no press of its own and is dropped.
        assert!(decode_batch(vec![r('a')]).is_empty());
    }

    #[test]
    fn ctrl_enter_does_not_split_a_paste() {
        let events = [
            key('a'),
            key('b'),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            key('c'),
        ];
        assert_eq!(
            coalesce_burst(&events),
            [Event::Paste("ab\nc".to_owned())],
            "a pasted LF arrives as Ctrl+Enter on Windows"
        );
    }

    struct FakeSource {
        now: Instant,
        queued: VecDeque<(Instant, Event)>,
    }

    impl FakeSource {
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

    impl EventSource for FakeSource {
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
                .ok_or_else(|| io::Error::other("empty fake source"))
        }

        fn now(&self) -> Instant {
            self.now
        }
    }

    fn drain_fake(source: &mut FakeSource) -> Vec<Event> {
        burst::drain(
            source,
            burst::BURST_GAP,
            burst::BURST_DRAIN_CAP,
            burst::BURST_MAX_EVENTS,
        )
        .expect("drain fake source")
    }

    #[test]
    fn a_paste_split_by_short_gaps_is_drained_as_one_burst() {
        let start = Instant::now();
        let events = [
            (Duration::from_millis(1), key('h')),
            (Duration::from_millis(5), key('e')),
            (Duration::from_millis(12), key('l')),
            (Duration::from_millis(15), key('l')),
            (Duration::from_millis(8), key('o')),
            (Duration::from_millis(2), key(' ')),
            (Duration::from_millis(10), key('w')),
        ];
        let mut source = FakeSource::with_gaps(start, &events);
        let drained = drain_fake(&mut source);
        let expected: Vec<_> = events.iter().map(|(_, event)| event.clone()).collect();
        assert_eq!(drained, expected);
        assert!(source.now.duration_since(start) <= burst::BURST_DRAIN_CAP);
    }

    #[test]
    fn a_key_after_the_gap_is_left_for_the_next_iteration() {
        let start = Instant::now();
        let mut source = FakeSource::with_gaps(start, &[(Duration::from_millis(60), key('x'))]);
        assert!(drain_fake(&mut source).is_empty());
        assert_eq!(source.now, start + burst::BURST_GAP);
        assert_eq!(source.queued.len(), 1);
    }

    #[test]
    fn draining_stops_at_the_total_cap() {
        let start = Instant::now();
        let events: Vec<_> = (0..40)
            .map(|_| (Duration::from_millis(10), key('a')))
            .collect();
        let mut source = FakeSource::with_gaps(start, &events);
        let drained = drain_fake(&mut source);
        assert_eq!(drained.len(), 25);
        assert_eq!(source.now.duration_since(start), burst::BURST_DRAIN_CAP);
        assert!(!source.queued.is_empty());
    }

    #[test]
    fn draining_also_stops_at_the_event_cap() {
        let start = Instant::now();
        let events: Vec<_> = (0..5).map(|_| (Duration::ZERO, key('a'))).collect();
        let mut source = FakeSource::with_gaps(start, &events);
        let drained = burst::drain(&mut source, burst::BURST_GAP, burst::BURST_DRAIN_CAP, 2)
            .expect("drain fake source");
        assert_eq!(drained.len(), 2);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "thar-rs-terminal-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn quitting_after_an_external_edit_fails_and_leaves_the_file_untouched() {
        let directory = TempDir::new("finish");
        let path = directory.path().join("todo.txt");
        std::fs::write(&path, b"a\n").expect("seed the file");
        let limits = ReadLimits::DEFAULT;
        let bytes = std::fs::read(&path).expect("read baseline");
        let now = Instant::now();

        let mut app = App::new(
            path.clone(),
            vec![Todo::parse_line("a", TodoId::new(0))],
            "2026-11-15".parse::<TodoDate>().expect("valid date"),
        );
        let id = app.todos()[0].id;
        app.apply_action(Action::Toggle { ids: vec![id] }, now);
        assert!(app.is_dirty());

        let mut sync = FileSync::new(&path, limits, bytes);
        let mut store = SaveGuard::new(&path, limits, BackupPolicy::None);
        let external = b"external\nedit\n";
        std::fs::write(&path, external).expect("external edit");

        assert!(finish(&mut app, &mut store, &mut sync, now).is_err());
        assert_eq!(std::fs::read(&path).expect("read target"), external);
        assert!(app.is_dirty(), "the refused save must keep the app dirty");
    }

    fn key_event(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)
    }

    fn key(character: char) -> Event {
        Event::Key(key_event(character))
    }

    fn release(character: char, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent {
            kind: KeyEventKind::Release,
            ..KeyEvent::new(KeyCode::Char(character), modifiers)
        })
    }

    fn r(character: char) -> Event {
        release(character, KeyModifiers::NONE)
    }

    fn altgr(character: char) -> Event {
        Event::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ))
    }
}
