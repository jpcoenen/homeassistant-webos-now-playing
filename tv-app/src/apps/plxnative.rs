//! PlxNative (`com.beb.plxnative`, `.nightly`, `.debug`) detector.
//!
//! Tails PlxNative's local event log (`/tmp/plxnative-events.log`) incrementally for the active
//! `ratingKey`, state, and duration, looks up item metadata once per `ratingKey` from the
//! `plxnative` process memory (reusing Plex's JSON extractor), and uses ACB + the video decoder
//! timestamp for instant play/pause and seek-accurate position.

use crate::apps::plex::{ItemMeta, MetaExtractor};
use crate::apps::{Detector, Poll};
use crate::platform::{self, Region};
use crate::playback::{PlayState, Playback};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const APP_STABLE: &str = "com.beb.plxnative";
const APP_NIGHTLY: &str = "com.beb.plxnative.nightly";
const APP_DEBUG: &str = "com.beb.plxnative.debug";
const MAX_ANON_REGION: u64 = 4 * 1024 * 1024;
const MAX_HEAP_REGION: u64 = 32 * 1024 * 1024;
const META_RETRY: Duration = Duration::from_secs(15);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LogState {
    rk: Option<String>,
    stopped: bool,
    state: Option<PlayState>,
    position: Option<i64>,
    duration: Option<i64>,
}

