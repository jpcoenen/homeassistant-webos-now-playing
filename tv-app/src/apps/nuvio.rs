//! Nuvio Legacy (`space.nuvio.native.legacy`) detector.
//!
//! Tails Nuvio's own session log (`/tmp/nuvio.log`, always written) for playback points: about
//! every 30 s while playing, and right after a pause or seek. The title ID comes from Nuvio's
//! saved progress (`progresso.txt`), matched to the point just logged, or sooner from the log
//! when Trakt or Simkl is connected. Title, episode name and poster are public Cinemeta metadata.
//! Play/pause comes from ACB, else from the log; between points the video decoder timestamp is used once it has
//! been seen to agree with a logged point, otherwise the position is counted from that point.

use crate::apps::{Detector, Poll};
use crate::http;
use crate::platform;
use crate::playback::{PlayState, Playback};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const APP_ID: &str = "space.nuvio.native.legacy";
const COMM: &str = "nuvio-proto";
const LOG: &str = "/tmp/nuvio.log";
const PROGRESS: &str = "progresso.txt";
const META_RETRY: Duration = Duration::from_secs(60);
/// How far the decoder may be from a just-logged point (log write + poll delay) to be trusted.
const DECODER_TOLERANCE: f64 = 6.0;

/// What is playing: a base ID (`tt123`, `kitsu:41370`) and, for a series, season and episode.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TitleId {
    base: String,
    episode: Option<(i64, i64)>,
}

impl TitleId {
    fn new(base: &str, season: i64, episode: i64) -> Option<Self> {
        let ok = !base.is_empty()
            && base.len() <= 48
            && base.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'));
        ok.then(|| Self { base: base.to_string(), episode: (episode > 0 && season >= 0).then_some((season, episode)) })
    }

    /// `tt123` or `tt123:2:5`, as written in scrobble log lines.
    fn parse_imdb(s: &str) -> Option<Self> {
        let mut parts = s.split(':');
        let base = parts.next().filter(|b| is_imdb(b))?;
        match (parts.next(), parts.next(), parts.next()) {
            (None, ..) => Self::new(base, 0, 0),
            (Some(t), Some(e), None) => Self::new(base, t.parse().ok()?, e.parse().ok()?),
            _ => None,
        }
    }

    fn content_id(&self) -> String {
        match self.episode {
            Some((t, e)) => format!("{}:{}:{}", self.base, t, e),
            None => self.base.clone(),
        }
    }
}

