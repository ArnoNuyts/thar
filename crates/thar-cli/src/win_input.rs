//! Windows key decoding and paste-burst detection.

use std::io;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};

/// Minimum printable presses in one burst that are a paste.
const BURST_PASTE_MIN: usize = 3;

/// Longest wait for the next key while a burst is in progress.
const BURST_GAP: Duration = Duration::from_millis(30);

/// Longest press-to-release time that can still be part of a paste.
const PASTE_HOLD_MAX: Duration = Duration::from_millis(5);

/// Backstop for an endless stream of key events.
const DRAIN_CAP: Duration = Duration::from_secs(5);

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
fn normalize(mut key: KeyEvent) -> KeyEvent {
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

enum Decoded {
    Event(Event),
    Released(Duration),
    Ignored,
}

/// Session-scoped decoder for Windows key events.
///
/// conhost reports Alt+numpad characters as a lone `Release` of the composed
/// character. Presses are tracked with their timestamp so ordinary key-ups are
/// dropped, stale presses expire, and an unmatched non-ASCII release is
/// promoted to a press only when no shifted or AltGr press swallowed it.
/// Known limits: a non-ASCII key held past [`STALE_KEY`] is forgotten before
/// its release, so the release types again; a lone Alt+numpad release while a
/// shifted or AltGr press is pending is swallowed by that rollover.
#[derive(Default)]
struct WinKeys {
    down: Vec<Press>,
}

impl WinKeys {
    /// Decode one event at `now`.
    fn decode(&mut self, event: Event, now: Instant) -> Decoded {
        self.down
            .retain(|press| now.saturating_duration_since(press.at) < STALE_KEY);

        let mut key = match event {
            Event::Key(key) => key,
            event @ (Event::FocusLost | Event::FocusGained) => {
                self.down.clear();
                return Decoded::Event(event);
            }
            other => return Decoded::Event(other),
        };
        let modifiers = key.modifiers;
        key = normalize(key);

        if key.kind != KeyEventKind::Release {
            self.record(key.code, now, modifiers);
            return Decoded::Event(Event::Key(key));
        }

        if let Some(index) = self
            .down
            .iter()
            .rposition(|press| same_key(press.code, key.code))
        {
            let press = self.down.remove(index);
            return Decoded::Released(now.saturating_duration_since(press.at));
        }

        if let Some(index) = self
            .down
            .iter()
            .rposition(|press| has_rollover_modifier(press.modifiers))
        {
            self.down.remove(index);
            return Decoded::Ignored;
        }

        if !matches!(key.code, KeyCode::Char(character) if !character.is_ascii()) {
            return Decoded::Ignored;
        }

        key.kind = KeyEventKind::Press;
        key.modifiers
            .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
        Decoded::Event(Event::Key(key))
    }

    fn record(&mut self, code: KeyCode, now: Instant, modifiers: KeyModifiers) {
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

fn has_rollover_modifier(modifiers: KeyModifiers) -> bool {
    modifiers.contains(KeyModifiers::SHIFT)
        || modifiers.contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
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

/// Drain queued events until the gap since the last key event passes.
fn drain(source: &mut impl EventSource, start: Instant) -> io::Result<Vec<(Event, Instant)>> {
    let mut drained = Vec::new();
    let mut last_key_at = start;
    let cap = start + DRAIN_CAP;
    loop {
        let now = source.now();
        let deadline = (last_key_at + BURST_GAP).min(cap);
        if now >= deadline {
            break;
        }
        if !source.poll(deadline - now)? {
            break;
        }
        let event = source.read()?;
        let at = source.now();
        if matches!(&event, Event::Key(_)) {
            last_key_at = at;
        }
        drained.push((event, at));
    }
    Ok(drained)
}

fn coalesce_timed(events: impl IntoIterator<Item = (Event, Instant)>) -> Vec<(Event, Instant)> {
    let mut coalesced = Vec::new();
    let mut run: Vec<(KeyEvent, char, Instant)> = Vec::new();
    let mut held: Vec<(Event, Instant)> = Vec::new();
    for (event, at) in events {
        match event {
            Event::Key(key) => match burst_char(&key) {
                Some(character) => run.push((key, character, at)),
                None => {
                    flush_burst(&mut run, &mut coalesced);
                    coalesced.append(&mut held);
                    coalesced.push((Event::Key(key), at));
                }
            },
            event if is_deferred(&event) => held.push((event, at)),
            other => {
                flush_burst(&mut run, &mut coalesced);
                coalesced.append(&mut held);
                coalesced.push((other, at));
            }
        }
    }
    flush_burst(&mut run, &mut coalesced);
    coalesced.append(&mut held);
    coalesced
}

fn is_deferred(event: &Event) -> bool {
    matches!(
        event,
        Event::Resize(..) | Event::FocusGained | Event::FocusLost
    ) || matches!(event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved)
}

fn flush_burst(run: &mut Vec<(KeyEvent, char, Instant)>, coalesced: &mut Vec<(Event, Instant)>) {
    let coalesce = run.len() >= BURST_PASTE_MIN
        && run
            .iter()
            .skip(1)
            .any(|(key, _, _)| key.code != run[0].0.code);
    if coalesce {
        let at = run[0].2;
        let text: String = run.drain(..).map(|(_, character, _)| character).collect();
        coalesced.push((Event::Paste(text), at));
    } else {
        coalesced.extend(run.drain(..).map(|(key, _, at)| (Event::Key(key), at)));
    }
}

/// Windows input pipeline: decode keys and coalesce pasted bursts.
pub(crate) struct WinInput<S> {
    source: S,
    keys: WinKeys,
}

impl<S: EventSource> WinInput<S> {
    /// Wrap an event source with a fresh key decoder.
    pub(crate) fn new(source: S) -> Self {
        Self {
            source,
            keys: WinKeys::default(),
        }
    }

    /// Decode one event and its burst, without dispatching anything.
    ///
    /// # Errors
    ///
    /// Propagates event-read failures while draining the queue.
    pub(crate) fn events(
        &mut self,
        event: Event,
        now: Instant,
    ) -> io::Result<Vec<(Event, Instant)>> {
        let first = match self.keys.decode(event, now) {
            Decoded::Event(event) => event,
            Decoded::Released(_) | Decoded::Ignored => return Ok(Vec::new()),
        };
        if !matches!(&first, Event::Key(key) if burst_char(key).is_some()) {
            return Ok(vec![(first, now)]);
        }

        let mut events = vec![(first, now)];
        let mut quick = true;
        for (raw, at) in drain(&mut self.source, now)? {
            match self.keys.decode(raw, at) {
                Decoded::Event(event) => events.push((event, at)),
                Decoded::Released(held) if held > PASTE_HOLD_MAX => quick = false,
                Decoded::Released(_) | Decoded::Ignored => {}
            }
        }
        if quick {
            Ok(coalesce_timed(events))
        } else {
            Ok(events)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DRAIN_CAP, EventSource, WinInput, WinKeys, burst_char, drain, normalize};
    use std::collections::VecDeque;
    use std::io;
    use std::time::{Duration, Instant};

    use ratatui::crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
    };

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

    fn moved() -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn decode_at(keys: &mut WinKeys, events: &[(u64, Event)]) -> Vec<Event> {
        let start = Instant::now();
        events
            .iter()
            .filter_map(|(ms, event)| {
                match keys.decode(event.clone(), start + Duration::from_millis(*ms)) {
                    super::Decoded::Event(event) => Some(event),
                    super::Decoded::Released(_) | super::Decoded::Ignored => None,
                }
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
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(
            coalesced,
            [Event::Paste("qu\nx".to_owned())],
            "a pasted 'qu\\nx' must not run 'q' or Enter as list commands"
        );
    }

    #[test]
    fn a_lone_press_stays_a_key() {
        let events = vec![key('z')];
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.clone().into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(coalesced, events, "one key is not a paste");
    }

    #[test]
    fn a_short_burst_stays_keys() {
        let events = vec![key('h'), key('i')];
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.clone().into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(coalesced, events, "two keys are not a paste");
    }

    #[test]
    fn a_burst_ends_at_the_first_non_key_event() {
        let events = vec![
            key('a'),
            key('b'),
            key('c'),
            Event::Paste("paste".to_owned()),
            key('d'),
            key('e'),
            key('f'),
        ];
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(
            coalesced,
            [
                Event::Paste("abc".to_owned()),
                Event::Paste("paste".to_owned()),
                Event::Paste("def".to_owned()),
            ]
        );
    }

    #[test]
    fn deferred_events_do_not_split_a_burst() {
        let events = vec![
            key('a'),
            key('b'),
            moved(),
            Event::Resize(80, 24),
            Event::FocusGained,
            key('c'),
        ];
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(
            coalesced,
            [
                Event::Paste("abc".to_owned()),
                moved(),
                Event::Resize(80, 24),
                Event::FocusGained,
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
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.clone().into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(coalesced, events);
    }

    #[test]
    fn auto_repeat_is_not_a_paste() {
        let events = vec![key('z'), key('z'), key('z')];
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.clone().into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(coalesced, events);
    }

    #[test]
    fn a_tab_joins_a_burst() {
        let events = vec![
            key('a'),
            key('b'),
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            key('c'),
        ];
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(coalesced, [Event::Paste("ab\tc".to_owned())]);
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
            .filter_map(|event| match keys.decode(event, Instant::now()) {
                super::Decoded::Event(event) => Some(event),
                super::Decoded::Released(_) | super::Decoded::Ignored => None,
            })
            .collect();
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(decoded.into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(coalesced, [Event::Paste("a@b".to_owned())]);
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
    fn rolled_over_modifier_releases_do_not_type_extra_characters() {
        let mut keys = WinKeys::default();
        let shifted_two = Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::SHIFT));
        assert_eq!(
            decode_at(
                &mut keys,
                &[
                    (0, shifted_two.clone()),
                    (40, key(' ')),
                    (60, r('é')),
                    (90, r(' ')),
                ]
            ),
            [shifted_two, key(' ')],
            "Shift released first must not promote the next release"
        );

        let mut keys = WinKeys::default();
        assert_eq!(
            decode_at(
                &mut keys,
                &[(0, altgr('@')), (40, key('a')), (60, r('à')), (90, r('a'))]
            ),
            [key('@'), key('a')],
            "AltGr released first must not promote the next release"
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
            assert!(matches!(
                keys.decode(key('é'), start),
                super::Decoded::Event(event) if event == key('é')
            ));
            assert!(matches!(
                keys.decode(focus.clone(), start),
                super::Decoded::Event(event) if event == focus
            ));
            assert!(matches!(
                keys.decode(r('é'), start),
                super::Decoded::Event(event) if event == key('é')
            ));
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
        let at = Instant::now();
        let coalesced: Vec<Event> =
            super::coalesce_timed(events.into_iter().map(|event| (event, at)))
                .into_iter()
                .map(|(event, _)| event)
                .collect();
        assert_eq!(
            coalesced,
            [Event::Paste("ab\nc".to_owned())],
            "a pasted LF arrives as Ctrl+Enter on Windows"
        );
    }

    #[test]
    fn matched_release_reports_the_hold_time() {
        let mut keys = WinKeys::default();
        let start = Instant::now();
        assert!(matches!(
            keys.decode(key('a'), start),
            super::Decoded::Event(_)
        ));
        match keys.decode(r('a'), start + Duration::from_millis(40)) {
            super::Decoded::Released(held) => {
                assert_eq!(held, Duration::from_millis(40));
            }
            _ => panic!("expected a matched release"),
        }
    }

    #[test]
    fn held_typing_is_not_coalesced_into_a_paste() {
        let start = Instant::now();
        let source = FakeSource::with_gaps(
            start,
            &[
                (Duration::from_millis(20), key('z')),
                (Duration::from_millis(20), r('h')),
                (Duration::ZERO, key('h')),
                (Duration::from_millis(20), r('z')),
                (Duration::from_millis(20), r('h')),
            ],
        );
        let mut input = WinInput::new(source);
        let events = input.events(key('h'), start).expect("events");
        let chars: Vec<char> = events
            .into_iter()
            .filter_map(|(event, _)| match event {
                Event::Key(key) => match key.code {
                    KeyCode::Char(character) => Some(character),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(chars, ['h', 'z', 'h']);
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
    fn mouse_moves_do_not_extend_the_drain_deadline() {
        let start = Instant::now();
        let moves: Vec<_> = (0..500)
            .map(|_| (Duration::from_millis(10), moved()))
            .collect();
        let mut source = FakeSource::with_gaps(start, &moves);
        let drained = drain(&mut source, start).expect("drain fake source");
        assert_eq!(source.now, start + Duration::from_millis(30));
        assert!(!drained.is_empty());
    }

    #[test]
    fn moves_and_resizes_inside_a_key_run_keep_one_paste() {
        let start = Instant::now();
        let source = FakeSource::with_gaps(
            start,
            &[
                (Duration::from_millis(5), moved()),
                (Duration::from_millis(5), key('b')),
                (Duration::from_millis(5), Event::Resize(80, 24)),
                (Duration::from_millis(5), key('c')),
            ],
        );
        let mut input = WinInput::new(source);
        let events = input.events(key('a'), start).expect("events");
        assert_eq!(events[0].0, Event::Paste("abc".to_owned()));
        assert_eq!(
            events[1..]
                .iter()
                .map(|(event, _)| event.clone())
                .collect::<Vec<_>>(),
            [moved(), Event::Resize(80, 24)]
        );
    }

    #[test]
    fn a_key_after_the_gap_is_left_for_the_next_iteration() {
        let start = Instant::now();
        let mut source = FakeSource::with_gaps(start, &[(Duration::from_millis(60), key('x'))]);
        assert!(
            drain(&mut source, start)
                .expect("drain fake source")
                .is_empty()
        );
        assert_eq!(source.now, start + Duration::from_millis(30));
        assert_eq!(source.queued.len(), 1);
    }

    #[test]
    fn a_long_paste_with_short_gaps_is_one_burst() {
        let start = Instant::now();
        let events: Vec<_> = (0..1200)
            .map(|_| (Duration::from_millis(2), key('a')))
            .collect();
        let mut source = FakeSource::with_gaps(start, &events);
        let drained = drain(&mut source, start).expect("drain fake source");
        assert_eq!(drained.len(), 1200);
        assert!(source.queued.is_empty());
    }

    #[test]
    fn a_continuous_key_stream_stops_at_the_total_cap() {
        let start = Instant::now();
        let events: Vec<_> = (0..600)
            .map(|_| (Duration::from_millis(10), key('a')))
            .collect();
        let mut source = FakeSource::with_gaps(start, &events);
        let _ = drain(&mut source, start).expect("drain fake source");
        assert_eq!(source.now, start + DRAIN_CAP);
        assert!(!source.queued.is_empty());
    }
}
