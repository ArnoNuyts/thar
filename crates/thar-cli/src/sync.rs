//! Poll-based file watching for the event loop.
//!
//! The Ink app watches the todo file through `node:fs.watch`, debounces a
//! reload by 500 ms, ignores events for one second after its own write, and
//! reloads on a content change. `thar-rs` needs the same behaviour without a
//! new dependency and without platform-specific event APIs, so this module
//! polls the file metadata instead:
//!
//! - every [`POLL_INTERVAL`] (250 ms) it compares the modification time and
//!   length against the last observed stamp;
//! - a changed stamp starts a [`RELOAD_DEBOUNCE`] (500 ms) quiet period, which
//!   restarts on the next change so a slow editor writing in several steps
//!   still produces one read;
//! - for [`SELF_WRITE_WINDOW`] (1 s) after a save through [`FileSync::flush`] a
//!   reload is suppressed, because the change is this session's own save;
//! - when the quiet period ends the bytes are read and compared against the
//!   last accepted content, so a touch (mtime changes, bytes do not) never
//!   reloads.
//!
//! Polling and self-write timing take explicit [`Instant`]s through
//! [`FileSync::flush`] and [`FileSync::apply`], so tests drive the watcher
//! without sleeping.
//!
//! # Policy
//!
//! - The external file wins. A reload replaces the in-memory list and clears
//!   the undo history ([`thar_tui::App::reloaded`]).
//! - A failed read or parse keeps the last good list, cancels a pending save,
//!   and puts the session in the save-blocked recovery state
//!   (`app.load_error`). The next successful reload clears it and re-enables
//!   writes.
//! - A failed reload is not retried on a timer: the metadata must change again
//!   before another read happens, so a rejected file cannot cause a toast loop.
//! - Polling never writes or recreates the target; saves go through
//!   [`FileSync::flush`] and its guard. Deletes and unreadable files are
//!   reported instead.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use thar_core::ReadLimits;
use thar_store::{BackupPolicy, SaveGuard};
use thar_tui::App;

use crate::file::{LoadError, error_chain, parse_bytes, read_bytes};

/// How often the file metadata is checked, while the loop is idle.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Quiet period after the last metadata change before the file is read.
///
/// Matches `DEFAULT_RELOAD_DEBOUNCE_MS` in `hooks/useTodoFileSync.ts`.
pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(500);

/// Window after a save in which a change is treated as this session's write.
///
/// Matches the hook's `Date.now() - lastWriteTimeRef.current < 1000` guard.
pub const SELF_WRITE_WINDOW: Duration = Duration::from_secs(1);

/// The modification stamp the watcher compares between polls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    /// Modification time, if the filesystem reports one.
    modified: Option<SystemTime>,
    /// File length in bytes.
    len: u64,
}

impl Stamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        }
    }
}

/// A poll-based watcher for one todo file.
///
/// Construct it once per session with [`FileSync::new`], which owns the
/// accepted-content rules. The watcher does no I/O at construction.
#[derive(Debug)]
pub struct FileSync {
    path: PathBuf,
    limits: ReadLimits,
    guard: SaveGuard,
    /// The content the session last accepted (a load, a reload, or a save).
    accepted: Vec<u8>,
    /// The metadata seen at the last poll, or `None` when the file is missing.
    observed: Option<Stamp>,
    /// When the next metadata check is due.
    next_poll: Instant,
    /// When a metadata change was first seen, for the reload debounce.
    changed_at: Option<Instant>,
    /// End of the self-write suppression window.
    suppress_until: Option<Instant>,
}

impl FileSync {
    /// Start watching `path` with the same limits the initial load used, at
    /// `now`.
    ///
    /// `contents` is the exact bytes the caller loaded and parsed; it becomes
    /// the first comparison target and the bytes the next save expects. The
    /// watcher does no I/O at construction, so a change between the load and
    /// the watcher cannot be mistaken for this session's own state. The first
    /// poll arms one debounce immediately, so it re-reads the file once the
    /// quiet period ends and reports whether it still matches `contents`: equal
    /// bytes are unchanged, different bytes reload.
    #[must_use]
    pub fn new(
        path: impl Into<PathBuf>,
        limits: ReadLimits,
        contents: Vec<u8>,
        backup: BackupPolicy,
        now: Instant,
    ) -> Self {
        let path = path.into();
        let guard = SaveGuard::new(path.clone(), limits, backup);
        Self {
            path,
            limits,
            guard,
            accepted: contents,
            observed: None,
            next_poll: now,
            changed_at: Some(now),
            suppress_until: None,
        }
    }

