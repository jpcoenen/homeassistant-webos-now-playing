//! YouTube (`youtube.leanback.v4` / Cobalt) detector.
//!
//! Reads the active watch URL and playback stats from Cobalt's native `[heap]`, uses LG's
//! video decoder driver for exact seek-accurate position when available, and looks up
//! public video metadata (title, channel, duration) over HTTPS without account tokens.

use crate::apps::{pct_decode, Detector, Poll};
use crate::http;
use crate::platform;
use crate::playback::{PlayState, Playback};
use regex::bytes::Regex as BRegex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const APP_ID: &str = "youtube.leanback.v4";
const VID_GRACE: Duration = Duration::from_secs(10);
const SEARCH_EVERY: Duration = Duration::from_secs(10);
const SEARCH_MAX: u64 = 256 << 20;
const REGION_MAX: u64 = 32 << 20;
const LENGTH_RETRY: Duration = Duration::from_secs(60);

struct PosTrack {
    vid: String,
    rt: f64,  // newest report's session time, to spot fresh reports
    pos: f64, // estimated media position (s)
    len: Option<f64>,
    tick: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PlayerDetails {
    duration: Option<f64>,
    is_live: bool,
}

pub(crate) struct YouTube {
    watch_re: BRegex,
    stats_re: BRegex,
    meta_cache: HashMap<String, (Option<String>, Option<String>)>,
    /// Fallback position: YouTube's own playback reports (`api/stats/watchtime|playback|qoe`) carry
    /// the media time (`cmt`) and length (`len`) every 10-40 s; in between we count forward while
    /// the TV reports playing. Used only when the decoder gives no timestamp.
    pos: Option<PosTrack>,
    /// Video length & live flag per id from YouTube's player API (when playback reports don't give length).
    details: HashMap<String, (Option<PlayerDetails>, Instant)>,
    /// Last video id actually observed in the heap, to ride out a brief rewrite cycle.
    last_vid: Option<(String, Instant)>,
    /// Where the watch URL is when it isn't in `[heap]`, and when all memory was last searched.
    region: Option<(u64, u64)>,
    searched: Option<Instant>,
}

impl YouTube {
    pub(crate) fn new() -> Self {
        Self {
            watch_re: BRegex::new(r"(?-u)(start_time=\d+)?#/watch\?v=([A-Za-z0-9_-]{11})").unwrap(),
            stats_re: BRegex::new(r#"(?-u)api/stats/(?:watchtime|playback|qoe)\?[^\x00\s"]{0,1500}"#).unwrap(),
            meta_cache: HashMap::new(),
            pos: None,
            details: HashMap::new(),
            last_vid: None,
            region: None,
            searched: None,
        }
    }

    /// The memory with the watch URL. Some TVs' Cobalt keeps it outside `[heap]`, in anonymous
    /// memory: while something plays, look there too, but only search all of it now and then.
    fn page_memory(&mut self, pid: u32, active: bool, now: Instant) -> Option<Vec<u8>> {
        let heap = platform::read_named(pid, "[heap]").unwrap_or_default();
        if !active || self.watch_re.is_match(&heap) {
            platform::diag("youtube", if heap.is_empty() { "no heap" } else if active { "heap" } else { "not playing" });
            return Some(heap);
        }
        let f = std::fs::File::open(format!("/proc/{}/mem", pid)).ok()?;
        if let Some((a, b)) = self.region {
            if let Some(d) = platform::read_mem(&f, a, b).filter(|d| self.watch_re.is_match(d)) {
                platform::diag("youtube", "anon");
                return Some(d);
            }
            self.region = None;
        }
        if self.searched.is_some_and(|t| now.saturating_duration_since(t) < SEARCH_EVERY) {
            platform::diag("youtube", "no url");
            return Some(heap);
        }
        self.searched = Some(now);
        let mut left = SEARCH_MAX;
        for r in platform::maps(pid) {
            let size = r.end.saturating_sub(r.start);
            let anon = r.name.is_empty() || r.name.starts_with("[anon");
            if !anon || !r.perms.starts_with("rw") || size > REGION_MAX || size > left {
                continue;
            }
            left -= size;
            if let Some(d) = platform::read_mem(&f, r.start, r.end).filter(|d| self.watch_re.is_match(d)) {
                self.region = Some((r.start, r.end));
                platform::diag("youtube", "anon");
                return Some(d);
            }
        }
        platform::diag("youtube", "no url");
        Some(heap)
    }

    fn find_video(&self, heap: &[u8]) -> Option<String> {
        let mut located = None;
        let mut any = None;
        for c in self.watch_re.captures_iter(heap) {
            let v = String::from_utf8_lossy(&c[2]).into_owned();
            if c.get(1).is_some() {
                located = Some(v.clone()); // the live page address
            }
            any = Some(v);
        }
        located.or(any)
    }

    /// Resolve the active video id, riding out a brief rewrite while playing without extending the deadline.
    fn resolve_video(&mut self, found: Option<String>, state: Option<PlayState>, now: Instant) -> Option<String> {
        if let Some(v) = found {
            self.last_vid = Some((v.clone(), now));
            return Some(v);
        }
        match &self.last_vid {
            Some((v, at)) if state == Some(PlayState::Playing) && now.saturating_duration_since(*at) < VID_GRACE => {
                Some(v.clone())
            }
            _ => None,
        }
    }

    /// Newest `(rt, cmt)` sample and the length from YouTube's playback reports for one video.
    fn parse_samples(&self, heap: &[u8], vid: &str) -> (Option<(f64, f64)>, Option<f64>) {
        let mut best: Option<(f64, f64)> = None;
        let mut len = None;
        let mut take = |rt: f64, cmt: f64| {
            if rt.is_finite() && cmt.is_finite() && cmt >= 0.0 && best.is_none_or(|b| rt > b.0) {
                best = Some((rt, cmt));
            }
        };
        for m in self.stats_re.find_iter(heap) {
            let u = pct_decode(&String::from_utf8_lossy(m.as_bytes()));
            let q: HashMap<&str, &str> = u
                .split_once('?')
                .map(|x| x.1)
                .unwrap_or("")
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .collect();
            if q.get("docid") != Some(&vid) {
                continue;
            }
            if let Some(l) = q.get("len").and_then(|s| s.parse::<f64>().ok()).filter(|l| l.is_finite() && *l > 0.0) {
                len = Some(l);
            }
            let cmt = q.get("cmt").copied().unwrap_or("");
            if u.contains("/qoe?") {
                for pair in cmt.split(',') {
                    // qoe: "rt:cmt,rt:cmt,..."
                    if let Some((r, c)) = pair.split_once(':') {
                        if let (Ok(r), Ok(c)) = (r.parse(), c.parse()) {
                            take(r, c);
                        }
                    }
                }
            } else if let (Some(r), Ok(c)) = (q.get("rt").and_then(|s| s.parse().ok()), cmt.parse()) {
                take(r, c);
            }
        }
        (best, len)
    }

    fn track_position(&mut self, heap: &[u8], vid: &str, playing: bool, now: Instant) -> (Option<f64>, Option<f64>) {
        let (sample, len) = self.parse_samples(heap, vid);
        let t = match self.pos.take() {
            Some(mut t) if t.vid == vid => {
                if playing {
                    t.pos += now.saturating_duration_since(t.tick).as_secs_f64();
                }
                t.tick = now;
                if let Some((rt, cmt)) = sample.filter(|s| s.0 > t.rt) {
                    t.rt = rt;
                    t.pos = cmt; // fresh report from YouTube: resync
                }
                t.len = len.or(t.len);
                Some(t)
            }
            _ => sample.map(|(rt, cmt)| PosTrack { vid: vid.to_string(), rt, pos: cmt, len, tick: now }),
        };
        let out = t.as_ref().map(|t| (Some(t.len.map_or(t.pos, |l| t.pos.min(l))), t.len)).unwrap_or((None, len));
        self.pos = t;
        out
    }

    fn cached_details_with<F>(&mut self, vid: &str, now: Instant, fetch: F) -> Option<PlayerDetails>
    where
        F: FnOnce(&str) -> Option<PlayerDetails>,
    {
        if let Some((det, at)) = self.details.get(vid) {
            if det.is_some() || now.saturating_duration_since(*at) < LENGTH_RETRY {
                return *det;
            }
        }
        let det = fetch(vid);
        self.details.insert(vid.to_string(), (det, now));
        det
    }

    /// Length & live flag from YouTube's public player API (no account), cached; retried after 60 s.
    fn player_details(&mut self, vid: &str, now: Instant) -> Option<PlayerDetails> {
        self.cached_details_with(vid, now, fetch_player_details)
    }

    fn cached_meta_with<F>(&mut self, vid: &str, fetch: F) -> (Option<String>, Option<String>)
    where
        F: FnOnce(&str) -> Option<(Option<String>, Option<String>)>,
    {
        if let Some(m) = self.meta_cache.get(vid) {
            return m.clone();
        }
        match fetch(vid) {
            Some(m) => {
                self.meta_cache.insert(vid.to_string(), m.clone());
                m
            }
            None => (None, None), // retried next cycle
        }
    }

    fn meta(&mut self, vid: &str) -> (Option<String>, Option<String>) {
        self.cached_meta_with(vid, fetch_oembed)
    }
}

fn parse_player_details(v: &Value) -> Option<PlayerDetails> {
    let vd = v.get("videoDetails")?;
    if !vd.is_object() {
        return None;
    }
    let is_live = vd["isLive"].as_bool() == Some(true);
    let duration = (!is_live)
        .then(|| vd["lengthSeconds"].as_str().and_then(|s| s.parse::<f64>().ok()))
        .flatten()
        .filter(|l| l.is_finite() && *l > 0.0);
    Some(PlayerDetails { duration, is_live })
}

fn fetch_player_details(vid: &str) -> Option<PlayerDetails> {
    let body = json!({
        "videoId": vid,
        "context": {"client": {"clientName": "WEB", "clientVersion": "2.20250101.00.00", "hl": "en"}}
    })
    .to_string();
    http::request("POST", "https://www.youtube.com/youtubei/v1/player?prettyPrint=false", Some(body.as_bytes()))
        .ok()
        .filter(|(s, _)| *s == 200)
        .and_then(|(_, b)| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| parse_player_details(&v))
}

fn fetch_oembed(vid: &str) -> Option<(Option<String>, Option<String>)> {
    let url = format!(
        "https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{}",
        vid
    );
    let o = http::get_json(&url)?;
    Some((o["title"].as_str().map(String::from), o["author_name"].as_str().map(String::from)))
}

fn select_position(decoded: Option<f64>, estimate: Option<f64>, len: Option<f64>) -> Option<i64> {
    // Exact position from the video decoder; ignore it if it can't belong to this video.
    let valid_decoded = decoded.filter(|t| t.is_finite() && *t >= 0.0 && len.is_none_or(|l| *t <= l + 5.0));
    let valid_estimate = estimate.filter(|t| t.is_finite() && *t >= 0.0);
    valid_decoded.or(valid_estimate).map(|p| p as i64)
}

fn build_playback(
    vid: String,
    state: Option<PlayState>,
    title: Option<String>,
    channel: Option<String>,
    position: Option<i64>,
    len: Option<f64>,
    live: Option<bool>,
) -> Playback {
    let picture = format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", vid);
    let is_live = live == Some(true);
    Playback {
        state: state.unwrap_or(PlayState::Idle),
        title,
        channel,
        picture: Some(picture),
        content_id: Some(vid),
        position: (!is_live).then_some(position).flatten(),
        duration: (!is_live)
            .then(|| len.filter(|l| l.is_finite() && *l > 0.0).map(|l| l.round() as i64))
            .flatten(),
        live,
        ..Playback::default()
    }
}

fn missing_video_fallback(state: Option<PlayState>) -> Option<Playback> {
    if state.is_some() {
        // Watch URL missing while TV still reports active playback: let another matching
        // detector or the ACB fallback report playing/paused without stale metadata.
        None
    } else {
        Some(Playback::idle()) // browsing, not on a watch page
    }
}

/// The app's main process, by name or by running from the YouTube app's own folder.
fn is_cobalt(pid: u32) -> bool {
    platform::comm(pid).as_deref() == Some("cobalt")
        || platform::exe_path(pid).is_some_and(|e| e.contains("/youtube.leanback.v4/") && e.contains("cobalt"))
}

impl Detector for YouTube {
    fn matches(&self, app_id: &str) -> bool {
        app_id == APP_ID
    }

    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
        let Some(pid) = platform::pids().find(|p| is_cobalt(*p)) else {
            platform::diag("youtube", "no process");
            return None;
        };
        let now = poll.now();
        let state = poll.acb_state();
        let heap = self.page_memory(pid, state.is_some(), now)?;
        let found = self.find_video(&heap);
        let Some(vid) = self.resolve_video(found, state, now) else {
            return missing_video_fallback(state);
        };

