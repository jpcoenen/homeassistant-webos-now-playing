//! Per-app media detectors.
//!
//! Each supported app lives in its own module and implements [`Detector`].
//! To add a new app, create a module here and register it in [`detectors`].
//! Multiple detectors may match the same `app_id` (for example, to support
//! different webOS or app versions); they are tried in registration order
//! until one returns `Some`.

mod nebula;
mod npo;
mod nuvio;
mod open;
mod plex;
mod plxnative;
mod youtube;

use crate::playback::{PlayState, Playback};
use std::time::Instant;

/// Per-poll context passed to app detectors.
///
/// Caches the TV's ACB playback state lazily so at most one Luna call happens per cycle,
/// carries the active foreground `app_id`, and provides a single timestamp for deterministic
/// state transitions and testing.
pub(crate) struct Poll<'a> {
    app_id: &'a str,
    now: Instant,
    acb: Option<Option<PlayState>>,
    fetch_acb: &'a mut dyn FnMut() -> Option<PlayState>,
}

impl<'a> Poll<'a> {
    pub(crate) fn new(app_id: &'a str, now: Instant, fetch_acb: &'a mut dyn FnMut() -> Option<PlayState>) -> Self {
        Self { app_id, now, acb: None, fetch_acb }
    }

    pub(crate) fn app_id(&self) -> &str {
        self.app_id
    }

    pub(crate) fn now(&self) -> Instant {
        self.now
    }

    pub(crate) fn acb_state(&mut self) -> Option<PlayState> {
        *self.acb.get_or_insert_with(|| (self.fetch_acb)())
    }
}

pub(crate) trait Detector {
    /// Whether this detector handles the given foreground `app_id`.
    fn matches(&self, app_id: &str) -> bool;

    /// Read playback state for the active app.
    ///
    /// Return `None` if this detector cannot read the app (allowing a later matching
    /// detector or the TV's ACB fallback to run), or `Some(Playback::idle())` when the
    /// app is positively known to be idle.
    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback>;
}

/// Ordered list of active detectors. When multiple implementations match the same
/// `app_id`, register the more specific one first.
pub(crate) fn detectors() -> Vec<Box<dyn Detector>> {
    vec![
        Box::new(open::Open::new()),
        Box::new(npo::Npo::new()),
        Box::new(youtube::YouTube::new()),
        Box::new(plex::Plex::new()),
        Box::new(plxnative::PlxNative::new()),
        Box::new(nebula::Nebula::new()),
        Box::new(nuvio::Nuvio::new()),
    ]
}

/// Run matching detectors in order and fall back to ACB if none produce a reading.
pub(crate) fn detect(detectors: &mut [Box<dyn Detector>], poll: &mut Poll<'_>) -> Playback {
    let app_id = poll.app_id().to_string();
    detectors
        .iter_mut()
        .filter(|d| d.matches(&app_id))
        .find_map(|d| d.read(poll))
        .unwrap_or_else(|| Playback::new(poll.acb_state().unwrap_or(PlayState::Idle)))
}

/// JSON string contents as found in memory (with escapes) -> String.
pub(crate) fn json_text(raw: &[u8]) -> String {
    let mut q = Vec::with_capacity(raw.len() + 2);
    q.push(b'"');
    q.extend_from_slice(raw);
    q.push(b'"');
    serde_json::from_slice::<String>(&q).unwrap_or_else(|_| String::from_utf8_lossy(raw).into_owned())
}

pub(crate) fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubDetector {
        app_id: &'static str,
        result: Option<Playback>,
        calls: usize,
        read_acb: bool,
    }

    impl StubDetector {
        fn new(app_id: &'static str, result: Option<Playback>) -> Self {
            Self { app_id, result, calls: 0, read_acb: false }
        }
    }

    impl Detector for StubDetector {
        fn matches(&self, app_id: &str) -> bool {
            app_id == self.app_id
        }

        fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
            self.calls += 1;
            if self.read_acb {
                let _ = poll.acb_state();
            }
            self.result.clone()
        }
    }

    #[test]
    fn falls_through_matching_detectors_in_order() {
        let mut expected = Playback::new(PlayState::Playing);
        expected.title = Some("From v2".into());

        let mut list: Vec<Box<dyn Detector>> = vec![
            Box::new(StubDetector::new("app.example", None)),
            Box::new(StubDetector::new("app.example", Some(expected.clone()))),
            Box::new(StubDetector::new("app.example", Some(Playback::idle()))),
        ];
        let mut acb_calls = 0;
        let mut fetch = || {
            acb_calls += 1;
            Some(PlayState::Paused)
        };
        let mut poll = Poll::new("app.example", Instant::now(), &mut fetch);

        let got = detect(&mut list, &mut poll);
        assert_eq!(got, expected);
        assert_eq!(acb_calls, 0);
    }

    #[test]
    fn authoritative_idle_stops_fallback_and_skips_acb() {
        let mut list: Vec<Box<dyn Detector>> = vec![
            Box::new(StubDetector::new("app.example", Some(Playback::idle()))),
            Box::new(StubDetector::new("app.example", Some(Playback::new(PlayState::Playing)))),
        ];
        let mut acb_calls = 0;
        let mut fetch = || {
            acb_calls += 1;
            Some(PlayState::Playing)
        };
        let mut poll = Poll::new("app.example", Instant::now(), &mut fetch);

        let got = detect(&mut list, &mut poll);
        assert_eq!(got, Playback::idle());
        assert_eq!(acb_calls, 0);
    }

    #[test]
    fn falls_back_to_acb_when_no_detector_handles_app_or_all_return_none() {
        let mut first = StubDetector::new("app.example", None);
        first.read_acb = true;
        let mut list: Vec<Box<dyn Detector>> = vec![Box::new(first)];

        let mut acb_calls = 0;
        let mut fetch = || {
            acb_calls += 1;
            Some(PlayState::Paused)
        };
        let mut poll = Poll::new("app.example", Instant::now(), &mut fetch);

        // Detector called acb_state() and returned None; fallback reuses cached ACB result.
        let got = detect(&mut list, &mut poll);
        assert_eq!(got, Playback::new(PlayState::Paused));
        assert_eq!(acb_calls, 1);

        // Unmatched app falls back to Idle when ACB returns None.
        let mut none_calls = 0;
        let mut fetch_none = || {
            none_calls += 1;
            None
        };
        let mut poll_none = Poll::new("netflix", Instant::now(), &mut fetch_none);
        assert_eq!(poll_none.acb_state(), None);
        let got_other = detect(&mut list, &mut poll_none);
        assert_eq!(got_other, Playback::idle());
        assert_eq!(none_calls, 1);
    }

    #[test]
    fn json_text_and_pct_decode_work() {
        assert_eq!(json_text(br#"Caf\u00e9 \"A\""#), "Café \"A\"");
        assert_eq!(pct_decode("Hello+World%21%20%C3%A9"), "Hello World! é");
        assert_eq!(pct_decode("100%ZZ%2"), "100%ZZ%2");
    }
}