    /// Write the dirty list now and record the outcome.
    ///
    /// On success the written bytes become the accepted content and the
    /// self-write window starts after the rename. On failure the target is
    /// untouched, the app records the bounded error and stays dirty.
    pub fn flush(&mut self, app: &mut App, now: Instant) {
        let expected = &self.accepted;
        match self.guard.save(app.todos().iter(), expected) {
            Ok(bytes) => {
                self.note_write(now);
                self.accepted = bytes;
                app.mark_saved();
            }
            Err(error) => app.mark_save_failed(now, error.to_string()),
        }
    }

    /// Flush a dirty list before quitting, then fail if it is still dirty.
    ///
    /// # Errors
    ///
    /// Returns an error when the last save failed and the list is still dirty.
    pub fn finish(&mut self, app: &mut App, now: Instant) -> io::Result<()> {
        if app.is_dirty() {
            self.flush(app, now);
        }
        if app.is_dirty() {
            return Err(io::Error::other(
                "unsaved changes: the last save failed; the file was left untouched",
            ));
        }
        Ok(())
    }

    /// Record a save at `now`.
    ///
    /// Restarts the self-write window and re-reads the metadata, so the save's
    /// own rename is not mistaken for an external change. A change that was
    /// already pending before the save is kept: the content comparison after
    /// the window decides whether it was a real external edit.
    fn note_write(&mut self, now: Instant) {
        self.suppress_until = Some(now + SELF_WRITE_WINDOW);
        self.next_poll = now + POLL_INTERVAL;
        self.observed = fs::metadata(&self.path)
            .ok()
            .map(|metadata| Stamp::of(&metadata));
    }

    /// How long the event loop may wait before the next metadata check or
    /// reload deadline.
    ///
    /// Never longer than [`POLL_INTERVAL`]. The caller clamps it to at least
    /// 1 ms so a due deadline wakes the loop instead of spinning it.
    #[must_use]
    pub fn poll_timeout(&self, now: Instant) -> Duration {
        let mut timeout = self.next_poll.saturating_duration_since(now);

        if let Some(changed_at) = self.changed_at {
            let due = match self.suppress_until {
                Some(until) if until > now => until,
                _ => changed_at + RELOAD_DEBOUNCE,
            };
            timeout = timeout.min(due.saturating_duration_since(now));
        }

        timeout.min(POLL_INTERVAL)
    }

    /// Read the file when a change was seen and the debounce and self-write
    /// window have elapsed.
    fn read_due(&mut self, now: Instant) -> Option<Result<Vec<u8>, LoadError>> {
        if now >= self.next_poll {
            self.next_poll = now + POLL_INTERVAL;
            self.observe(now);
        }

        let changed_at = self.changed_at?;

        if self.suppress_until.is_some_and(|until| now < until) {
            return None;
        }
        if now < changed_at + RELOAD_DEBOUNCE {
            return None;
        }

        // One read per change. Clearing the deadline first means a failed read
        // is not retried until the metadata changes again: a rejected file must
        // not produce a toast loop.
        self.changed_at = None;
        Some(read_bytes(&self.path, &self.limits))
    }

    /// Check for a change and apply it to the app: reload the list, or enter
    /// save-blocked recovery.
    ///
    /// The bytes are parsed once. On success they become the accepted content
    /// in the same step, so the bytes that were parsed are exactly the bytes a
    /// later save compares against. Equal accepted bytes are a no-op for a
    /// healthy session, but during recovery they mean an external fix restored
    /// the accepted bytes: re-parse them so an unsaved in-memory edit is
    /// replaced instead of being marked saved.
    pub fn apply(&mut self, app: &mut App, now: Instant) {
        let Some(result) = self.read_due(now) else {
            return;
        };
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(error) => {
                app.reload_failed(error_chain(&error), now);
                return;
            }
        };

        let changed = bytes != self.accepted;
        if !changed && app.load_error().is_none() {
            return;
        }

        let todos = match parse_bytes(&bytes, &self.limits) {
            Ok(todos) => todos,
            Err(error) => {
                app.reload_failed(error_chain(&error), now);
                return;
            }
        };

        if changed {
            self.accepted = bytes;
        }
        app.reloaded(todos, now);
    }

    /// Refresh the observed stamp and arm the debounce when it changed.
    fn observe(&mut self, now: Instant) {
        match fs::metadata(&self.path) {
            Ok(metadata) => {
                let stamp = Stamp::of(&metadata);
                if self.observed != Some(stamp) {
                    self.observed = Some(stamp);
                    self.changed_at = Some(now);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.observed.is_some() {
                    self.observed = None;
                    self.changed_at = Some(now);
                }
            }
            // A transient metadata failure is retried at the next poll. It is
            // not evidence of a content change, and showing it would toast on
            // every poll.
            Err(_) => {}
        }
    }
}