fn is_imdb(s: &str) -> bool {
    s.strip_prefix("tt").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Point {
    pos: f64,
    dur: f64,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct LogState {
    data_dir: Option<PathBuf>,
    id: Option<TitleId>,
    point: Option<Point>,
    /// Playing or paused according to the log, for when ACB doesn't say.
    state: Option<PlayState>,
    /// A point was logged since the last time it was taken.
    fresh: bool,
}

impl LogState {
    fn stop(&mut self) {
        self.id = None;
        self.point = None;
        self.state = None;
        self.fresh = false;
    }

    fn feed_line(&mut self, line: &str) {
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("[visto] ") {
            if rest.starts_with("ponto gravado ") {
                if let (Some(pos), Some(dur)) = (number(rest, " pos="), number(rest, " dur=")) {
                    if dur > 0.0 {
                        self.point = Some(Point { pos, dur });
                        self.fresh = true;
                        if rest.contains("(pausa)") {
                            self.state = Some(PlayState::Paused);
                        } else if rest.contains("playing)") {
                            self.state = Some(PlayState::Playing);
                        }
                    }
                }
            } else if rest.starts_with("encerramento player ") || rest.starts_with("marcado por player ") {
                self.stop();
            }
        } else if let Some(rest) = line.strip_prefix("[trakt] ").or_else(|| line.strip_prefix("[simkl] scrobble ")) {
            let mut words = rest.split_whitespace();
            match (words.next(), words.next().and_then(TitleId::parse_imdb)) {
                (Some("start"), Some(id)) => {
                    if self.id.as_ref().is_some_and(|old| *old != id) {
                        self.stop(); // next episode: the old point isn't this title's
                    }
                    self.id = Some(id);
                    self.state = Some(PlayState::Playing);
                }
                (Some("pause"), Some(id)) if self.id.as_ref() == Some(&id) => self.state = Some(PlayState::Paused),
                (Some("stop"), Some(id)) if self.id.as_ref() == Some(&id) => self.stop(),
                _ => {}
            }
        } else if let Some(dir) = line.strip_prefix("[dados] gravando em ") {
            self.data_dir = dir.starts_with('/').then(|| PathBuf::from(dir));
        }
    }
}

/// The number right after `key` in a log line.
fn number(line: &str, key: &str) -> Option<f64> {
    let s = &line[line.find(key)? + key.len()..];
    let end = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    s[..end].parse().ok()
}

/// The saved title whose position and length are those of a just-logged point; the latest if
/// several are. Columns: profile, key, ID, type, season, episode, position, length, watched at.
fn find_in_progress(text: &str, p: Point) -> Option<TitleId> {
    text.lines()
        .filter_map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            if c.len() < 9 {
                return None;
            }
            let (pos, dur): (f64, f64) = (c[6].parse().ok()?, c[7].parse().ok()?);
            if (pos - p.pos).abs() > 1.0 || (dur - p.dur).abs() > 1.0 {
                return None;
            }
            Some((c[8].parse::<i64>().ok()?, TitleId::new(c[2], c[4].parse().ok()?, c[5].parse().ok()?)?))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, id)| id)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Meta {
    name: Option<String>,
    episode_name: Option<String>,
    poster: Option<String>,
    year: Option<i64>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn parse_meta(v: &Value, id: &TitleId) -> Option<Meta> {
    let m = &v["meta"];
    let name = text(&m["name"])?;
    let episode_name = id.episode.and_then(|(t, e)| {
        let ep = m["videos"].as_array()?.iter().find(|x| {
            x["season"].as_i64() == Some(t) && x["episode"].as_i64().or_else(|| x["number"].as_i64()) == Some(e)
        })?;
        text(&ep["name"]).or_else(|| text(&ep["title"]))
    });
    Some(Meta {
        name: Some(name),
        episode_name,
        poster: text(&m["poster"]).filter(|u| u.starts_with("https://")),
        // "2010", or "2019-2023" for a series
        year: text(&m["releaseInfo"]).and_then(|s| s.get(..4)?.parse().ok()),
    })
}

fn fetch_meta(id: &TitleId) -> Option<Meta> {
    if !is_imdb(&id.base) {
        return None; // Cinemeta only knows IMDb IDs
    }
    let kind = if id.episode.is_some() { "series" } else { "movie" };
    let v = http::get_json(&format!("https://v3-cinemeta.strem.io/meta/{}/{}.json", kind, id.base))?;
    parse_meta(&v, id)
}

/// Position between logged points.
#[derive(Debug, Default)]
struct Clock {
    /// Position counted from the last logged point, and when it was brought up to date.
    at: Option<(f64, Instant)>,
    decoder_ok: bool,
}

impl Clock {
    fn position(
        &mut self,
        point: Option<Point>,
        fresh: bool,
        playing: bool,
        decoded: Option<f64>,
        now: Instant,
    ) -> Option<i64> {
        let Some(point) = point else {
            *self = Self::default();
            return None;
        };
        let counted = match self.at {
            Some((pos, at)) if !fresh => {
                pos + if playing { now.saturating_duration_since(at).as_secs_f64() } else { 0.0 }
            }
            _ => point.pos,
        }
        .min(point.dur);
        self.at = Some((counted, now));
        let decoded = decoded.filter(|t| t.is_finite() && *t >= 0.0 && *t <= point.dur + 5.0);
        if fresh {
            self.decoder_ok = decoded.is_some_and(|t| (t - point.pos).abs() <= DECODER_TOLERANCE);
        }
        Some(decoded.filter(|_| self.decoder_ok).unwrap_or(counted) as i64)
    }
}

fn build_playback(state: PlayState, id: Option<&TitleId>, meta: Meta, position: Option<i64>, dur: Option<f64>) -> Playback {
    let mut pb = Playback {
        state,
        position,
        duration: dur.map(|d| d.round() as i64),
        content_id: id.map(TitleId::content_id),
        picture: meta.poster,
        year: meta.year,
        live: id.map(|_| false),
        ..Playback::default()
    };
    match id.and_then(|i| i.episode) {
        Some((t, e)) => {
            pb.media_type = Some("episode".into());
            pb.title = meta.episode_name.or_else(|| Some(format!("S{}E{}", t, e)));
            pb.series = meta.name;
            pb.season = Some(t);
            pb.episode = Some(e);
        }
        None => {
            pb.media_type = id.map(|_| "movie".into());
            pb.title = meta.name;
        }
    }
    pb
}

#[derive(Default)]
pub(crate) struct Nuvio {
    pid: Option<u32>,
    log_id: Option<(u64, u64)>,
    offset: u64,
    log: LogState,
    clock: Clock,
    meta: HashMap<TitleId, (Option<Meta>, Instant)>,
}

/// A path as the app sees it (it may run in a jail), or as is if that view isn't readable.
fn in_app(pid: u32, path: &Path) -> PathBuf {
    let inside = PathBuf::from(format!("/proc/{}/root{}", pid, path.display()));
    if inside.exists() { inside } else { path.to_path_buf() }
}

#[cfg(unix)]
fn file_id(m: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_id(_: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

impl Nuvio {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn sync_pid(&mut self) -> Option<u32> {
        let is_app = |p: u32| platform::comm(p).as_deref() == Some(COMM);
        if let Some(p) = self.pid.filter(|p| is_app(*p)) {
            return Some(p);
        }
        self.pid = platform::pids().find(|p| is_app(*p));
        self.pid
    }

    /// Feed the lines added since the last poll. Nuvio starts a new file at each launch.
    fn sync_log(&mut self, path: &Path) -> Option<()> {
        let mut f = File::open(path).ok()?;
        let m = f.metadata().ok()?;
        let id = file_id(&m);
        if id != self.log_id || m.len() < self.offset {
            self.offset = 0;
            self.log = LogState::default();
            self.log_id = id;
        }
        f.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut r = BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = r.read_until(b'\n', &mut buf).ok()?;
            if !buf.ends_with(b"\n") {
                return Some(()); // end of file, or a line still being written
            }
            self.offset += n as u64;
            if buf.starts_with(b"[") {
                self.log.feed_line(&String::from_utf8_lossy(&buf));
            }
        }
    }

    /// Without Trakt or Simkl the log has no ID while playing: take it from the saved progress.
    fn identify(&mut self, resolve: impl Fn(&Path) -> PathBuf) {
        if self.log.id.is_some() {
            return;
        }
        if let (Some(p), Some(dir)) = (self.log.point, &self.log.data_dir) {
            if let Ok(t) = fs::read_to_string(resolve(&dir.join(PROGRESS))) {
                self.log.id = find_in_progress(&t, p);
            }
        }
    }

    fn meta_for(&mut self, id: &TitleId, now: Instant, fetch: impl Fn(&TitleId) -> Option<Meta>) -> Meta {
        if let Some((m, at)) = self.meta.get(id) {
            if m.is_some() || now.saturating_duration_since(*at) < META_RETRY {
                return m.clone().unwrap_or_default();
            }
        }
        if self.meta.len() >= 32 {
            self.meta.clear();
        }
        let m = fetch(id);
        self.meta.insert(id.clone(), (m.clone(), now));
        m.unwrap_or_default()
    }
}

impl Detector for Nuvio {
    fn matches(&self, app_id: &str) -> bool {
        app_id == APP_ID
    }

    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
        let Some(pid) = self.sync_pid() else {
            platform::diag("nuvio", "no process");
            return None;
        };
        if self.sync_log(&in_app(pid, Path::new(LOG))).is_none() {
            platform::diag("nuvio", "no log");
            return None;
        }
        self.identify(|p| in_app(pid, p));
        let yes = |b| if b { "y" } else { "n" };
        let (dir, id, point) = (self.log.data_dir.is_some(), self.log.id.is_some(), self.log.point.is_some());
        platform::diag("nuvio", &format!("dir:{},id:{},point:{}", yes(dir), yes(id), yes(point)));
        let Some(state) = poll.acb_state().or(self.log.state) else {
            return Some(Playback::idle());
        };
        if self.log.id.is_none() && self.log.point.is_none() {
            return None; // trailer, live channel or the first seconds: ACB's playing/paused only
        }
        let fresh = std::mem::take(&mut self.log.fresh);
        let playing = state == PlayState::Playing;
        let pos = self.clock.position(self.log.point, fresh, playing, platform::decoder_time(), poll.now());
        let id = self.log.id.clone();
        let meta = id.as_ref().map(|i| self.meta_for(i, poll.now(), fetch_meta)).unwrap_or_default();
        Some(build_playback(state, id.as_ref(), meta, pos, self.log.point.map(|p| p.dur)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn tt(s: &str) -> Option<TitleId> {
        TitleId::parse_imdb(s)
    }

    #[test]
    fn matches_only_nuvio_legacy() {
        let d = Nuvio::new();
        assert!(d.matches("space.nuvio.native.legacy"));
        assert!(!d.matches("space.nuvio.webos"));
    }

    #[test]
    fn log_tracks_start_points_next_episode_and_stop() {
        let mut s = LogState::default();
        s.feed_line("[dados] gravando em /media/developer/temp/nuvio");
        assert_eq!(s.data_dir.as_deref(), Some(Path::new("/media/developer/temp/nuvio")));

        s.feed_line("[trakt] start tt0000024:2:5 0.4% -> ok (201)");
        assert_eq!(s.id, tt("tt0000024:2:5"));
        s.feed_line("[visto] ponto gravado (30 s playing) pos=60.5 dur=2600.0 (2%)");
        assert_eq!(s.point, Some(Point { pos: 60.5, dur: 2600.0 }));
        // Repeated start (every 5 min) keeps the point; pausing keeps the title.
        s.feed_line("[simkl] scrobble start tt0000024:2:5 3.0% -> ok (HTTP 201)");
        s.feed_line("[trakt] pause tt0000024:2:5 3.0% -> ok (201)");
        assert!(s.point.is_some() && s.id.is_some());
        assert_eq!(s.state, Some(PlayState::Paused));
        s.feed_line("[visto] ponto gravado (30 s playing) pos=90.0 dur=2600.0 (3%)");
        assert_eq!(s.state, Some(PlayState::Playing));
        s.feed_line("[visto] ponto gravado (pausa) pos=91.0 dur=2600.0 (3%)");
        assert_eq!(s.state, Some(PlayState::Paused));

        s.feed_line("[trakt] start tt0000024:2:6 0.4% -> ok (201)");
        assert_eq!((s.id.clone(), s.point), (tt("tt0000024:2:6"), None));

        s.feed_line("[visto] encerramento player pos=1.0 dur=2600.000 assistido=1.0s fonte=1 prova=1 id=tt0000024 T2E6");
        assert_eq!((s.id, s.point, s.state), (None, None, None));
    }

    #[test]
    fn log_ignores_unrelated_and_malformed_lines() {
        let mut s = LogState::default();
        for l in [
            "[trakt] start nonsense 1%",
            "[trakt] start tt1:2 1%",
            "[trakt] watchlist add tt1 (movie) -> HTTP 201",
            "[visto] ponto gravado (x) pos= dur=",
            "[visto] marcado por menu-manual pos=0 dur=0 assistido=0s id=tt1",
            "[dados] gravando em relative",
        ] {
            s.feed_line(l);
        }
        assert_eq!(s, LogState::default());
    }

    #[test]
    fn finds_title_in_saved_progress() {
        let t = "#nvprog3\n\
            1\ttt1\ttt1\tmovie\t0\t0\t930\t8880\t100\t0\t1\t-\t0\n\
            1\ttt2_s2e5\ttt2\tseries\t2\t5\t61\t2600\t300\t0\t1\t-\t0\n\
            1\tkitsu:9_s1e3\tkitsu:9\tseries\t1\t3\t10\t1400\t200\t0\t1\t-\t0\n\
            bad line\n";
        let at = |pos, dur| find_in_progress(t, Point { pos, dur }).map(|i| i.content_id());
        assert_eq!(at(930.4, 8880.2).as_deref(), Some("tt1"));
        assert_eq!(at(60.5, 2600.0).as_deref(), Some("tt2:2:5"));
        assert_eq!(at(10.0, 1400.0).as_deref(), Some("kitsu:9:1:3"));
        assert_eq!(at(500.0, 8880.0), None);
    }

    #[test]
    fn parses_metadata_and_builds_episode_and_movie() {
        let ep = tt("tt2:2:5").unwrap();
        let v = json!({"meta": {"name": "Show", "poster": "https://x/p.jpg", "releaseInfo": "2019–2023",
            "videos": [{"season": 1, "episode": 5, "name": "No"}, {"season": 2, "number": 5, "title": "Yes"}]}});
        let pb = build_playback(PlayState::Playing, Some(&ep), parse_meta(&v, &ep).unwrap(), Some(61), Some(2600.0));
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_ID), Some("Nuvio Legacy"))),
            json!({"app_id": APP_ID, "app": "Nuvio Legacy", "state": "playing", "title": "Yes", "series": "Show",
                "season": 2, "episode": 5, "content_id": "tt2:2:5", "picture": "https://x/p.jpg", "position": 61,
                "duration": 2600, "media_type": "episode", "year": 2019, "live": false})
        );
        let film = tt("tt1").unwrap();
        let v = json!({"meta": {"name": "Film", "releaseInfo": "2010"}});
        let pb = build_playback(PlayState::Paused, Some(&film), parse_meta(&v, &film).unwrap(), None, None);
        assert_eq!((pb.title.as_deref(), pb.media_type.as_deref(), pb.year), (Some("Film"), Some("movie"), Some(2010)));
        // Metadata unavailable: the episode is still named.
        assert_eq!(build_playback(PlayState::Playing, Some(&ep), Meta::default(), None, None).title.as_deref(), Some("S2E5"));
    }

    #[test]
    fn clock_counts_between_points_and_uses_decoder_only_when_it_agrees() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let p = |pos| Some(Point { pos, dur: 100.0 });
        let mut c = Clock::default();
        assert_eq!(c.position(None, false, true, Some(5.0), t0), None);
        // Decoder on another time base: ignored, count instead; stands still when paused.
        assert_eq!(c.position(p(30.0), true, true, Some(77.0), t0), Some(30));
        assert_eq!(c.position(p(30.0), false, true, Some(79.0), s(2)), Some(32));
        assert_eq!(c.position(p(30.0), false, false, Some(79.0), s(9)), Some(32));
        // Agrees with the next point: follow it, including a seek not logged yet.
        assert_eq!(c.position(p(40.0), true, true, Some(41.0), s(10)), Some(41));
        assert_eq!(c.position(p(40.0), false, true, Some(90.0), s(12)), Some(90));
        // Gone: back to counting, never past the end.
        assert_eq!(c.position(p(40.0), false, true, None, s(200)), Some(100));
    }

    #[test]
    fn reads_log_incrementally_restarts_with_the_app_and_identifies_from_progress() {
        let dir = std::env::temp_dir().join(format!("nuvio_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("nuvio.log");
        fs::write(&log, format!("[dados] gravando em {}\n[visto] ponto gravado (30 s playing) pos=60.5 du", dir.display())).unwrap();
        fs::write(dir.join(PROGRESS), "#nvprog3\n1\ttt1\ttt1\tmovie\t0\t0\t60\t2600\t9\t0\t1\t-\t0\n").unwrap();
        let mut d = Nuvio::new();
        d.sync_log(&log).unwrap();
        assert_eq!(d.log.point, None); // half a line
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "r=2600.0 (2%)").unwrap();
        d.sync_log(&log).unwrap();
        assert!(d.log.point.is_some());
        d.identify(|p| p.to_path_buf());
        assert_eq!(d.log.id, tt("tt1"));

        fs::write(&log, "[boot]\n").unwrap();
        d.sync_log(&log).unwrap();
        assert_eq!(d.log, LogState::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_is_fetched_once_and_misses_wait_before_retrying() {
        let (mut d, t0, id) = (Nuvio::new(), Instant::now(), tt("tt1").unwrap());
        let hit = Meta { name: Some("Film".into()), ..Meta::default() };
        assert_eq!(d.meta_for(&id, t0, |_| None), Meta::default());
        assert_eq!(d.meta_for(&id, t0 + Duration::from_secs(5), |_| panic!("too soon")), Meta::default());
        assert_eq!(d.meta_for(&id, t0 + META_RETRY, |_| Some(hit.clone())), hit);
        assert_eq!(d.meta_for(&id, t0 + META_RETRY * 9, |_| panic!("cached")), hit);
    }
}
