//! webos-now-playing: report what is playing on this (rooted) LG webOS TV to Home Assistant.
//!
//! Runs on the TV as one static binary. Everything is read locally and read-only:
//!   - foreground app ............ luna applicationManager (via `luna-send`)
//!   - playing / paused .......... luna ACB service (any app, incl. Netflix)
//!   - per-app detectors ......... `src/apps/` (OPeN, NPO Start, YouTube, Plex, PlxNative, Nebula)
//!
//! No account tokens are read, stored or sent: only whitelisted fields are extracted from memory.
//! Changes are POSTed as JSON to a Home Assistant webhook (config.json) over built-in TLS 1.3.

mod apps;
mod http;
mod inspector;
mod platform;
mod playback;

use apps::{Detector, Poll};
use platform::ExeStat;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ------------------------------------------------------------------ config & logging

struct Config {
    webhook_url: String,
    interval: f64,
    heartbeat: f64,
    debug: bool,
    acb_uri: String,
}

/// `--config PATH`, else config.json next to the binary. The app keeps it outside its own
/// folder (/home/root/webos-now-playing) so app updates don't wipe the connection.
fn load_config(arg: Option<PathBuf>) -> Config {
    let path = arg.unwrap_or_else(|| {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
        exe.parent().map(|p| p.join("config.json")).unwrap_or_else(|| "config.json".into())
    });
    let v: Value = serde_json::from_slice(&fs::read(&path).unwrap_or_else(|e| {
        eprintln!("cannot read {}: {}", path.display(), e);
        std::process::exit(2)
    }))
    .expect("config.json is not valid JSON");
    Config {
        webhook_url: v["webhook_url"].as_str().expect("webhook_url missing").to_string(),
        interval: v["interval"].as_f64().unwrap_or(2.0),
        heartbeat: v["heartbeat"].as_f64().unwrap_or(30.0),
        debug: v["debug"].as_bool().unwrap_or(false),
        acb_uri: v["acb_uri"]
            .as_str()
            .unwrap_or("luna://com.webos.service.acb/getForegroundAppInfo")
            .to_string(),
    }
}

fn log(msg: &str) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    println!("{} {}", t, msg);
}

// ------------------------------------------------------------------ poller

struct Tv {
    cfg: Config,
    titles: HashMap<String, String>,
    detectors: Vec<Box<dyn Detector>>,
}

impl Tv {
    fn new(cfg: Config) -> Self {
        Self { cfg, titles: HashMap::new(), detectors: apps::detectors() }
    }

    fn app_title(&mut self, id: &str) -> String {
        if !self.titles.contains_key(id) {
            for (i, t) in platform::app_titles() {
                self.titles.insert(i, t);
            }
            self.titles.entry(id.to_string()).or_insert_with(|| id.to_string());
        }
        self.titles[id].clone()
    }

    fn snapshot(&mut self) -> Map<String, Value> {
        let app_id = platform::foreground_app_id();
        let app_name = app_id.as_deref().map(|id| self.app_title(id));
        let acb_uri = &self.cfg.acb_uri;
        let mut fetch_acb = || platform::acb_state(acb_uri);
        let mut poll = Poll::new(app_id.as_deref().unwrap_or(""), Instant::now(), &mut fetch_acb);
        let playback = apps::detect(&mut self.detectors, &mut poll);
        playback.to_snapshot(app_id.as_deref(), app_name.as_deref())
    }
}

// ------------------------------------------------------------------ webhook delivery

/// Push to a Home Assistant webhook on change, plus a heartbeat so the position stays fresh.
struct Webhook {
    url: String,
    heartbeat: Duration,
    sent: Option<Map<String, Value>>,
    sent_at: Instant,
    sent_position: Option<i64>,
}

/// How far the position may be from where Home Assistant counts it to be before it is sent anew.
const POSITION_JUMP: f64 = 4.0;

impl Webhook {
    fn new(cfg: &Config) -> Self {
        Self {
            url: cfg.webhook_url.clone(),
            heartbeat: Duration::from_secs_f64(cfg.heartbeat),
            sent: None,
            sent_at: Instant::now(),
            sent_position: None,
        }
    }

    fn update(&mut self, snap: &Map<String, Value>) {
        self.update_with(snap, Instant::now(), http::post_json);
    }