        let (title, channel) = self.meta(&vid);
        let (estimate, stats_len) = self.track_position(&heap, &vid, state == Some(PlayState::Playing), now);
        let (len, live) = if let Some(l) = stats_len {
            (Some(l), Some(false))
        } else if let Some(d) = self.player_details(&vid, now) {
            (d.duration, Some(d.is_live))
        } else {
            (None, None)
        };
        let position = if live == Some(true) {
            None
        } else {
            select_position(platform::decoder_time(), estimate, len)
        };
        Some(build_playback(vid, state, title, channel, position, len, live))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_youtube_app_id() {
        let yt = YouTube::new();
        assert!(yt.matches("youtube.leanback.v4"));
        assert!(!yt.matches("cdp-30"));
    }

    #[test]
    fn find_video_prefers_start_time_and_latest_match() {
        let yt = YouTube::new();
        let heap = b"foo#/watch?v=11111111111 bar start_time=123#/watch?v=22222222222 baz#/watch?v=33333333333";
        assert_eq!(yt.find_video(heap).as_deref(), Some("22222222222"));

        let no_start = b"foo#/watch?v=11111111111 baz#/watch?v=33333333333";
        assert_eq!(yt.find_video(no_start).as_deref(), Some("33333333333"));

        assert_eq!(yt.find_video(b"just browsing home feed"), None);
    }

