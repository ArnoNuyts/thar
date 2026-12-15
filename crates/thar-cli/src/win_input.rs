//! Windows key decoding and paste-burst detection.

use std::io;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use thar_tui::App;
use thar_tui::event::LastClick;

use crate::terminal::dispatch_event;

/// Minimum printable presses in one burst that are a paste.
const BURST_PASTE_MIN: usize = 3;

/// Longest wait for the next key while a burst is in progress.
pub(crate) const BURST_GAP: Duration = Duration::from_millis(30);

/// Pending presses older than this are dropped when the next key is decoded.
const STALE_KEY: Duration = Duration::from_secs(1);

/// Event and clock source behind paste draining.
pub(crate) trait EventSource {
    /// Wait up to `timeout` for an event, advancing the clock by what passed.
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;

    /// Read the event announced by [`EventSource::poll`].
    fn read(&mut self) -> io::Result<Event>;

    /// The current instant on this source's clock.
    fn now(&self) -> Instant;
}

/// The real crossterm source.
#[cfg(windows)]
pub(crate) struct CrosstermSource;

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

/// Clear the Ctrl+Alt that crossterm reports instead of AltGr.
///
/// Windows reports AltGr as `Ctrl+Alt` plus the composed character. The
/// keymap reads Ctrl or Alt as a command, so the pair is stripped for
/// non-alphanumeric characters (where AltGr produces symbols) and kept for
/// ASCII letters and digits so shortcuts such as `Ctrl+Alt+q` survive.
pub(crate) fn normalize(mut key: KeyEvent) -> KeyEvent {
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

#[derive(Clone, Copy)]
struct Press {
    code: KeyCode,
    at: Instant,
    modifiers: KeyModifiers,
}

/// Session-scoped decoder for Windows key events.
///
/// conhost reports Alt+numpad characters as a lone `Release` of the composed
/// character. Presses are tracked with their timestamp so ordinary key-ups are
/// dropped, stale presses expire before a lone release arrives, and an
/// unmatched non-ASCII release is promoted to a press only when no shifted or
/// AltGr press swallowed it.
#[derive(Default)]
pub(crate) struct WinKeys {
    down: Vec<Press>,
}

impl WinKeys {
    /// Decode one event at `now`; `None` means the event was only a key-up.
    pub(crate) fn decode(&mut self, event: Event, now: Instant) -> Option<Event> {
        self.down
            .retain(|press| now.saturating_duration_since(press.at) < STALE_KEY);

        let mut key = match event {
            Event::Key(key) => key,
            event @ (Event::FocusLost | Event::FocusGained) => {
                self.down.clear();
                return Some(event);
            }
            other => return Some(other),
        };
        let modifiers = key.modifiers;
        key = normalize(key);

        if key.kind != KeyEventKind::Release {
            self.record(key.code, now, modifiers);
            return Some(Event::Key(key));
        }

        if let Some(index) = self
            .down
            .iter()
            .rposition(|press| same_key(press.code, key.code))
        {
            self.down.remove(index);
            return None;
        }

        if let Some(press) = self.down.last()
            && (press.modifiers.contains(KeyModifiers::SHIFT)
                || press
                    .modifiers
                    .contains(KeyModifiers::CONTROL | KeyModifiers::ALT))
        {
            self.down.pop();
            return None;
        }

        if !matches!(key.code, KeyCode::Char(character) if !character.is_ascii()) {
            return None;
        }

        key.kind = KeyEventKind::Press;
        key.modifiers
            .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
        Some(Event::Key(key))
    }

    fn record(&mut self, code: KeyCode, now: Instant, modifiers: KeyModifiers) {
        if matches!(code, KeyCode::Char(character) if character.len_utf16() == 2) {
            return;
        }
        if let Some(press) = self
            .down
            .iter_mut()
            .rev()
            .find(|press| same_key(press.code, code))
        {
            press.at = now;
            press.modifiers = modifiers;
        } else {
            self.down.push(Press {
                code,
                at: now,
                modifiers,
            });
        }
    }
}

/// Characters that can be part of a Windows paste, in their pasted form.
fn burst_char(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Enter if !key.modifiers.intersects(KeyModifiers::ALT) => Some('\n'),
        KeyCode::Tab if key.modifiers.is_empty() => Some('\t'),
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !character.is_control() =>
        {
            Some(character)
        }
        _ => None,
    }
}

fn is_burst_key(key: &KeyEvent) -> bool {
    burst_char(key).is_some()
}

