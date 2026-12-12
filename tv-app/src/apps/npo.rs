//! Official NPO Start (`npo`) detector.
//!
//! Reads the active `@npo/player` and `<player-metadata>` WebComponent through the TV's
//! local Chromium remote inspector (`127.0.0.1:9998`, URL `https://smarttv.npoplayer.nl/`).

use crate::apps::{Detector, Poll};
use crate::inspector;
use crate::playback::{PlayState, Playback};
use regex::Regex;
use serde_json::Value;

const APP_ID: &str = "npo";
const INSPECTOR_PORT: u16 = 9998;
const INSPECTOR_URL_MATCH: &str = "npoplayer";

// Uses `getElementsByTagName` because NPO Start runs ShadyDOM, which hides shadow elements
// from `document.querySelector`.
const PLAYER_EXPR: &str = r#"(function(){
var pms=document.getElementsByTagName('player-metadata');
var pm=pms.length?pms[pms.length-1]:null;
var p=pm&&pm._player;
var v=p&&!p.isDestroyed&&p.getCurrentMediaElement?p.getCurrentMediaElement():null;
var meta=pm&&pm._metadata&&pm._metadata.metadata?pm._metadata.metadata():null;
var sld=p&&p.getStreamLoadingData?p.getStreamLoadingData():null;
var t=v&&v.currentSrc?(p&&p.getCurrentTime?p.getCurrentTime():v.currentTime):null;
var d=v&&v.currentSrc?(p&&p.getDuration?p.getDuration():v.duration):null;
return JSON.stringify({
  title:(pm&&pm.metadataTitle)||(meta&&meta.title)||null,
  sub:(pm&&pm.metadataSubtitle)||(meta&&meta.subtitle)||null,
  live:!!((p&&p.isLive&&p.isLive())||(sld&&sld.isLiveStream)||(d===Infinity)),
  state:p&&p.state?p.state.mediaState:null,
  video:v&&v.currentSrc?{paused:!!v.paused,ended:!!v.ended,t:t,d:d}:null
});})()"#;

pub(crate) struct Npo {
    episode_re: Regex,
}

impl Npo {
    pub(crate) fn new() -> Self {
        Self { episode_re: Regex::new(r"(?:S|Seizoen\s+)(\d+)\D+(?:Afl\.?|Aflevering)\s*(\d+)").unwrap() }
    }