    #[test]
    fn resolve_video_grace_period_expires_without_sliding() {
        let mut yt = YouTube::new();
        let t0 = Instant::now();
        assert_eq!(
            yt.resolve_video(Some("dQw4w9WgXcQ".into()), Some(PlayState::Playing), t0).as_deref(),
            Some("dQw4w9WgXcQ")
        );
        // Missing after 5 s while playing: still bridged.
        assert_eq!(
            yt.resolve_video(None, Some(PlayState::Playing), t0 + Duration::from_secs(5)).as_deref(),
            Some("dQw4w9WgXcQ")
        );
        // Missing after 9 s while playing: still bridged, deadline was NOT reset at +5 s.
        assert_eq!(
            yt.resolve_video(None, Some(PlayState::Playing), t0 + Duration::from_secs(9)).as_deref(),
            Some("dQw4w9WgXcQ")
        );
        // Missing at 10 s: expired!
        assert_eq!(yt.resolve_video(None, Some(PlayState::Playing), t0 + Duration::from_secs(10)), None);
        // Missing while paused: never bridged.
        assert_eq!(
            yt.resolve_video(Some("aaaaaaaaaaa".into()), Some(PlayState::Paused), t0).as_deref(),
            Some("aaaaaaaaaaa")
        );
        assert_eq!(yt.resolve_video(None, Some(PlayState::Paused), t0 + Duration::from_secs(1)), None);

        // After expiry, active ACB playback falls back (None) instead of forcing idle.
        assert_eq!(missing_video_fallback(Some(PlayState::Playing)), None);
        assert_eq!(missing_video_fallback(Some(PlayState::Paused)), None);
        assert_eq!(missing_video_fallback(None), Some(Playback::idle()));
    }

