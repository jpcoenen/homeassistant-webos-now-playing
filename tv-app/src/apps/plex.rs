//! Plex (`cdp-30`) detector.
//!
//! Reads the newest `/:/timeline?...` report from the Plex web app renderer's native `[heap]`
//! and looks up item metadata once per `ratingKey` in its V8 JavaScript heap pages.

use crate::apps::{json_text, pct_decode, Detector, Poll};
use crate::platform::{self, Region};
use crate::playback::{PlayState, Playback};
use memchr::memmem;
use regex::bytes::Regex as BRegex;
use std::collections::HashMap;
use std::fs::File;
use std::time::{Duration, Instant};

const APP_ID: &str = "cdp-30";
const STALE_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Report {
    key: String,
    state: String,
    time: i64,
    duration: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ItemMeta {
    pub media_type: Option<String>,
    pub title: Option<String>,
    pub series: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub year: Option<i64>,
}

impl ItemMeta {
    pub(super) fn apply_to(&self, pb: &mut Playback) {
        pb.title = self.title.clone();
        pb.media_type = self.media_type.clone();
        pb.year = self.year;
        if self.media_type.as_deref() == Some("episode") {
            pb.series = self.series.clone();
            pb.season = self.season;
            pb.episode = self.episode;
        }
    }
}

/// Extracts Plex JSON `Metadata` fields for a `ratingKey` from raw process memory pages.
/// Shared by the official Plex web app and PlxNative.
pub(super) struct MetaExtractor {
    fields: Vec<(&'static str, BRegex)>,
}

impl MetaExtractor {
    pub(super) fn new() -> Self {
        let fields = ["type", "title", "grandparentTitle", "parentIndex", "index", "year"]
            .into_iter()
            .map(|k| (k, BRegex::new(&format!(r#"(?-u)"{}":(?:"((?:[^"\\\x00]|\\.){{1,200}})"|(\d+))"#, k)).unwrap()))
            .collect();
        Self { fields }
    }

    pub(super) fn extract(&self, seg: &[u8]) -> Option<ItemMeta> {
        let mut info = ItemMeta::default();
        for (k, re) in &self.fields {
            let Some(c) = re.captures(seg) else { continue };
            match (*k, c.get(1), c.get(2)) {
                ("type", Some(s), _) => info.media_type = Some(json_text(s.as_bytes())),
                ("title", Some(s), _) => info.title = Some(json_text(s.as_bytes())),
                ("grandparentTitle", Some(s), _) => info.series = Some(json_text(s.as_bytes())),
                ("parentIndex", s, n) => info.season = parse_int_field(s.map(|m| m.as_bytes()), n.map(|m| m.as_bytes())),
                ("index", s, n) => info.episode = parse_int_field(s.map(|m| m.as_bytes()), n.map(|m| m.as_bytes())),
                ("year", s, n) => info.year = parse_int_field(s.map(|m| m.as_bytes()), n.map(|m| m.as_bytes())),
                _ => {}
            }
        }
        let ok_type = matches!(info.media_type.as_deref(), Some("episode" | "movie" | "clip" | "track"));
        (ok_type && info.title.is_some()).then_some(info)
    }

    pub(super) fn extract_from_page(&self, data: &[u8], key: &str) -> Option<ItemMeta> {
        let needle = format!("\"ratingKey\":\"{}\"", key);
        let finder = memmem::Finder::new(needle.as_bytes());
        let any_key = memmem::Finder::new(b"\"ratingKey\":");
        for i in finder.find_iter(data) {
            let after = i + needle.len();
            let nxt = any_key.find(&data[after..]).map(|j| after + j).unwrap_or(data.len());
            let fwd_cap = &data[i..nxt.min(i + 3000)];
            // Stop at the enclosing JSON object's closing `}` so reversed-order objects
            // (`{"type":"movie","title":"A","ratingKey":"1"},{"type":"movie","title":"B","ratingKey":"2"}`)
            // cannot cross into the next object's fields.
            let fwd = &fwd_cap[..object_end(fwd_cap)];
            if let Some(m) = self.extract(fwd) {
                return Some(m);
            }
            // Only scan backward when the item's own `"type":` wasn't already found forward
            // (prevents a non-playable item like a season from matching a preceding movie).
            if memmem::find(fwd, b"\"type\":").is_some() {
                continue;
            }
            let prv = memmem::rfind(&data[..i], b"\"ratingKey\":").map(|j| j + 1).unwrap_or(0);
            let back_cap = &data[prv.max(i.saturating_sub(3000))..i];
            let back = &back_cap[object_start(back_cap)..];
            if let Some(m) = self.extract(back) {
                return Some(m);
            }
        }
        None
    }
}

/// Byte offset of the first unmatched `}` in `seg` (respecting nested `{}` and quoted strings).
fn object_end(seg: &[u8]) -> usize {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (idx, &b) in seg.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                if depth == 0 {
                    return idx;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    seg.len()
}

/// Byte offset of the enclosing `{` when scanning backward before `"ratingKey":`.
fn object_start(seg: &[u8]) -> usize {
    let mut depth = 0usize;
    for (idx, &b) in seg.iter().enumerate().rev() {
        match b {
            b'}' => depth += 1,
            b'{' => {
                if depth == 0 {
                    return idx;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    0
}

pub(crate) struct Plex {
    pid: Option<u32>,
    last: Option<Report>,
    seen: Option<Instant>,
    meta: HashMap<String, ItemMeta>,
    tl: BRegex,
    extractor: MetaExtractor,
}

impl Plex {
    pub(crate) fn new() -> Self {
        Self {
            pid: None,
            last: None,
            seen: None,
            meta: HashMap::new(),
            tl: BRegex::new(r#"(?-u)/:/timeline\?[^\x00\s"]{0,700}"#).unwrap(),
            extractor: MetaExtractor::new(),
        }
    }

    fn find_pid(&mut self) -> Option<u32> {
        if let Some(p) = self.pid.filter(|p| {
            let c = platform::cmdline(*p);
            c.contains("WebAppMgr") && c.contains("--type=renderer")
        }) {
            return Some(p);
        }
        let mut best: Option<(u32, usize)> = None;
        for p in platform::pids() {
            let c = platform::cmdline(p);
            if !(c.contains("WebAppMgr") && c.contains("--type=renderer")) {
                continue;
            }
            let h = platform::read_named(p, "[heap]").unwrap_or_default();
            let n = score_renderer_heap(&h);
            if n > 0 && best.is_none_or(|b| n > b.1) {
                best = Some((p, n));
            }
        }
        self.pid = best.map(|b| b.0);
        self.last = None;
        self.seen = None;
        self.meta.clear();
        self.pid
    }

    /// Metadata for one `ratingKey` from the JavaScript heap pages (plain search, newest pages first).
    fn lookup(&self, pid: u32, key: &str) -> Option<ItemMeta> {
        let f = File::open(format!("/proc/{}/mem", pid)).ok()?;
        let mut pages: Vec<Region> = platform::maps(pid)
            .into_iter()
            .filter(|r| r.perms.starts_with("rw") && r.name.is_empty() && matches!(r.end - r.start, 524288 | 2064384))
            .collect();
        pages.sort_by(|a, b| b.start.cmp(&a.start));
        for p in pages {
            let Some(d) = platform::read_mem(&f, p.start, p.end) else { continue };
            if let Some(m) = self.extractor.extract_from_page(&d, key) {
                return Some(m);
            }
        }
        None
    }

    fn parse_reports(&self, heap: &[u8]) -> Vec<Report> {
        self.tl
            .find_iter(heap)
            .map(|m| {
                let u = String::from_utf8_lossy(m.as_bytes()).into_owned();
                let q: HashMap<&str, &str> = u
                    .split_once('?')
                    .map(|x| x.1)
                    .unwrap_or("")
                    .split('&')
                    .filter_map(|kv| kv.split_once('='))
                    .collect();
                Report {
                    key: q.get("ratingKey").map(|s| pct_decode(s)).unwrap_or_default(),
                    state: q.get("state").map(|s| pct_decode(s)).unwrap_or_default(),
                    time: q.get("time").and_then(|s| s.parse().ok()).unwrap_or(0),
                    duration: q.get("duration").and_then(|s| s.parse().ok()).unwrap_or(0),
                }
            })
            .filter(|r| !r.key.is_empty())
            .collect()
    }

    fn update_timeline(&mut self, mut reps: Vec<Report>, now: Instant) -> Option<Report> {
        if !reps.is_empty() {
            if let Some(last) = &self.last {
                let switching = reps.iter().any(|r| r.key != last.key) && reps.iter().any(|r| r.key == last.key);
                if switching {
                    reps.retain(|r| r.key != last.key); // prefer the new item
                }
            }
            self.last = reps.into_iter().max_by_key(|r| r.time);
            self.seen = Some(now);
        }
        match (&self.last, self.seen) {
            (Some(l), Some(seen)) if now.saturating_duration_since(seen) < STALE_AFTER && l.state != "stopped" => {
                Some(l.clone())
            }
            _ => None,
        }
    }
}

fn score_renderer_heap(heap: &[u8]) -> usize {
    memmem::find_iter(heap, b"app.plex.tv").count() + 10 * memmem::find_iter(heap, b"/:/timeline?").count()
}

fn parse_int_field(quoted: Option<&[u8]>, unquoted: Option<&[u8]>) -> Option<i64> {
    if let Some(n) = unquoted {
        std::str::from_utf8(n).ok()?.parse::<i64>().ok()
    } else if let Some(s) = quoted {
        json_text(s).parse::<i64>().ok()
    } else {
        None
    }
}

fn build_playback(report: &Report, meta: Option<&ItemMeta>) -> Playback {
    let state = match report.state.as_str() {
        "playing" | "buffering" => PlayState::Playing,
        "paused" => PlayState::Paused,
        _ => return Playback::idle(),
    };
    let mut pb = Playback {
        state,
        content_id: Some(report.key.clone()),
        position: Some(report.time.max(0) / 1000),
        duration: (report.duration > 0).then_some(report.duration / 1000),
        live: Some(false),
        ..Playback::default()
    };
    if let Some(m) = meta {
        m.apply_to(&mut pb);
    }
    pb
}

impl Detector for Plex {
    fn matches(&self, app_id: &str) -> bool {
        app_id == APP_ID
    }

    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
        let pid = self.find_pid()?;
        let heap = platform::read_named(pid, "[heap]").unwrap_or_default();
        let reps = self.parse_reports(&heap);
        let Some(last) = self.update_timeline(reps, poll.now()) else {
            return Some(Playback::idle());
        };
        if !self.meta.contains_key(&last.key) {
            if let Some(m) = self.lookup(pid, &last.key) {
                self.meta.insert(last.key.clone(), m);
            }
        }
        Some(build_playback(&last, self.meta.get(&last.key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn matches_only_plex_app_id() {
        let plex = Plex::new();
        assert!(plex.matches("cdp-30"));
        assert!(!plex.matches("youtube.leanback.v4"));
    }

    #[test]
    fn parses_timeline_reports_and_skips_missing_key() {
        let plex = Plex::new();
        let heap = b"\
            /:/timeline?state=playing&time=1000\0\
            /:/timeline?ratingKey=12345&state=buffering&time=15000&duration=3600000\0\
            /:/timeline?ratingKey=12345&state=playing&time=45000&duration=3600000\0";
        let reps = plex.parse_reports(heap);
        assert_eq!(reps.len(), 2);
        assert_eq!(reps[0].key, "12345");
        assert_eq!(reps[0].state, "buffering");
        assert_eq!(reps[1].time, 45000);
    }

    #[test]
    fn update_timeline_handles_switching_stale_and_stopped() {
        let mut plex = Plex::new();
        let t0 = Instant::now();

        let r_old = Report { key: "100".into(), state: "playing".into(), time: 90_000, duration: 120_000 };
        let r_new = Report { key: "200".into(), state: "playing".into(), time: 5_000, duration: 180_000 };

        assert_eq!(plex.update_timeline(vec![r_old.clone()], t0), Some(r_old.clone()));
        // Both old (higher time) and new present: prefer the new item.
        assert_eq!(
            plex.update_timeline(vec![r_old.clone(), r_new.clone()], t0 + Duration::from_secs(2)),
            Some(r_new.clone())
        );
        // No new reports for 29 s: still fresh.
        assert_eq!(plex.update_timeline(vec![], t0 + Duration::from_secs(31)), Some(r_new));
        // At 30 s elapsed since last report: stale.
        assert_eq!(plex.update_timeline(vec![], t0 + Duration::from_secs(32)), None);
        // Stopped report immediately becomes idle.
        let r_stop = Report { key: "200".into(), state: "stopped".into(), time: 10_000, duration: 180_000 };
        assert_eq!(plex.update_timeline(vec![r_stop], t0 + Duration::from_secs(33)), None);
    }

    #[test]
    fn extract_from_page_respects_rating_key_boundaries_and_escapes() {
        let plex = Plex::new();
        let page = br#"
            {"ratingKey":"111","type":"movie","title":"Other Movie","year":2001}
            {"ratingKey":"222","type":"episode","title":"Caf\u00e9 \"Alpha\"","grandparentTitle":"Show Name","parentIndex":2,"index":"7","year":2024}
            {"ratingKey":"333","type":"movie","title":"Next Movie","year":2025}
        "#;
        let ep = plex.extractor.extract_from_page(page, "222").unwrap();
        assert_eq!(
            ep,
            ItemMeta {
                media_type: Some("episode".into()),
                title: Some("Café \"Alpha\"".into()),
                series: Some("Show Name".into()),
                season: Some(2),
                episode: Some(7),
                year: Some(2024),
            }
        );

        // Metadata appearing before ratingKey is also found via backward scan.
        let reversed = br#"{"type":"movie","title":"Reversed","year":2020,"ratingKey":"444"}"#;
        let mov = plex.extractor.extract_from_page(reversed, "444").unwrap();
        assert_eq!(mov.title.as_deref(), Some("Reversed"));
        assert_eq!(mov.year, Some(2020));

        // Adjacent item's metadata must not bleed in either direction.
        let bleed_fwd = br#"{"ratingKey":"555","type":"season","title":"Season 1"}{"ratingKey":"666","type":"episode","title":"Ep"}"#;
        assert_eq!(plex.extractor.extract_from_page(bleed_fwd, "555"), None);

        let bleed_back = br#"{"ratingKey":"111","type":"movie","title":"Prior Movie"}{"ratingKey":"555","type":"season","title":"Season 1"}"#;
        assert_eq!(plex.extractor.extract_from_page(bleed_back, "555"), None);

        // Adjacent reversed objects must not bleed forward into the next object.
        let adj_reversed = br#"{"type":"movie","title":"Movie A","ratingKey":"1"},{"type":"movie","title":"Movie B","ratingKey":"2"}"#;
        assert_eq!(plex.extractor.extract_from_page(adj_reversed, "1").unwrap().title.as_deref(), Some("Movie A"));
        assert_eq!(plex.extractor.extract_from_page(adj_reversed, "2").unwrap().title.as_deref(), Some("Movie B"));
    }

    #[test]
    fn build_playback_maps_buffering_episode_and_movie_snapshots() {
        let rep = Report { key: "222".into(), state: "buffering".into(), time: 65_400, duration: 2_700_000 };
        let ep = ItemMeta {
            media_type: Some("episode".into()),
            title: Some("Pilot".into()),
            series: Some("Severance".into()),
            season: Some(1),
            episode: Some(1),
            year: Some(2022),
        };
        let pb = build_playback(&rep, Some(&ep));
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_ID), Some("Plex"))),
            json!({
                "app_id": "cdp-30",
                "app": "Plex",
                "state": "playing",
                "content_id": "222",
                "position": 65,
                "duration": 2700,
                "title": "Pilot",
                "media_type": "episode",
                "year": 2022,
                "series": "Severance",
                "season": 1,
                "episode": 1,
                "live": false,
            })
        );

        // Movie omits episode fields and zero duration.
        let rep_movie = Report { key: "333".into(), state: "paused".into(), time: 12_000, duration: 0 };
        let mov = ItemMeta {
            media_type: Some("movie".into()),
            title: Some("Dune".into()),
            series: Some("Ignored".into()),
            season: Some(9),
            episode: Some(9),
            year: Some(2021),
        };
        let pb_movie = build_playback(&rep_movie, Some(&mov));
        assert_eq!(pb_movie.state, PlayState::Paused);
        assert_eq!(pb_movie.duration, None);
        assert_eq!(pb_movie.series, None);
        assert_eq!(pb_movie.season, None);
        assert_eq!(pb_movie.episode, None);
    }

    #[test]
    fn score_renderer_heap_weights_timeline_higher() {
        assert_eq!(score_renderer_heap(b"app.plex.tv"), 1);
        assert_eq!(score_renderer_heap(b"app.plex.tv /:/timeline?foo=1"), 11);
        assert_eq!(score_renderer_heap(b"unrelated renderer"), 0);
    }
}