impl LogState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn mark_stopped(&mut self) {
        self.rk = None;
        self.stopped = true;
        self.state = None;
        self.position = None;
        self.duration = None;
    }

    fn feed_line(&mut self, line: &str) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("playing item:") {
            if let Some(rk) = rest
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("rk="))
                .filter(|rk| is_valid_rk(rk))
            {
                self.rk = Some(rk.to_string());
                self.stopped = false;
                self.state = None;
                self.position = None;
                self.duration = None;
            }
            return;
        }
        if line.starts_with("ff:") {
            if let Some(ns) = line
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("dur_ns="))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|ns| *ns > 0)
            {
                self.duration = Some((ns / 1_000_000_000) as i64);
            }
            return;
        }
        if let Some(rest) = line.strip_prefix("timeline ") {
            let mut parts = rest.split_whitespace();
            match parts.next() {
                Some("stopped") => self.mark_stopped(),
                Some(kind @ ("playing" | "paused" | "buffering")) => {
                    // Only apply timeline updates when an item is active; after stop, a timeline
                    // without a new `playing item: rk=` (e.g. Live TV) must not resurrect old metadata.
                    if self.rk.is_none() {
                        return;
                    }
                    self.stopped = false;
                    self.state = Some(if kind == "paused" { PlayState::Paused } else { PlayState::Playing });
                    if let Some((pos, dur)) = parts.find_map(parse_timeline_clock) {
                        self.position = Some(pos);
                        if dur > 0 {
                            self.duration = Some(dur);
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        if line.starts_with("stop_bufferfeed:")
            || line.starts_with("acb unloaded ")
            || line.starts_with("LIFECYCLE: background (playing=0)")
        {
            self.mark_stopped();
        }
    }
}

fn is_valid_rk(rk: &str) -> bool {
    !rk.is_empty() && rk.len() <= 64 && rk.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_timeline_clock(tok: &str) -> Option<(i64, i64)> {
    let rest = tok.strip_prefix("t=")?;
    let (pos_s, dur_s) = rest.split_once('/')?;
    let pos = pos_s.strip_suffix('s')?.parse::<i64>().ok()?;
    let dur = dur_s.strip_suffix('s')?.parse::<i64>().ok()?;
    Some((pos.max(0), dur.max(0)))
}

fn event_log_path(app_id: &str) -> PathBuf {
    match app_id {
        APP_NIGHTLY => PathBuf::from("/tmp/com.beb.plxnative.nightly/plxnative-events.log"),
        APP_DEBUG => PathBuf::from("/tmp/com.beb.plxnative.debug/plxnative-events.log"),
        _ => PathBuf::from("/tmp/plxnative-events.log"),
    }
}

#[cfg(unix)]
fn file_id(meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &Metadata) -> Option<(u64, u64)> {
    None
}

fn pid_matches_app(pid: u32, app_id: &str) -> bool {
    if platform::comm(pid).as_deref() != Some("plxnative") {
        return false;
    }
    let needle = format!("/{}/", app_id);
    if let Some(exe) = platform::exe_path(pid) {
        if exe.contains(&needle) {
            return true;
        }
        // Reject when the executable clearly belongs to a different PlxNative flavour.
        if exe.contains("/com.beb.plxnative") {
            return false;
        }
    }
    true
}

fn select_position(decoded: Option<f64>, log_pos: Option<i64>, duration: Option<i64>) -> Option<i64> {
    let valid_decoded = decoded
        .filter(|t| t.is_finite() && *t >= 0.0 && duration.is_none_or(|d| *t <= d as f64 + 5.0))
        .map(|t| t as i64);
    valid_decoded.or(log_pos)
}

pub(crate) struct PlxNative {
    pid: Option<u32>,
    active_app: Option<String>,
    log_path: Option<PathBuf>,
    log_id: Option<(u64, u64)>,
    log_offset: u64,
    log: LogState,
    meta: HashMap<String, (Option<ItemMeta>, Instant)>,
    extractor: MetaExtractor,
}

impl PlxNative {
    pub(crate) fn new() -> Self {
        Self {
            pid: None,
            active_app: None,
            log_path: None,
            log_id: None,
            log_offset: 0,
            log: LogState::default(),
            meta: HashMap::new(),
            extractor: MetaExtractor::new(),
        }
    }

    fn reset_session(&mut self) {
        self.meta.clear();
        self.log_offset = 0;
        self.log_id = None;
        self.log.reset();
    }

    fn sync_pid(&mut self, app_id: &str) -> Option<u32> {
        if self.active_app.as_deref() == Some(app_id) {
            if let Some(p) = self.pid.filter(|p| pid_matches_app(*p, app_id)) {
                return Some(p);
            }
        }
        let pid = platform::pids().find(|p| pid_matches_app(*p, app_id));
        if pid != self.pid || self.active_app.as_deref() != Some(app_id) {
            self.pid = pid;
            self.active_app = Some(app_id.to_string());
            self.reset_session();
        }
        self.pid
    }

    fn sync_log(&mut self, path: &Path) -> bool {
        if self.log_path.as_deref() != Some(path) {
            self.log_path = Some(path.to_path_buf());
            self.log_offset = 0;
            self.log_id = None;
            self.log.reset();
        }
        let Ok(mut f) = File::open(path) else {
            return false;
        };
        let Ok(meta) = f.metadata() else {
            return false;
        };
        let id = file_id(&meta);
        if meta.len() < self.log_offset || (id.is_some() && self.log_id.is_some() && id != self.log_id) {
            // App restarted and truncated or replaced the event log.
            self.log_offset = 0;
            self.log.reset();
        }
        self.log_id = id;
        if f.seek(SeekFrom::Start(self.log_offset)).is_err() {
            return false;
        }
        let mut reader = BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Only commit complete newline-terminated lines so a concurrent write split
                    // across EOF is retried whole on the next poll.
                    if !buf.ends_with(b"\n") {
                        break;
                    }
                    self.log_offset += n as u64;
                    let line = String::from_utf8_lossy(&buf);
                    self.log.feed_line(&line);
                }
                Err(_) => break,
            }
        }
        true
    }

    /// Look up Plex JSON metadata once per `ratingKey` across `plxnative`'s glibc arena pages and `[heap]`.
    fn lookup(extractor: &MetaExtractor, pid: u32, key: &str) -> Option<ItemMeta> {
        let f = File::open(format!("/proc/{}/mem", pid)).ok()?;
        let mut regions: Vec<Region> = platform::maps(pid)
            .into_iter()
            .filter(|r| {
                let sz = r.end.saturating_sub(r.start);
                r.perms.starts_with("rw")
                    && ((r.name.is_empty() && sz <= MAX_ANON_REGION) || (r.name == "[heap]" && sz <= MAX_HEAP_REGION))
            })
            .collect();
        // Anonymous worker-thread arenas sit at higher addresses than [heap] and hold fresh JSON.
        regions.sort_by(|a, b| b.start.cmp(&a.start));
        for r in regions {
            let Some(d) = platform::read_mem(&f, r.start, r.end) else { continue };
            if let Some(m) = extractor.extract_from_page(&d, key) {
                return Some(m);
            }
        }
        None
    }

    fn build_playback(&self, rk: &str, state: PlayState, meta: Option<&ItemMeta>, decoded: Option<f64>) -> Playback {
        let duration = self.log.duration;
        let position = select_position(decoded, self.log.position, duration);
        let mut pb = Playback {
            state,
            content_id: Some(rk.to_string()),
            position,
            duration,
            live: Some(false),
            ..Playback::default()
        };
        if let Some(m) = meta {
            m.apply_to(&mut pb);
        }
        pb
    }
}

fn cached_meta_with<F>(
    cache: &mut HashMap<String, (Option<ItemMeta>, Instant)>,
    rk: &str,
    now: Instant,
    fetch: F,
) -> Option<ItemMeta>
where
    F: FnOnce(&str) -> Option<ItemMeta>,
{
    if let Some((cached, at)) = cache.get(rk) {
        if cached.is_some() || now.saturating_duration_since(*at) < META_RETRY {
            return cached.clone();
        }
    }
    let found = fetch(rk);
    cache.insert(rk.to_string(), (found.clone(), now));
    found
}

impl Detector for PlxNative {
    fn matches(&self, app_id: &str) -> bool {
        matches!(app_id, APP_STABLE | APP_NIGHTLY | APP_DEBUG)
    }

    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
        let pid = self.sync_pid(poll.app_id())?;
        let path = event_log_path(poll.app_id());
        if !self.sync_log(&path) {
            return None; // log missing: fall back to ACB
        }
        let acb = poll.acb_state();
        if self.log.stopped || self.log.rk.is_none() {
            return if acb.is_some() {
                None // e.g. Live TV without `playing item: rk=`: let ACB report playing/paused
            } else {
                Some(Playback::idle())
            };
        }
        let Some(state) = acb.or(self.log.state) else {
            return Some(Playback::idle());
        };
        let rk = self.log.rk.clone().unwrap();
        let extractor = &self.extractor;
        let meta = cached_meta_with(&mut self.meta, &rk, poll.now(), |k| Self::lookup(extractor, pid, k));
        Some(self.build_playback(&rk, state, meta.as_ref(), platform::decoder_time()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn matches_all_plxnative_flavours_and_resolves_log_paths() {
        let d = PlxNative::new();
        assert!(d.matches("com.beb.plxnative"));
        assert!(d.matches("com.beb.plxnative.nightly"));
        assert!(d.matches("com.beb.plxnative.debug"));
        assert!(!d.matches("cdp-30"));

        assert_eq!(event_log_path("com.beb.plxnative"), PathBuf::from("/tmp/plxnative-events.log"));
        assert_eq!(
            event_log_path("com.beb.plxnative.nightly"),
            PathBuf::from("/tmp/com.beb.plxnative.nightly/plxnative-events.log")
        );
        assert_eq!(
            event_log_path("com.beb.plxnative.debug"),
            PathBuf::from("/tmp/com.beb.plxnative.debug/plxnative-events.log")
        );
    }

    #[test]
    fn log_state_tracks_start_timeline_pause_switch_stop_and_rejects_bad_rk() {
        let mut st = LogState::default();
        st.feed_line("playing item: rk=bad?token=secret");
        assert_eq!(st.rk, None);

        for line in [
            "playing item: rk=296 audio=1 subs=2 markers=0 chapters=3",
            "ff: v=#0 codec=hevc codec_id=172 3840x1920 a=#1 dur_ns=3819840000000",
        ] {
            st.feed_line(line);
        }
        assert_eq!(st.rk.as_deref(), Some("296"));
        assert!(!st.stopped);
        assert_eq!(st.duration, Some(3819));
        assert_eq!(st.position, None);

        st.feed_line("timeline playing t=39s/3819s");
        assert_eq!(st.state, Some(PlayState::Playing));
        assert_eq!(st.position, Some(39));
        assert_eq!(st.duration, Some(3819));

        st.feed_line("timeline paused t=40s/3819s");
        assert_eq!(st.state, Some(PlayState::Paused));
        assert_eq!(st.position, Some(40));

        // Switching to a new item resets old duration/position cleanly.
        st.feed_line("playing item: rk=297 audio=1 subs=1");
        assert_eq!(st.rk.as_deref(), Some("297"));
        assert_eq!(st.position, None);
        assert_eq!(st.duration, None);

        // Stop clears rk so a later Live TV timeline cannot resurrect the previous item.
        st.feed_line("timeline stopped t=40s/3819s ok=1");
        assert!(st.stopped);
        assert_eq!(st.rk, None);
        st.feed_line("timeline playing t=5s/0s");
        assert_eq!(st.rk, None);
        assert_eq!(st.state, None);
    }

    #[test]
    fn extracts_live_captured_plxnative_episode_and_builds_snapshot() {
        let mut d = PlxNative::new();
        let page = br#"{"ratingKey":"296","type":"episode","title":"International Break","grandparentTitle":"Ted Lasso","index":10,"parentIndex":3,"year":2023,"duration":3819840,"Image":[{"type":"coverPoster"}]}"#;
        let meta = d.extractor.extract_from_page(page, "296").unwrap();
        d.log.feed_line("playing item: rk=296 audio=1 subs=2");
        d.log.feed_line("timeline playing t=39s/3819s");

        // Decoder timestamp overrides older 10 s timeline tick when plausible.
        let pb = d.build_playback("296", PlayState::Playing, Some(&meta), Some(44.8));
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_STABLE), Some("PlxNative"))),
            json!({
                "app_id": "com.beb.plxnative",
                "app": "PlxNative",
                "state": "playing",
                "content_id": "296",
                "position": 44,
                "duration": 3819,
                "title": "International Break",
                "media_type": "episode",
                "year": 2023,
                "series": "Ted Lasso",
                "season": 3,
                "episode": 10,
                "live": false,
            })
        );

        // Out-of-range decoder time falls back to timeline position.
        let fallback = d.build_playback("296", PlayState::Paused, Some(&meta), Some(9999.0));
        assert_eq!(fallback.position, Some(39));
        assert_eq!(fallback.state, PlayState::Paused);
    }

    #[test]
    fn caches_metadata_misses_with_backoff() {
        let mut d = PlxNative::new();
        let t0 = Instant::now();
        let mut calls = 0;

        assert_eq!(cached_meta_with(&mut d.meta, "296", t0, |_| { calls += 1; None }), None);
        assert_eq!(
            cached_meta_with(&mut d.meta, "296", t0 + Duration::from_secs(5), |_| { calls += 1; None }),
            None
        );
        assert_eq!(calls, 1);

        let hit = ItemMeta { media_type: Some("movie".into()), title: Some("Dune".into()), ..ItemMeta::default() };
        assert_eq!(
            cached_meta_with(&mut d.meta, "296", t0 + Duration::from_secs(15), |_| { calls += 1; Some(hit.clone()) }),
            Some(hit.clone())
        );
        assert_eq!(
            cached_meta_with(&mut d.meta, "296", t0 + Duration::from_secs(300), |_| { calls += 1; None }),
            Some(hit)
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn incremental_log_sync_handles_partial_lines_append_and_truncation() {
        use std::io::Write;
        let tmp = std::env::temp_dir().join(format!("plxnative_test_{}.log", std::process::id()));
        // Write a partial line without trailing newline first.
        std::fs::write(&tmp, "playing item: rk=29").unwrap();

        let mut d = PlxNative::new();
        assert!(d.sync_log(&tmp));
        assert_eq!(d.log.rk, None); // incomplete line not consumed yet

        // Finish the line + append timeline.
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        writeln!(f, "6\ntimeline playing t=10s/600s").unwrap();
        drop(f);
        assert!(d.sync_log(&tmp));
        assert_eq!(d.log.rk.as_deref(), Some("296"));
        assert_eq!(d.log.position, Some(10));

        // Append more lines: only new bytes are consumed.
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        writeln!(f, "timeline playing t=20s/600s").unwrap();
        drop(f);
        assert!(d.sync_log(&tmp));
        assert_eq!(d.log.position, Some(20));

        // Truncate (simulating app restart): state resets cleanly.
        std::fs::write(&tmp, "loop=60 route=home\n").unwrap();
        assert!(d.sync_log(&tmp));
        assert_eq!(d.log.rk, None);

        let _ = std::fs::remove_file(&tmp);
    }
}