    #[test]
    fn parse_samples_handles_watchtime_and_qoe() {
        let yt = YouTube::new();
        let heap = b"\
            api/stats/watchtime?docid=other123456&rt=999&cmt=500&len=600\0\
            api/stats/playback?docid=vid12345678&rt=10.0&cmt=25.5&len=300.4\0\
            api/stats/qoe?docid=vid12345678&cmt=12.0%3A27.5%2C20.5%3A40.25\0";
        let (sample, len) = yt.parse_samples(heap, "vid12345678");
        assert_eq!(sample, Some((20.5, 40.25)));
        assert_eq!(len, Some(300.4));
    }

    #[test]
    fn track_position_advances_pauses_seeks_clamps_and_resets_on_new_video() {
        let mut yt = YouTube::new();
        let t0 = Instant::now();
        let h1 = b"api/stats/watchtime?docid=vid12345678&rt=10&cmt=50&len=60";

        let (p0, l0) = yt.track_position(h1, "vid12345678", true, t0);
        assert_eq!(p0, Some(50.0));
        assert_eq!(l0, Some(60.0));

        // Playing 4 s with no newer report: advances to 54 s.
        let (p1, _) = yt.track_position(h1, "vid12345678", true, t0 + Duration::from_secs(4));
        assert_eq!(p1, Some(54.0));

        // Paused for 5 s: stays at 54 s.
        let (p2, _) = yt.track_position(h1, "vid12345678", false, t0 + Duration::from_secs(9));
        assert_eq!(p2, Some(54.0));

        // Backward seek reported with newer rt=20: resyncs to 15 s.
        let h_seek = b"api/stats/watchtime?docid=vid12345678&rt=20&cmt=15&len=60";
        let (p3, _) = yt.track_position(h_seek, "vid12345678", true, t0 + Duration::from_secs(11));
        assert_eq!(p3, Some(15.0));

        // Clamped to video length when playing past end.
        let (p4, _) = yt.track_position(h_seek, "vid12345678", true, t0 + Duration::from_secs(100));
        assert_eq!(p4, Some(60.0));

        // Switching to a different video without samples clears prior tracker.
        let (p5, l5) = yt.track_position(h_seek, "new12345678", true, t0 + Duration::from_secs(101));
        assert_eq!((p5, l5), (None, None));
    }