/// Drain queued events after a burst key until a gap of `gap` appears.
pub(crate) fn drain(
    source: &mut impl EventSource,
    gap: Duration,
) -> io::Result<Vec<(Event, Instant)>> {
    let mut drained = Vec::new();
    while source.poll(gap)? {
        let event = source.read()?;
        drained.push((event, source.now()));
    }
    Ok(drained)
}

/// Coalesce a burst of key presses into one paste event.
///
/// A run of at least [`BURST_PASTE_MIN`] presses with a second distinct
/// [`KeyCode`] becomes `Event::Paste(text)` with `\n` for Enter and `\t` for
/// Tab; shorter runs, auto-repeat of one key, and every other event pass
/// through unchanged.
#[cfg(test)]
pub(crate) fn coalesce_burst(events: impl IntoIterator<Item = Event>) -> Vec<Event> {
    coalesce_timed(events.into_iter().map(|event| (event, ())))
        .into_iter()
        .map(|(event, ())| event)
        .collect()
}

fn coalesce_timed<T: Copy>(events: impl IntoIterator<Item = (Event, T)>) -> Vec<(Event, T)> {
    let mut coalesced = Vec::new();
    let mut run: Vec<(KeyEvent, char, T)> = Vec::new();
    for (event, at) in events {
        match event {
            Event::Key(key) => {
                if let Some(character) = burst_char(&key) {
                    run.push((key, character, at));
                } else {
                    flush_burst(&mut run, &mut coalesced);
                    coalesced.push((Event::Key(key), at));
                }
            }
            other => {
                flush_burst(&mut run, &mut coalesced);
                coalesced.push((other, at));
            }
        }
    }
    flush_burst(&mut run, &mut coalesced);
    coalesced
}

fn flush_burst<T: Copy>(run: &mut Vec<(KeyEvent, char, T)>, coalesced: &mut Vec<(Event, T)>) {
    let coalesce = run.len() >= BURST_PASTE_MIN
        && run
            .iter()
            .skip(1)
            .any(|(key, _, _)| key.code != run[0].0.code);
    if coalesce {
        let at = run[0].2;
        let mut text = String::with_capacity(run.len());
        for (_, character, _) in run.drain(..) {
            text.push(character);
        }
        coalesced.push((Event::Paste(text), at));
    } else {
        coalesced.extend(run.drain(..).map(|(key, _, at)| (Event::Key(key), at)));
    }
}

