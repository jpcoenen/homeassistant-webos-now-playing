//! OPeN (`dev.homebrew.npotv`) detector.
//!
//! Reads the player overlay DOM through the TV's local Chromium remote inspector (`127.0.0.1:9998`).

use crate::apps::{Detector, Poll};
use crate::inspector;
use crate::playback::{PlayState, Playback};
use regex::Regex;
use serde_json::Value;

const APP_ID: &str = "dev.homebrew.npotv";
const INSPECTOR_PORT: u16 = 9998;

const OVERLAY_EXPR: &str = r#"(function(){var q=function(s){var e=document.querySelector(s);return e?e.textContent:null;};
var v=document.querySelector('video');var live=document.querySelector('.p-live');
return JSON.stringify({title:q('.p-title'),sub:q('.p-sub'),live:!!(live&&live.offsetParent),
video:v&&v.currentSrc?{paused:v.paused,ended:v.ended,t:v.currentTime,d:v.duration}:null});})()"#;

pub(crate) struct Open {
    episode_re: Regex,
}

impl Open {
    pub(crate) fn new() -> Self {
        Self { episode_re: Regex::new(r"S(\d+)\D+Afl\. (\d+)").unwrap() }
    }

    fn parse_overlay(&self, r: &Value) -> Playback {
        let v = &r["video"];
        if v.is_null() || v["ended"] == true {
            return Playback::idle();
        }
        let state = if v["paused"] == true { PlayState::Paused } else { PlayState::Playing };
        let live = r["live"].as_bool();
        let mut pb = Playback {
            state,
            title: r["title"].as_str().map(String::from),
            subtitle: r["sub"].as_str().map(String::from),
            live,
            ..Playback::default()
        };
        if live != Some(true) {
            let pos = v["t"].as_f64().filter(|t| t.is_finite() && *t >= 0.0).unwrap_or(0.0);
            pb.position = Some(pos as i64);
            if let Some(d) = v["d"].as_f64().filter(|d| d.is_finite() && *d >= 0.0 && *d < 1e7) {
                pb.duration = Some(d as i64);
            }
        }
        if let Some(c) = pb.subtitle.as_deref().and_then(|s| self.episode_re.captures(s)) {
            pb.season = c[1].parse::<i64>().ok();
            pb.episode = c[2].parse::<i64>().ok();
        }
        pb
    }
}

fn find_page_ws_url(pages: &Value) -> Option<&str> {
    pages
        .as_array()?
        .iter()
        .find(|p| p["url"].as_str().unwrap_or("").contains(APP_ID))?
        ["webSocketDebuggerUrl"]
        .as_str()
}

impl Detector for Open {
    fn matches(&self, app_id: &str) -> bool {
        app_id == APP_ID
    }

    fn read(&mut self, _poll: &mut Poll<'_>) -> Option<Playback> {
        let pages: Value = serde_json::from_slice(&inspector::http_get_local(INSPECTOR_PORT, "/json")?).ok()?;
        let ws_url = find_page_ws_url(&pages)?;
        let raw = inspector::ws_eval(ws_url, OVERLAY_EXPR)?;
        let overlay: Value = serde_json::from_str(&raw).ok()?;
        Some(self.parse_overlay(&overlay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_only_open_app_id() {
        let d = Open::new();
        assert!(d.matches("dev.homebrew.npotv"));
        assert!(!d.matches("youtube.leanback.v4"));
    }

    #[test]
    fn finds_open_inspector_target() {
        let pages = json!([
            {"url": "file:///usr/palm/applications/other/index.html", "webSocketDebuggerUrl": "ws://127.0.0.1:9998/1"},
            {"url": "file:///media/developer/apps/usr/palm/applications/dev.homebrew.npotv/index.html", "webSocketDebuggerUrl": "ws://127.0.0.1:9998/2"}
        ]);
        assert_eq!(find_page_ws_url(&pages), Some("ws://127.0.0.1:9998/2"));
        assert_eq!(find_page_ws_url(&json!([])), None);
    }

    #[test]
    fn parses_vod_episode_and_serializes_expected_snapshot() {
        let d = Open::new();
        let pb = d.parse_overlay(&json!({
            "title": "Wie is de Mol?",
            "sub": "S24 · Afl. 3 - De opdracht",
            "live": false,
            "video": {"paused": true, "ended": false, "t": 123.9, "d": 3600.4}
        }));
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_ID), Some("OPeN"))),
            json!({
                "app_id": "dev.homebrew.npotv",
                "app": "OPeN",
                "state": "paused",
                "title": "Wie is de Mol?",
                "subtitle": "S24 · Afl. 3 - De opdracht",
                "season": 24,
                "episode": 3,
                "position": 123,
                "duration": 3600,
                "live": false,
            })
        );
    }

    #[test]
    fn parses_live_stream_without_position_or_duration() {
        let d = Open::new();
        let pb = d.parse_overlay(&json!({
            "title": "NPO 1",
            "sub": "NOS Journaal",
            "live": true,
            "video": {"paused": false, "ended": false, "t": 500.0, "d": 1e9}
        }));
        assert_eq!(pb.state, PlayState::Playing);
        assert_eq!(pb.live, Some(true));
        assert_eq!(pb.position, None);
        assert_eq!(pb.duration, None);
        assert_eq!(pb.season, None);
        assert_eq!(pb.episode, None);
    }

    #[test]
    fn ignores_invalid_duration_and_treats_missing_or_ended_video_as_idle() {
        let d = Open::new();
        assert_eq!(d.parse_overlay(&json!({"title": "X", "sub": null, "live": false, "video": null})), Playback::idle());
        assert_eq!(
            d.parse_overlay(&json!({"title": "X", "sub": null, "live": false, "video": {"paused": false, "ended": true, "t": 10.0, "d": 10.0}})),
            Playback::idle()
        );

        let huge_dur = d.parse_overlay(&json!({
            "title": "Stream",
            "sub": null,
            "live": false,
            "video": {"paused": false, "ended": false, "t": -5.0, "d": 2e7}
        }));
        assert_eq!(huge_dur.position, Some(0));
        assert_eq!(huge_dur.duration, None);
    }
}