    #[test]
    fn select_position_filters_implausible_decoder_time() {
        assert_eq!(select_position(Some(42.9), Some(40.0), Some(120.0)), Some(42));
        // Decoder timestamp belongs to a longer previous video (> len + 5 s): fall back to estimate.
        assert_eq!(select_position(Some(200.0), Some(12.3), Some(120.0)), Some(12));
        // Within 5 s tolerance is still accepted.
        assert_eq!(select_position(Some(124.0), Some(12.3), Some(120.0)), Some(124));
    }

    #[test]
    fn caches_metadata_and_length_with_retry_on_failure() {
        let mut yt = YouTube::new();
        let t0 = Instant::now();

        let mut meta_calls = 0;
        assert_eq!(yt.cached_meta_with("v1", |_| { meta_calls += 1; None }), (None, None));
        assert_eq!(
            yt.cached_meta_with("v1", |_| { meta_calls += 1; Some((Some("T".into()), Some("C".into()))) }),
            (Some("T".into()), Some("C".into()))
        );
        assert_eq!(yt.cached_meta_with("v1", |_| { meta_calls += 1; None }), (Some("T".into()), Some("C".into())));
        assert_eq!(meta_calls, 2);

        let mut det_calls = 0;
        assert_eq!(yt.cached_details_with("v1", t0, |_| { det_calls += 1; None }), None);
        // Within 60 s: cached failure, not retried yet.
        let vod = PlayerDetails { duration: Some(99.0), is_live: false };
        assert_eq!(
            yt.cached_details_with("v1", t0 + Duration::from_secs(30), |_| { det_calls += 1; Some(vod) }),
            None
        );
        assert_eq!(det_calls, 1);
        // After 60 s: retried and cached on success.
        assert_eq!(
            yt.cached_details_with("v1", t0 + Duration::from_secs(60), |_| { det_calls += 1; Some(vod) }),
            Some(vod)
        );
        assert_eq!(
            yt.cached_details_with("v1", t0 + Duration::from_secs(600), |_| {
                det_calls += 1;
                Some(PlayerDetails { duration: Some(1.0), is_live: false })
            }),
            Some(vod)
        );
        assert_eq!(det_calls, 2);
    }

    #[test]
    fn parses_player_details_and_builds_vod_and_live_snapshots() {
        let vod_det = parse_player_details(&json!({"videoDetails": {"lengthSeconds": "213", "isLive": false}})).unwrap();
        assert_eq!(vod_det, PlayerDetails { duration: Some(213.0), is_live: false });

        let live_det = parse_player_details(&json!({"videoDetails": {"lengthSeconds": "0", "isLive": true}})).unwrap();
        assert_eq!(live_det, PlayerDetails { duration: None, is_live: true });

        let pb = build_playback(
            "dQw4w9WgXcQ".into(),
            Some(PlayState::Playing),
            Some("Never Gonna Give You Up".into()),
            Some("Rick Astley".into()),
            Some(42),
            Some(212.6),
            Some(false),
        );
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_ID), Some("YouTube"))),
            json!({
                "app_id": "youtube.leanback.v4",
                "app": "YouTube",
                "state": "playing",
                "title": "Never Gonna Give You Up",
                "channel": "Rick Astley",
                "picture": "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
                "content_id": "dQw4w9WgXcQ",
                "position": 42,
                "duration": 213,
                "live": false,
            })
        );

        let live_pb = build_playback(
            "jfKfPfyJRdk".into(),
            Some(PlayState::Playing),
            Some("lofi hip hop radio".into()),
            Some("Lofi Girl".into()),
            Some(999),
            Some(0.0),
            Some(true),
        );
        assert_eq!(
            Value::Object(live_pb.to_snapshot(Some(APP_ID), Some("YouTube"))),
            json!({
                "app_id": "youtube.leanback.v4",
                "app": "YouTube",
                "state": "playing",
                "title": "lofi hip hop radio",
                "channel": "Lofi Girl",
                "picture": "https://i.ytimg.com/vi/jfKfPfyJRdk/hqdefault.jpg",
                "content_id": "jfKfPfyJRdk",
                "live": true,
            })
        );
    }
}