/// Apply one Windows event at `now`, coalescing pasted key presses.
///
/// # Errors
///
/// Propagates event-read failures while draining the queue.
pub(crate) fn handle_event(
    source: &mut impl EventSource,
    app: &mut App,
    event: Event,
    now: Instant,
    last_click: &mut Option<LastClick>,
    keys: &mut WinKeys,
) -> io::Result<()> {
    let Some(event) = keys.decode(event, now) else {
        return Ok(());
    };

    if let Event::Key(ref key) = event
        && is_burst_key(key)
    {
        let mut queued = vec![(event, now)];
        for (raw, at) in drain(source, BURST_GAP)? {
            if let Some(decoded) = keys.decode(raw, at) {
                queued.push((decoded, at));
            }
        }
        for (event, at) in coalesce_timed(queued) {
            dispatch_event(app, event, at, last_click);
        }
        return Ok(());
    }

    dispatch_event(app, event, now, last_click);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BURST_GAP, EventSource, WinKeys, burst_char, coalesce_burst, drain, handle_event, normalize,
    };
    use std::collections::VecDeque;
    use std::io;
    use std::time::{Duration, Instant};

    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use thar_tui::App;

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

    fn decode_at(keys: &mut WinKeys, events: &[(u64, Event)]) -> Vec<Event> {
        let start = Instant::now();
        events
            .iter()
            .filter_map(|(ms, event)| {
                keys.decode(event.clone(), start + Duration::from_millis(*ms))
            })
            .collect()
    }

    #[test]
    fn a_burst_of_three_or_more_presses_is_one_paste() {
        let events = vec![
            key('q'),
            key('u'),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            key('x'),
        ];
        assert_eq!(
            coalesce_burst(events),
            [Event::Paste("qu\nx".to_owned())],
            "a pasted 'qu\\nx' must not run 'q' or Enter as list commands"
        );
    }

    #[test]
    fn a_lone_press_stays_a_key() {
        let events = vec![key('z')];
        assert_eq!(
            coalesce_burst(events.clone()),
            events,
            "one key is not a paste"
        );
    }

    #[test]
    fn a_short_burst_stays_keys() {
        let events = vec![key('h'), key('i')];
        assert_eq!(
            coalesce_burst(events.clone()),
            events,
            "two keys are not a paste"
        );
    }

    #[test]
    fn a_burst_ends_at_the_first_non_key_event() {
        let events = vec![
            key('a'),
            key('b'),
            key('c'),
            Event::Resize(80, 24),
            key('d'),
            key('e'),
            key('f'),
        ];
        assert_eq!(
            coalesce_burst(events),
            [
                Event::Paste("abc".to_owned()),
                Event::Resize(80, 24),
                Event::Paste("def".to_owned()),
            ]
        );
    }

    #[test]
    fn modified_keys_and_navigation_stay_single_keys() {
        let events = vec![
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            key('b'),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT)),
        ];
        assert_eq!(coalesce_burst(events.clone()), events);
    }

    #[test]
    fn auto_repeat_is_not_a_paste() {
        let events = vec![key('z'), key('z'), key('z')];
        assert_eq!(coalesce_burst(events.clone()), events);
    }

    #[test]
    fn a_tab_joins_a_burst() {
        let events = vec![
            key('a'),
            key('b'),
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            key('c'),
        ];
        assert_eq!(coalesce_burst(events), [Event::Paste("ab\tc".to_owned())]);
        assert_eq!(
            burst_char(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
            None
        );
    }

    #[test]
    fn altgr_characters_join_a_burst() {
        let mut keys = WinKeys::default();
        let events = [
            Event::Key(key_event('a')),
            altgr('@'),
            Event::Key(key_event('b')),
        ];
        let decoded: Vec<Event> = events
            .into_iter()
            .filter_map(|event| keys.decode(event, Instant::now()))
            .collect();
        assert_eq!(coalesce_burst(decoded), [Event::Paste("a@b".to_owned())]);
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
        for symbol in ['@', '~', '€'] {
            let altgr = KeyEvent::new(
                KeyCode::Char(symbol),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            );
            assert_eq!(
                normalize(altgr),
                KeyEvent::new(KeyCode::Char(symbol), KeyModifiers::NONE),
                "AltGr must type {symbol:?} instead of running a command"
            );
        }
        let ctrl = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(normalize(ctrl), ctrl);
    }

    #[test]
    fn modifier_rollover_and_astral_characters_decode_once() {
        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(
                &mut keys,
                &[(0, key('f')), (20, key('é')), (40, r('f')), (60, r('é')),]
            ),
            [key('f'), key('é')],
            "café rollover"
        );

        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(
                &mut keys,
                &[(0, key('😀')), (1, key('l')), (2, r('l')), (3, r('—'))]
            ),
            [key('😀'), key('l'), key('—')],
            "astral press must not swallow the next lone release"
        );

        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(&mut keys, &[(0, key('é')), (1, r('v')), (2, r('é'))]),
            [key('é')],
            "an unseen release must not pop a real press"
        );

        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(
                &mut keys,
                &[
                    (0, key('é')),
                    (1, key('a')),
                    (2, r('é')),
                    (3, key('a')),
                    (4, r('a')),
                    (5, r('€')),
                ]
            ),
            [key('é'), key('a'), key('a'), key('€')],
            "the matching press is removed by position"
        );

        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(
                &mut keys,
                &[
                    (0, key('é')),
                    (1, release('2', KeyModifiers::SHIFT)),
                    (2, release('é', KeyModifiers::ALT)),
                ]
            ),
            [key('é')],
            "a shifted release and then the held key's release both drop"
        );
    }

    #[test]
    fn rollover_and_alt_numpad_cases_still_produce_their_character() {
        for (press, release) in [('@', 'à'), ('~', 'é'), ('`', 'è'), ('^', 'ç')] {
            let mut keys = WinKeys::default();
            let decoded = decode_at(&mut keys, &[(0, altgr(press)), (1, r(release))]);
            assert_eq!(decoded, [key(press)], "press {press:?} release {release:?}");
        }
        for (press, release) in [('2', 'é'), ('7', 'è'), ('9', 'ç'), ('0', 'à')] {
            let mut keys = WinKeys::default();
            let shifted = Event::Key(KeyEvent::new(KeyCode::Char(press), KeyModifiers::SHIFT));
            let decoded = decode_at(&mut keys, &[(0, shifted.clone()), (1, r(release))]);
            assert_eq!(
                decoded,
                [Event::Key(KeyEvent::new(
                    KeyCode::Char(press),
                    KeyModifiers::SHIFT
                ))],
                "press {press:?} release {release:?}"
            );
        }
        for (press, release) in [
            (
                Event::Key(KeyEvent::new(KeyCode::Char('Ü'), KeyModifiers::SHIFT)),
                r('ü'),
            ),
            (key('é'), release('É', KeyModifiers::NONE)),
        ] {
            let mut keys = WinKeys::default();
            assert_eq!(
                decode_at(&mut keys, &[(0, press.clone()), (1, release)]),
                [press]
            );
        }
    }

    #[test]
    fn stale_presses_expire_but_auto_repeat_refreshes_them() {
        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(
                &mut keys,
                &[
                    (0, key('é')),
                    (1200, release('2', KeyModifiers::SHIFT)),
                    (1201, release('é', KeyModifiers::ALT)),
                ]
            ),
            [key('é'), key('é')],
            "a stale press must not swallow the later Alt+numpad release"
        );

        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(&mut keys, &[(0, key('é')), (900, key('é')), (1700, r('é'))]),
            [key('é'), key('é')],
            "auto-repeat refreshes the held press so its release still matches"
        );
    }

    #[test]
    fn focus_changes_clear_pending_presses() {
        for focus in [Event::FocusLost, Event::FocusGained] {
            let mut keys = WinKeys::default();
            let start = Instant::now();
            assert_eq!(keys.decode(key('é'), start), Some(key('é')));
            assert_eq!(keys.decode(focus.clone(), start), Some(focus));
            assert_eq!(
                keys.decode(r('é'), start),
                Some(key('é')),
                "focus clears the pending press so a lone release is promoted"
            );
        }
    }

    #[test]
    fn a_lone_alt_numpad_release_decodes_to_a_press() {
        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(&mut keys, &[(0, r('“'))]),
            [Event::Key(KeyEvent::new(
                KeyCode::Char('“'),
                KeyModifiers::NONE
            ))]
        );
        let mut keys = WinKeys::default();
        assert!(decode_at(&mut keys, &[(0, r('a'))]).is_empty());
    }

    #[test]
    fn ctrl_enter_does_not_split_a_paste() {
        let events = vec![
            key('a'),
            key('b'),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            key('c'),
        ];
        assert_eq!(
            coalesce_burst(events),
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
        let drained: Vec<Event> = drain(&mut source, BURST_GAP)
            .expect("drain fake source")
            .into_iter()
            .map(|(event, _)| event)
            .collect();
        let expected: Vec<_> = events.iter().map(|(_, event)| event.clone()).collect();
        assert_eq!(drained, expected);
    }

    #[test]
    fn a_key_after_the_gap_is_left_for_the_next_iteration() {
        let start = Instant::now();
        let mut source = FakeSource::with_gaps(start, &[(Duration::from_millis(60), key('x'))]);
        assert!(
            drain(&mut source, BURST_GAP)
                .expect("drain fake source")
                .is_empty()
        );
        assert_eq!(source.now, start + BURST_GAP);
        assert_eq!(source.queued.len(), 1);
    }

    #[test]
    fn a_long_paste_with_short_gaps_is_one_burst() {
        let start = Instant::now();
        let events: Vec<_> = (0..1200)
            .map(|_| (Duration::from_millis(10), key('a')))
            .collect();
        let mut source = FakeSource::with_gaps(start, &events);
        let drained = drain(&mut source, BURST_GAP).expect("drain fake source");
        assert_eq!(drained.len(), 1200);
        assert!(source.queued.is_empty());
    }

    #[test]
    fn the_windows_pipeline_pastes_and_types_rollover_text() {
        let start = Instant::now();
        let mut app = App::fixture(&["one"], 40, 10);
        app.set_search_focused(true);
        let mut keys = WinKeys::default();
        let mut last_click = None;

        let mut at = start;
        for (gap, event) in [
            (Duration::ZERO, key('c')),
            (Duration::from_millis(20), key('a')),
            (Duration::from_millis(20), key('f')),
            (Duration::from_millis(20), key('é')),
            (Duration::from_millis(5), r('f')),
            (Duration::from_millis(5), r('é')),
            (Duration::from_millis(5), r('a')),
            (Duration::from_millis(5), r('c')),
        ] {
            at += gap;
            let mut source = FakeSource::with_gaps(at, &[]);
            handle_event(&mut source, &mut app, event, at, &mut last_click, &mut keys)
                .expect("handle key");
        }
        assert_eq!(app.search().query(), "café");

        // A burst from the fake source becomes one paste in the editor/search.
        let mut source = FakeSource::with_gaps(
            start,
            &[
                (Duration::from_millis(5), key('l')),
                (Duration::from_millis(5), key('o')),
                (Duration::from_millis(5), key(' ')),
                (Duration::from_millis(5), key('😀')),
            ],
        );
        handle_event(
            &mut source,
            &mut app,
            key('h'),
            start,
            &mut last_click,
            &mut keys,
        )
        .expect("handle paste");
        assert_eq!(app.search().query(), "caféhlo 😀");
    }
}