    fn update_with<F>(&mut self, snap: &Map<String, Value>, now: Instant, send: F)
    where
        F: FnOnce(&str, &Value) -> Result<(), String>,
    {
        let mut key = snap.clone();
        // Position alone only goes out with the heartbeat, unless it isn't where Home Assistant
        // counts it to be: first known, or after a seek.
        let position = key.remove("position").and_then(|p| p.as_i64());
        let elapsed = now.saturating_duration_since(self.sent_at);
        let counted = match snap.get("state").and_then(Value::as_str) {
            Some("playing") => elapsed.as_secs_f64(),
            _ => 0.0,
        };
        let jumped = match (self.sent_position, position) {
            (Some(was), Some(is)) => (is as f64 - was as f64 - counted).abs() > POSITION_JUMP,
            (was, is) => was.is_some() != is.is_some(),
        };
        let changed = self.sent.as_ref() != Some(&key);
        if !changed && !jumped && elapsed < self.heartbeat {
            return;
        }
        let payload = Value::Object(snap.clone());
        match send(&self.url, &payload) {
            Ok(()) => {
                if changed {
                    log(&format!("sent: {}", payload));
                }
                self.sent = Some(key);
                self.sent_at = now;
                self.sent_position = position;
            }
            Err(e) => log(&format!("send failed: {}", e)), // retried next cycle
        }
    }
}

// ------------------------------------------------------------------ self-restart on IPK update