    fn parse_overlay(&self, r: &Value) -> Playback {
        let v = &r["video"];
        if v.is_null() || v["ended"] == true {
            return Playback::idle();
        }
        let state = if v["paused"] == true || r["state"].as_str() == Some("pause") {
            PlayState::Paused
        } else {
            PlayState::Playing
        };

        let raw_t = v["t"].as_f64();
        let raw_d = v["d"].as_f64();
        // NPO's live DVR streams can report isLive=false while exposing Unix epoch time (>= 1e9)
        // and a 2^32 sentinel duration (>= 1e7). Treat both as live and omit bogus timing.
        let is_live = r["live"] == true
            || raw_d.is_some_and(|d| !d.is_finite() || d >= 1e7)
            || raw_t.is_some_and(|t| t >= 1e9);

        let mut pb = Playback {
            state,
            title: r["title"].as_str().filter(|s| !s.is_empty()).map(String::from),
            subtitle: r["sub"].as_str().filter(|s| !s.is_empty()).map(String::from),
            live: Some(is_live),
            ..Playback::default()
        };
        if !is_live {
            let pos = raw_t.filter(|t| t.is_finite() && *t >= 0.0 && *t < 1e7).unwrap_or(0.0);
            pb.position = Some(pos as i64);
            if let Some(d) = raw_d.filter(|d| d.is_finite() && *d >= 0.0 && *d < 1e7) {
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
        .find(|p| p["url"].as_str().unwrap_or("").contains(INSPECTOR_URL_MATCH))?["webSocketDebuggerUrl"]
        .as_str()
}

impl Detector for Npo {
    fn matches(&self, app_id: &str) -> bool {
        app_id == APP_ID
    }

    fn read(&mut self, _poll: &mut Poll<'_>) -> Option<Playback> {
        let pages: Value = serde_json::from_slice(&inspector::http_get_local(INSPECTOR_PORT, "/json")?).ok()?;
        let ws_url = find_page_ws_url(&pages)?;
        let raw = inspector::ws_eval(ws_url, PLAYER_EXPR)?;
        let overlay: Value = serde_json::from_str(&raw).ok()?;
        Some(self.parse_overlay(&overlay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_only_npo_app_id() {
        let d = Npo::new();
        assert!(d.matches("npo"));
        assert!(!d.matches("dev.homebrew.npotv"));
    }

    #[test]
    fn finds_npo_inspector_target() {
        let pages = json!([
            {"url": "file:///media/developer/apps/usr/palm/applications/tld.my.customlauncher/index.html", "webSocketDebuggerUrl": "ws://127.0.0.1:9998/1"},
            {"url": "https://smarttv.npoplayer.nl/", "webSocketDebuggerUrl": "ws://127.0.0.1:9998/2"}
        ]);
        assert_eq!(find_page_ws_url(&pages), Some("ws://127.0.0.1:9998/2"));
        assert_eq!(find_page_ws_url(&json!([])), None);
    }

    #[test]
    fn parses_vod_playback_and_snapshot() {
        let d = Npo::new();
        let pb = d.parse_overlay(&json!({
            "title": "Makkelijk in de omgang",
            "sub": "1u 26m, Lisa Ostermann",
            "live": false,
            "state": "play",
            "video": {"paused": false, "ended": false, "t": 152.12, "d": 5136.8}
        }));
        assert_eq!(
            Value::Object(pb.to_snapshot(Some(APP_ID), Some("NPO Start"))),
            json!({
                "app_id": "npo",
                "app": "NPO Start",
                "state": "playing",
                "title": "Makkelijk in de omgang",
                "subtitle": "1u 26m, Lisa Ostermann",
                "position": 152,
                "duration": 5136,
                "live": false,
            })
        );
    }

    #[test]
    fn parses_live_dvr_sentinel_and_explicit_live_without_timing() {
        let d = Npo::new();
        // Observed on live NPO 1 when @npo/player reports isLive=false with epoch t and 2^32 d.
        let dvr = d.parse_overlay(&json!({
            "title": "NPO 1",
            "sub": "Live programmering",
            "live": false,
            "state": "play",
            "video": {"paused": false, "ended": false, "t": 1797092163.84, "d": 4294967296.0}
        }));
        assert_eq!(
            Value::Object(dvr.to_snapshot(Some(APP_ID), Some("NPO Start"))),
            json!({
                "app_id": "npo",
                "app": "NPO Start",
                "state": "playing",
                "title": "NPO 1",
                "subtitle": "Live programmering",
                "live": true,
            })
        );

        let explicit = d.parse_overlay(&json!({
            "title": "NPO 2",
            "sub": "NOS Journaal",
            "live": true,
            "state": "pause",
            "video": {"paused": true, "ended": false, "t": 120.0, "d": 1800.0}
        }));
        assert_eq!(explicit.state, PlayState::Paused);
        assert_eq!(explicit.live, Some(true));
        assert_eq!(explicit.position, None);
        assert_eq!(explicit.duration, None);
    }

    #[test]
    fn parses_dutch_season_and_episode_and_handles_idle() {
        let d = Npo::new();
        let short_form = d.parse_overlay(&json!({
            "title": "Oogappels",
            "sub": "S6 · Afl. 4 - De uitslag",
            "live": false,
            "state": "play",
            "video": {"paused": false, "ended": false, "t": 30.0, "d": 2700.0}
        }));
        assert_eq!(short_form.season, Some(6));
        assert_eq!(short_form.episode, Some(4));

        let long_form = d.parse_overlay(&json!({
            "title": "Oogappels",
            "sub": "Seizoen 6, Aflevering 4",
            "live": false,
            "state": "play",
            "video": {"paused": false, "ended": false, "t": 30.0, "d": 2700.0}
        }));
        assert_eq!(long_form.season, Some(6));
        assert_eq!(long_form.episode, Some(4));

        assert_eq!(d.parse_overlay(&json!({"title": null, "sub": null, "live": false, "video": null})), Playback::idle());
        assert_eq!(
            d.parse_overlay(&json!({"title": "X", "sub": null, "live": false, "video": {"paused": false, "ended": true, "t": 10.0, "d": 10.0}})),
            Playback::idle()
        );
    }
}
