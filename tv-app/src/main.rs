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
use serde_json::{Map, Value};
use std::collections::HashMap;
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
}

impl Webhook {
    fn new(cfg: &Config) -> Self {
        Self {
            url: cfg.webhook_url.clone(),
            heartbeat: Duration::from_secs_f64(cfg.heartbeat),
            sent: None,
            sent_at: Instant::now(),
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
        key.remove("position"); // position alone only goes out with the heartbeat
        let changed = self.sent.as_ref() != Some(&key);
        if !changed && now.saturating_duration_since(self.sent_at) < self.heartbeat {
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
            }
            Err(e) => log(&format!("send failed: {}", e)), // retried next cycle
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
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
    loop {
        let t0 = Instant::now();
        let snap = tv.snapshot();
        out.update(&snap);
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
    }
}