const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const REPLACE_SETTLE: Duration = Duration::from_secs(5);
const UNINSTALL_GRACE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateAction {
    KeepRunning,
    Restart,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingUpdate {
    Replaced { stat: ExeStat, since: Instant },
    Removed { since: Instant },
}

/// Watches the binary on disk so Homebrew Channel IPK updates take effect automatically
/// without requiring a TV reboot or reopening the app.
struct UpdateWatcher {
    path: PathBuf,
    initial: ExeStat,
    last_check: Instant,
    pending: Option<PendingUpdate>,
}

impl UpdateWatcher {
    fn from_self(now: Instant) -> Option<Self> {
        let (path, initial) = platform::self_exe()?;
        Some(Self { path, initial, last_check: now, pending: None })
    }

    fn check(&mut self, now: Instant) -> UpdateAction {
        if now.saturating_duration_since(self.last_check) < UPDATE_CHECK_INTERVAL {
            return UpdateAction::KeepRunning;
        }
        self.last_check = now;
        let disk = platform::stat_exe(&self.path);
        let deleted = platform::self_exe_deleted();
        self.step(disk, deleted, now)
    }

    fn step(&mut self, disk: Option<ExeStat>, self_deleted: bool, now: Instant) -> UpdateAction {
        match disk {
            Some(st) if (st.dev, st.ino) == (self.initial.dev, self.initial.ino) && !self_deleted => {
                self.pending = None;
                UpdateAction::KeepRunning
            }
            Some(st) => {
                if let Some(PendingUpdate::Replaced { stat, since }) = self.pending {
                    if stat == st && st.executable && st.size > 0 && now.saturating_duration_since(since) >= REPLACE_SETTLE {
                        // Reset `since` in case execve fails and we need to retry later.
                        self.pending = Some(PendingUpdate::Replaced { stat: st, since: now });
                        return UpdateAction::Restart;
                    }
                }
                // Wait for the new binary's size/inode/mode to settle before exec'ing.
                if !matches!(self.pending, Some(PendingUpdate::Replaced { stat, .. }) if stat == st) {
                    self.pending = Some(PendingUpdate::Replaced { stat: st, since: now });
                }
                UpdateAction::KeepRunning
            }
            None => {
                if !self_deleted {
                    return UpdateAction::KeepRunning;
                }
                match self.pending {
                    Some(PendingUpdate::Removed { since }) if now.saturating_duration_since(since) >= UNINSTALL_GRACE => {
                        UpdateAction::Exit
                    }
                    Some(PendingUpdate::Removed { .. }) => UpdateAction::KeepRunning,
                    _ => {
                        self.pending = Some(PendingUpdate::Removed { since: now });
                        UpdateAction::KeepRunning
                    }
                }
            }
        }
    }
}

fn main() {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<String> = raw_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let once = args.iter().any(|a| a == "once");
    let config = args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    let cfg = load_config(config);
    let mut tv = Tv::new(cfg);

    if once {
        // Test mode: print one snapshot with timing, send nothing.
        let t = Instant::now();
        let s = tv.snapshot();
        println!("{}", serde_json::to_string_pretty(&Value::Object(s)).unwrap());
        eprintln!("snapshot took {} ms", t.elapsed().as_millis());
        return;
    }

    log(&format!("webos-now-playing started (interval {}s)", tv.cfg.interval));
    let mut out = Webhook::new(&tv.cfg);
    let mut last_diag = String::new();
    let mut watcher = UpdateWatcher::from_self(Instant::now());
    loop {
        let t0 = Instant::now();
        let snap = tv.snapshot();
        platform::diag("result", snap.get("state").and_then(Value::as_str).unwrap_or("?"));
        out.update(&snap);
        let diag = platform::take_diag();
        if diag != last_diag {
            log(&format!("diag: {}", diag));
            last_diag = diag;
        }
        if let Some(w) = watcher.as_mut() {
            match w.check(t0) {
                UpdateAction::KeepRunning => {}
                UpdateAction::Restart => {
                    log("binary updated, restarting");
                    let err = platform::exec_replace(&w.path, &raw_args);
                    log(&format!("restart failed: {}", err));
                }
                UpdateAction::Exit => {
                    log("binary removed, exiting");
                    return;
                }
            }
        }
        if tv.cfg.debug {
            log(&format!("cycle {} ms", t0.elapsed().as_millis()));
        }
        let wait = Duration::from_secs_f64(tv.cfg.interval).saturating_sub(t0.elapsed());
        std::thread::sleep(wait.max(Duration::from_millis(200)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn webhook_dedups_position_and_sends_on_change_heartbeat_or_retry() {
        let t0 = Instant::now();
        let mut wh = Webhook {
            url: "https://ha.local/api/webhook/test".into(),
            heartbeat: Duration::from_secs(30),
            sent: None,
            sent_at: t0,
            sent_position: None,
        };
        let mut sent = Vec::new();

        let s1 = map(json!({"app_id": "cdp-30", "state": "playing", "title": "A", "position": 10}));
        wh.update_with(&s1, t0, |_, body| {
            sent.push(body.clone());
            Ok(())
        });
        assert_eq!(sent.len(), 1);

        // Position-only change before heartbeat is skipped.
        let s2 = map(json!({"app_id": "cdp-30", "state": "playing", "title": "A", "position": 20}));
        wh.update_with(&s2, t0 + Duration::from_secs(10), |_, body| {
            sent.push(body.clone());
            Ok(())
        });
        assert_eq!(sent.len(), 1);

        // Heartbeat elapsed: sends fresh position.
        wh.update_with(&s2, t0 + Duration::from_secs(30), |_, body| {
            sent.push(body.clone());
            Ok(())
        });
        assert_eq!(sent.len(), 2);

        // Failed send does not mark snapshot as sent, so next cycle retries.
        let s3 = map(json!({"app_id": "cdp-30", "state": "paused", "title": "A", "position": 20}));
        wh.update_with(&s3, t0 + Duration::from_secs(32), |_, _| Err("offline".into()));
        assert_eq!(sent.len(), 2);
        wh.update_with(&s3, t0 + Duration::from_secs(34), |_, body| {
            sent.push(body.clone());
            Ok(())
        });
        assert_eq!(sent.len(), 3);

        // A seek goes out at once; standing still while paused doesn't.
        let s4 = map(json!({"app_id": "cdp-30", "state": "paused", "title": "A", "position": 300}));
        for secs in [36, 46] {
            wh.update_with(&s4, t0 + Duration::from_secs(secs), |_, body| {
                sent.push(body.clone());
                Ok(())
            });
        }
        assert_eq!(sent.len(), 4);
    }

    #[test]
    fn update_watcher_restarts_after_new_binary_settles_and_exits_on_uninstall() {
        let t0 = Instant::now();
        let orig = ExeStat { dev: 1, ino: 100, size: 2_900_000, executable: true };
        let mut w = UpdateWatcher {
            path: PathBuf::from("/app/nowplaying"),
            initial: orig,
            last_check: t0,
            pending: None,
        };

        // Unchanged binary: keep running.
        assert_eq!(w.step(Some(orig), false, t0 + Duration::from_secs(15)), UpdateAction::KeepRunning);

        // Mid-extract: non-executable or growing new inode does not trigger immediate restart.
        let partial = ExeStat { dev: 1, ino: 200, size: 500_000, executable: false };
        assert_eq!(w.step(Some(partial), true, t0 + Duration::from_secs(30)), UpdateAction::KeepRunning);

        // Finished extract + chmod: first observation records settle start, next settled check restarts.
        let ready = ExeStat { dev: 1, ino: 200, size: 2_990_000, executable: true };
        assert_eq!(w.step(Some(ready), true, t0 + Duration::from_secs(35)), UpdateAction::KeepRunning);
        assert_eq!(w.step(Some(ready), true, t0 + Duration::from_secs(39)), UpdateAction::KeepRunning);
        assert_eq!(w.step(Some(ready), true, t0 + Duration::from_secs(40)), UpdateAction::Restart);

        // Uninstalled: waits UNINSTALL_GRACE before exiting, ignores transient missing if not deleted.
        let mut w2 = UpdateWatcher {
            path: PathBuf::from("/app/nowplaying"),
            initial: orig,
            last_check: t0,
            pending: None,
        };
        assert_eq!(w2.step(None, false, t0 + Duration::from_secs(15)), UpdateAction::KeepRunning);
        assert_eq!(w2.step(None, true, t0 + Duration::from_secs(30)), UpdateAction::KeepRunning);
        assert_eq!(w2.step(None, true, t0 + Duration::from_secs(89)), UpdateAction::KeepRunning);
        assert_eq!(w2.step(None, true, t0 + Duration::from_secs(90)), UpdateAction::Exit);
    }
}
