//! Nebula (`tv.nebula.webos`) detector.
//!
//! Identifies the active video episode from `video_episodes/video_episode:<uuid>/(progress|manifest.m3u8)`
//! requests in the Nebula renderer's V8 JavaScript heap pages, looks up whitelisted metadata
//! (title, channel, thumbnail, duration, optional season/episode badge) once per episode, and
//! reads play/pause from ACB and seek-accurate position from LG's video decoder driver.

use crate::apps::{json_text, Detector, Poll};
use crate::platform::{self, Region};
use crate::playback::{PlayState, Playback};
use memchr::memmem;
use regex::bytes::Regex as BRegex;
use std::collections::HashMap;
use std::fs::File;
use std::time::{Duration, Instant};

const APP_ID: &str = "tv.nebula.webos";
const EPISODE_PATH_PREFIX: &[u8] = b"video_episodes/video_episode:";
const META_RETRY: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VideoMeta {
    title: String,
    channel: Option<String>,
    picture: Option<String>,
    duration: Option<i64>,
    series: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
}

pub(crate) struct Nebula {
    pid: Option<u32>,
    last_id: Option<String>,
    prev_counts: HashMap<String, usize>,
    meta: HashMap<String, (Option<VideoMeta>, Instant)>,
    ep_path_re: BRegex,
    title_re: BRegex,
    channel_re: BRegex,
    duration_re: BRegex,
    thumb_re: BRegex,
    badge_re: BRegex,
    season_re: BRegex,
    episode_re: BRegex,
}

impl Nebula {
    pub(crate) fn new() -> Self {
        Self {
            pid: None,
            last_id: None,
            prev_counts: HashMap::new(),
            meta: HashMap::new(),
            ep_path_re: BRegex::new(r"(?-u)video_episodes/(video_episode:[0-9a-f-]{8,64})/(?:progress|manifest\.m3u8)").unwrap(),
            title_re: BRegex::new(r#"(?-u)"title":"((?:[^"\\\x00]|\\.){1,200})""#).unwrap(),
            channel_re: BRegex::new(r#"(?-u)"channel_title":"((?:[^"\\\x00]|\\.){1,120})""#).unwrap(),
            duration_re: BRegex::new(r#"(?-u)"duration":(\d+)"#).unwrap(),
            // Public CDN image path only (no query string or fragment).
            thumb_re: BRegex::new(r#"(?-u)"thumbnail":\{[^{}\x00]{0,300}"src":"(https://images\.nebula\.tv/[A-Za-z0-9/_.-]{1,120})""#).unwrap(),
            badge_re: BRegex::new(r#"(?-u)"badge":\{([^{}\x00]{1,400})\}"#).unwrap(),
            season_re: BRegex::new(r#"(?-u)"app_path":"[^"\x00]*/season/(\d+)""#).unwrap(),
            episode_re: BRegex::new(r#"(?-u)"label":"Episode (\d+)""#).unwrap(),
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
        self.last_id = None;
        self.prev_counts.clear();
        self.meta.clear();
        self.pid
    }

    fn count_episodes_in_page(&self, data: &[u8], counts: &mut HashMap<String, usize>) {
        if memmem::find(data, EPISODE_PATH_PREFIX).is_none() {
            return;
        }
        for c in self.ep_path_re.captures_iter(data) {
            let id = String::from_utf8_lossy(&c[1]).into_owned();
            *counts.entry(id).or_insert(0) += 1;
        }
    }

    /// Pick the active episode from per-ID hit counts.
    ///
    /// Nebula sends periodic `/progress/` pings while playing, so the currently playing episode's
    /// count grows over time. Preferring a strictly growing (or brand-new) episode switches cleanly
    /// even when an earlier video still has more residual entries in V8 memory.
    fn select_episode(&mut self, counts: HashMap<String, usize>) -> Option<String> {
        let growing = counts
            .iter()
            .filter_map(|(id, &n)| {
                let prev = self.prev_counts.get(id).copied().unwrap_or(0);
                n.checked_sub(prev).filter(|&delta| delta > 0).map(|delta| (id, delta, n))
            })
            .max_by_key(|&(_, delta, total)| (delta, total))
            .map(|(id, _, _)| id.clone());

        let selected = growing
            .or_else(|| self.last_id.as_ref().filter(|id| counts.contains_key(*id)).cloned())
            .or_else(|| counts.iter().max_by_key(|&(_, &n)| n).map(|(id, _)| id.clone()));

        self.prev_counts = counts;
        self.last_id = selected.clone();
        selected
    }

    fn extract_meta_from_page(&self, data: &[u8], episode_id: &str) -> Option<VideoMeta> {
        let needle = format!("\"id\":\"{}\"", episode_id);
        let finder = memmem::Finder::new(needle.as_bytes());
        let next_id = memmem::Finder::new(b"\"id\":\"video_episode:");
        for i in finder.find_iter(data) {
            let after = i + needle.len();
            let nxt = next_id.find(&data[after..]).map(|j| after + j).unwrap_or(data.len());
            let fwd = &data[i..nxt.min(i + 2500)];
            if memmem::find(fwd, b"\"type\":\"video_episode\"").is_none() {
                continue;
            }
            let Some(title) = self.title_re.captures(fwd).map(|c| json_text(&c[1])) else {
                continue;
            };
            let picture = self.thumb_re.captures(fwd).map(|c| json_text(&c[1]));

            // Nebula serializes object keys alphabetically, so `badge`, `channel_title`, and
            // `duration` precede `"id":` (separated by a potentially long `description`).
            let raw_back = &data[i.saturating_sub(6000)..i];
            let back_start = memmem::rfind(raw_back, b"\"type\":\"video_episode\"")
                .map(|j| j + 22)
                .unwrap_or(0);
            let back = &raw_back[back_start..];

            let channel = self.channel_re.captures(back).map(|c| json_text(&c[1]));
            let duration = self
                .duration_re
                .captures(back)
                .and_then(|c| std::str::from_utf8(&c[1]).ok()?.parse::<i64>().ok())
                .filter(|d| *d > 0);

            let (mut series, mut season, mut episode) = (None, None, None);
            if let Some(badge) = self.badge_re.captures(back).map(|c| c.get(1).unwrap().as_bytes()) {
                season = self
                    .season_re
                    .captures(badge)
                    .and_then(|c| std::str::from_utf8(&c[1]).ok()?.parse::<i64>().ok());
                episode = self
                    .episode_re
                    .captures(badge)
                    .and_then(|c| std::str::from_utf8(&c[1]).ok()?.parse::<i64>().ok());
                if season.is_some() || episode.is_some() {
                    series = self.title_re.captures(badge).map(|c| json_text(&c[1]));
                }
            }

            return Some(VideoMeta { title, channel, picture, duration, series, season, episode });
        }
        None
    }

    fn v8_pages(pid: u32) -> Vec<Region> {
        let mut pages: Vec<Region> = platform::maps(pid)
            .into_iter()
            .filter(|r| r.perms.starts_with("rw") && r.name.is_empty() && matches!(r.end - r.start, 524288 | 2064384))
            .collect();
        pages.sort_by(|a, b| b.start.cmp(&a.start));
        pages
    }

    fn scan_v8_episodes(&self, f: &File, pages: &[Region]) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for p in pages {
            let Some(d) = platform::read_mem(f, p.start, p.end) else { continue };
            self.count_episodes_in_page(&d, &mut counts);
        }
        counts
    }

    fn lookup_meta(&self, f: &File, pages: &[Region], episode_id: &str) -> Option<VideoMeta> {
        for p in pages {
            let Some(d) = platform::read_mem(f, p.start, p.end) else { continue };
            if let Some(m) = self.extract_meta_from_page(&d, episode_id) {
                return Some(m);
            }
        }
        None
    }

    fn meta_for(&mut self, f: &File, pages: &[Region], episode_id: &str, now: Instant) -> Option<VideoMeta> {
        if let Some((cached, at)) = self.meta.get(episode_id) {
            if cached.is_some() || now.saturating_duration_since(*at) < META_RETRY {
                return cached.clone();
            }
        }
        let found = self.lookup_meta(f, pages, episode_id);
        self.meta.insert(episode_id.to_string(), (found.clone(), now));
        found
    }
}

fn score_renderer_heap(heap: &[u8]) -> usize {
    memmem::find_iter(heap, b"nebula.tv").count() + memmem::find_iter(heap, b"tv.nebula.webos").count()
}

fn build_playback(episode_id: String, state: PlayState, meta: Option<&VideoMeta>, decoded: Option<f64>) -> Playback {
    let duration = meta.and_then(|m| m.duration);
    let position = decoded
        .filter(|t| t.is_finite() && *t >= 0.0 && duration.is_none_or(|d| *t <= d as f64 + 5.0))
        .map(|t| t as i64);
    let mut pb = Playback {
        state,
        content_id: Some(episode_id),
        position,
        duration,
        live: Some(false),
        ..Playback::default()
    };
    if let Some(m) = meta {
        pb.title = Some(m.title.clone());
        pb.channel = m.channel.clone();
        pb.picture = m.picture.clone();
        pb.series = m.series.clone();
        pb.season = m.season;
        pb.episode = m.episode;
    }
    pb
}

impl Detector for Nebula {
    fn matches(&self, app_id: &str) -> bool {
        app_id == APP_ID
    }

    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
        let Some(state) = poll.acb_state() else {
            self.last_id = None;
            return Some(Playback::idle());
        };
        let pid = self.find_pid()?;
        let f = File::open(format!("/proc/{}/mem", pid)).ok()?;
        let pages = Self::v8_pages(pid);
        let counts = self.scan_v8_episodes(&f, &pages);
        let episode_id = self.select_episode(counts)?;
        let meta = self.meta_for(&f, &pages, &episode_id, poll.now());
        Some(build_playback(episode_id, state, meta.as_ref(), platform::decoder_time()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const SAMPLE_EPISODE_JSON: &[u8] = br#"
        {"app_path":"videos/older","channel_title":"Wrong Channel","duration":100,"id":"video_episode:00000000-0000-0000-0000-000000000000","title":"Wrong Video","type":"video_episode"}
        {"app_path":"videos/jetlag-s20e1","attributes":["is_nebula_original"],"badge":{"app_path":"jetlag/season/20","label":"Episode 1","parent":"season","parent_id":"season:d469dfb3","title":"Hide + Seek Italy"},"channel_slug":"jetlag","channel_title":"Jet Lag: The Game","description":"Long description text...","duration":5023,"duration_to_complete":4923,"engagement":null,"id":"video_episode:d430230c-2635-4d4d-926c-74fe389633d8","images":{"channel_avatar":{"src":"https://images.nebula.tv/avatar","width":900},"thumbnail":{"alt_text":"","formats":["jpeg"],"height":1080,"src":"https://images.nebula.tv/c8e6f6d1-855f-4966-8876-a136bf113edd","width":1920}},"published_at":"2026-12-09T15:30:06Z","share_url":"https://nebula.tv/videos/jetlag-s20e1/","slug":"jetlag-s20e1","title":"In The Shadow of Vesuvius","type":"video_episode"}
    "#;

    #[test]
    fn matches_only_nebula_app_id() {
        let d = Nebula::new();
        assert!(d.matches("tv.nebula.webos"));
        assert!(!d.matches("youtube.leanback.v4"));
    }

    #[test]
    fn counts_progress_and_manifest_paths_and_handles_switch_and_gc_shrink() {
        let mut d = Nebula::new();

        // First video starts playing: 3 hits.
        let mut c1 = HashMap::new();
        d.count_episodes_in_page(
            b"https://content.api.nebula.app/video_episodes/video_episode:aaaa1111-0000-0000-0000-000000000001/progress/ \
              video_episodes/video_episode:aaaa1111-0000-0000-0000-000000000001/manifest.m3u8 \
              video_episodes/video_episode:aaaa1111-0000-0000-0000-000000000001/progress/",
            &mut c1,
        );
        assert_eq!(
            d.select_episode(c1).as_deref(),
            Some("video_episode:aaaa1111-0000-0000-0000-000000000001")
        );

        // V8 GC reduces count from 3 to 1: must not underflow and keeps current episode.
        let c_gc = HashMap::from([("video_episode:aaaa1111-0000-0000-0000-000000000001".into(), 1)]);
        assert_eq!(
            d.select_episode(c_gc).as_deref(),
            Some("video_episode:aaaa1111-0000-0000-0000-000000000001")
        );

        // User switches to a second video (count 1) while old video grows back or remains at 3.
        let c3 = HashMap::from([
            ("video_episode:aaaa1111-0000-0000-0000-000000000001".into(), 1),
            ("video_episode:bbbb2222-0000-0000-0000-000000000002".into(), 1),
        ]);
        assert_eq!(
            d.select_episode(c3).as_deref(),
            Some("video_episode:bbbb2222-0000-0000-0000-000000000002")
        );

        // Next poll while paused on second video: still stays on second video (no flip back).
        let c4 = HashMap::from([
            ("video_episode:aaaa1111-0000-0000-0000-000000000001".into(), 1),
            ("video_episode:bbbb2222-0000-0000-0000-000000000002".into(), 1),
        ]);
        assert_eq!(
            d.select_episode(c4).as_deref(),
            Some("video_episode:bbbb2222-0000-0000-0000-000000000002")
        );
    }

    #[test]
    fn extracts_live_captured_episode_metadata_and_serializes_snapshot() {
        let d = Nebula::new();
        let meta = d
            .extract_meta_from_page(SAMPLE_EPISODE_JSON, "video_episode:d430230c-2635-4d4d-926c-74fe389633d8")
            .unwrap();
        assert_eq!(
            meta,
            VideoMeta {
                title: "In The Shadow of Vesuvius".into(),
                channel: Some("Jet Lag: The Game".into()),
                picture: Some("https://images.nebula.tv/c8e6f6d1-855f-4966-8876-a136bf113edd".into()),
                duration: Some(5023),
                series: Some("Hide + Seek Italy".into()),
                season: Some(20),
                episode: Some(1),
            }
        );

        let pb = build_playback(
            "video_episode:d430230c-2635-4d4d-926c-74fe389633d8".into(),
            PlayState::Playing,
            Some(&meta),
            Some(12.733),
        );
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_ID), Some("Nebula"))),
            json!({
                "app_id": "tv.nebula.webos",
                "app": "Nebula",
                "state": "playing",
                "title": "In The Shadow of Vesuvius",
                "channel": "Jet Lag: The Game",
                "series": "Hide + Seek Italy",
                "season": 20,
                "episode": 1,
                "picture": "https://images.nebula.tv/c8e6f6d1-855f-4966-8876-a136bf113edd",
                "content_id": "video_episode:d430230c-2635-4d4d-926c-74fe389633d8",
                "position": 12,
                "duration": 5023,
                "live": false,
            })
        );
    }

    #[test]
    fn rejects_thumbnail_urls_with_query_params_and_handles_standalone_video() {
        let d = Nebula::new();
        let signed = br#"{"channel_title":"Tom Scott","duration":410,"id":"video_episode:11112222-3333-4444-5555-666677778888","images":{"thumbnail":{"src":"https://images.nebula.tv/thumb1?token=secret"}},"title":"Hovercraft","type":"video_episode"}"#;
        let meta = d
            .extract_meta_from_page(signed, "video_episode:11112222-3333-4444-5555-666677778888")
            .unwrap();
        assert_eq!(meta.title, "Hovercraft");
        assert_eq!(meta.channel.as_deref(), Some("Tom Scott"));
        assert_eq!(meta.picture, None); // query string rejected
        assert_eq!(meta.series, None);

        let pb = build_playback(
            "video_episode:11112222-3333-4444-5555-666677778888".into(),
            PlayState::Paused,
            Some(&meta),
            Some(900.0), // > 410 + 5 -> ignored
        );
        assert_eq!(pb.position, None);
        assert_eq!(pb.duration, Some(410));
    }

    #[test]
    fn score_renderer_heap_matches_nebula_markers() {
        assert_eq!(score_renderer_heap(b"https://images.nebula.tv/x tv.nebula.webos"), 2);
        assert_eq!(score_renderer_heap(b"unrelated"), 0);
    }
}
