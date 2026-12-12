//! Official NPO Start (`npo`) detector.
//!
//! Reads the active `@npo/player`, `<player-metadata>`, and `NPOPlayerPage` state through the
//! TV's local Chromium remote inspector (`127.0.0.1:9998`, URL `https://smarttv.npoplayer.nl/`).

use crate::apps::{Detector, Poll};
use crate::inspector;
use crate::playback::{PlayState, Playback};
use regex::Regex;
use serde_json::Value;
use std::time::{Duration, Instant};

const APP_ID: &str = "npo";
const INSPECTOR_PORT: u16 = 9998;
const INSPECTOR_URL_MATCH: &str = "npoplayer";
const STALE_GRACE: Duration = Duration::from_secs(10);

// Uses `getElementsByTagName` because NPO Start runs ShadyDOM, which hides shadow elements
// from `document.querySelector`.
const PLAYER_EXPR: &str = r#"(function(){
var pms=document.getElementsByTagName('player-metadata');
var pm=pms.length?pms[pms.length-1]:null;
var p=pm&&pm._player;
var v=p&&!p.isDestroyed&&p.getCurrentMediaElement?p.getCurrentMediaElement():null;
var meta=pm&&pm._metadata&&pm._metadata.metadata?pm._metadata.metadata():null;
var sld=p&&p.getStreamLoadingData?p.getStreamLoadingData():null;
var psds=document.getElementsByTagName('page-stack-display');
var pp=null;
for(var i=psds.length-1;i>=0;i--){
  var pg=psds[i]._pageChange&&psds[i]._pageChange.page;
  if(pg&&(pg.programDetails||pg.liveChannels)){pp=pg;break;}
}
var pd=pp&&pp.programDetails;
var ch=null;
if(pd&&pd.slug&&pp.liveChannels&&pp.liveChannels.length){
  for(var j=0;j<pp.liveChannels.length;j++){
    var c=pp.liveChannels[j];
    if(c&&c.livestream&&c.livestream.slug===pd.slug){ch=c;break;}
  }
}
var pic=null;
if(pd&&pd.images&&pd.images.length){
  for(var k=0;k<pd.images.length;k++){
    var im=pd.images[k];
    if(im&&im.url){pic=im.url;if(im.location==='PLAYER')break;}
  }
}
if(!pic&&ch&&ch.image)pic=ch.image;
var t=v&&v.currentSrc?(p&&p.getCurrentTime?p.getCurrentTime():v.currentTime):null;
var d=v&&v.currentSrc?(p&&p.getDuration?p.getDuration():v.duration):null;
var tagLive=!!(pp&&pp.npoTagPageContext&&pp.npoTagPageContext.chapter_1==='live');
return JSON.stringify({
  title:(pm&&pm.metadataTitle)||(meta&&meta.title)||(pd&&pd.title)||(ch&&ch.livestream&&ch.livestream.title)||null,
  sub:(pm&&pm.metadataSubtitle)||(meta&&meta.subtitle)||null,
  live:!!((p&&p.isLive&&p.isLive())||(sld&&sld.isLiveStream)||tagLive||ch||(d===Infinity)),
  state:p&&p.state?p.state.mediaState:null,
  picture:pic,
  content_id:(pd&&pd.productId)||(ch&&ch.externalId)||null,
  series:(pd&&pd.series&&pd.series.title)||null,
  season:(pd&&pd.season&&pd.season.seasonKey)||null,
  episode:(pd&&pd.programKey)||null,
  channel:(ch&&ch.livestream&&ch.livestream.title)||(pd&&pd.broadcasters&&pd.broadcasters[0]&&pd.broadcasters[0].name)||null,
  video:v&&v.currentSrc?{paused:!!v.paused,ended:!!v.ended,t:t,d:d}:null
});})()"#;

pub(crate) struct Npo {
    episode_re: Regex,
    last: Option<(Playback, Instant)>,
}

impl Npo {
    pub(crate) fn new() -> Self {
        Self {
            episode_re: Regex::new(r"(?:S|Seizoen\s+)(\d+)\D+(?:Afl\.?|Aflevering)\s*(\d+)").unwrap(),
            last: None,
        }
    }

    fn resolve(&mut self, reading: Option<Playback>, acb: Option<PlayState>, now: Instant) -> Option<Playback> {
        if let Some(pb) = reading {
            if pb.state == PlayState::Idle {
                self.last = None;
            } else {
                self.last = Some((pb.clone(), now));
            }
            return Some(pb);
        }
        // NPO Start's Polymer/ShadyDOM renderer can occasionally stall JS evaluation for a few
        // seconds. Hold the last active reading briefly (non-sliding) while ACB confirms playback
        // is still active so Home Assistant doesn't flicker metadata away.
        let (cached, at) = self.last.as_ref()?;
        if now.saturating_duration_since(*at) >= STALE_GRACE {
            self.last = None;
            return None;
        }
        let state = acb?;
        if state == PlayState::Idle {
            self.last = None;
            return None;
        }
        let mut pb = cached.clone();
        if cached.state == PlayState::Playing && state == PlayState::Playing {
            if let Some(pos) = pb.position {
                let mut next = pos.saturating_add(now.saturating_duration_since(*at).as_secs() as i64);
                if let Some(dur) = pb.duration {
                    next = next.min(dur);
                }
                pb.position = Some(next);
            }
        }
        pb.state = state;
        Some(pb)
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
            title: non_empty(&r["title"]),
            subtitle: non_empty(&r["sub"]),
            series: non_empty(&r["series"]),
            season: parse_opt_int(&r["season"]),
            episode: parse_opt_int(&r["episode"]),
            channel: non_empty(&r["channel"]),
            content_id: non_empty(&r["content_id"]),
            picture: r["picture"].as_str().and_then(clean_npo_picture),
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
        if pb.season.is_none() || pb.episode.is_none() {
            if let Some(c) = pb.subtitle.as_deref().and_then(|s| self.episode_re.captures(s)) {
                pb.season = pb.season.or_else(|| c[1].parse::<i64>().ok());
                pb.episode = pb.episode.or_else(|| c[2].parse::<i64>().ok());
            }
        }
        pb
    }
}

fn non_empty(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn parse_opt_int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.trim().parse::<i64>().ok())
}

/// Whitelist public NPO artwork hosts and strip any query string or fragment.
fn clean_npo_picture(raw: &str) -> Option<String> {
    let base = raw.split(['?', '#']).next()?;
    let rest = base
        .strip_prefix("https://assets-start.npo.nl/")
        .or_else(|| base.strip_prefix("https://images.npo.nl/"))?;
    if !rest.is_empty()
        && rest.len() <= 200
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
    {
        Some(base.to_string())
    } else {
        None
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

    fn read(&mut self, poll: &mut Poll<'_>) -> Option<Playback> {
        let reading = inspector::http_get_local(INSPECTOR_PORT, "/json")
            .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
            .and_then(|pages| {
                let ws_url = find_page_ws_url(&pages)?;
                let raw = inspector::ws_eval(ws_url, PLAYER_EXPR)?;
                let overlay: Value = serde_json::from_str(&raw).ok()?;
                Some(self.parse_overlay(&overlay))
            });
        let acb = if reading.is_none() && self.last.is_some() { poll.acb_state() } else { None };
        self.resolve(reading, acb, poll.now)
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
    fn parses_vod_playback_with_program_details_and_strips_image_query() {
        let d = Npo::new();
        let pb = d.parse_overlay(&json!({
            "title": "Makkelijk in de omgang",
            "sub": "1u 26m, Lisa Ostermann",
            "live": false,
            "state": "play",
            "picture": "https://assets-start.npo.nl/resources/2025/12/19/25f97a9c-f086-4c9b-a7d6-b6194d6c3a00.jpg?dimensions=1920x1080&resize_fit_method=cover",
            "content_id": "BV_101413846",
            "series": "Lisa Ostermann",
            "season": "1",
            "episode": "2",
            "channel": "BNNVARA",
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
                "series": "Lisa Ostermann",
                "season": 1,
                "episode": 2,
                "channel": "BNNVARA",
                "content_id": "BV_101413846",
                "picture": "https://assets-start.npo.nl/resources/2025/12/19/25f97a9c-f086-4c9b-a7d6-b6194d6c3a00.jpg",
                "position": 152,
                "duration": 5136,
                "live": false,
            })
        );
    }

    #[test]
    fn parses_live_dvr_sentinel_and_live_channel_picture_without_timing() {
        let d = Npo::new();
        let dvr = d.parse_overlay(&json!({
            "title": "NPO 2",
            "sub": "Live programmering",
            "live": false,
            "state": "play",
            "picture": "https://assets-start.npo.nl/channels/v4/npo2.svg",
            "content_id": "LI_NL2_4188105",
            "channel": "NPO 2",
            "video": {"paused": false, "ended": false, "t": 1797092163.84, "d": 4294967296.0}
        }));
        assert_eq!(
            Value::Object(dvr.to_snapshot(Some(APP_ID), Some("NPO Start"))),
            json!({
                "app_id": "npo",
                "app": "NPO Start",
                "state": "playing",
                "title": "NPO 2",
                "subtitle": "Live programmering",
                "channel": "NPO 2",
                "content_id": "LI_NL2_4188105",
                "picture": "https://assets-start.npo.nl/channels/v4/npo2.svg",
                "live": true,
            })
        );

        let explicit = d.parse_overlay(&json!({
            "title": "NPO 2",
            "sub": "NOS Journaal",
            "live": true,
            "state": "pause",
            "picture": "https://evil.example/img.jpg",
            "video": {"paused": true, "ended": false, "t": 120.0, "d": 1800.0}
        }));
        assert_eq!(explicit.state, PlayState::Paused);
        assert_eq!(explicit.live, Some(true));
        assert_eq!(explicit.picture, None); // non-NPO host rejected
        assert_eq!(explicit.position, None);
        assert_eq!(explicit.duration, None);
    }

    #[test]
    fn falls_back_to_dutch_subtitle_season_episode_and_handles_idle() {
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

    #[test]
    fn resolve_holds_metadata_across_brief_inspector_stalls_and_expires_non_sliding() {
        let mut d = Npo::new();
        let t0 = Instant::now();
        let active = Playback {
            state: PlayState::Playing,
            title: Some("Show".into()),
            picture: Some("https://assets-start.npo.nl/resources/a.jpg".into()),
            position: Some(98),
            duration: Some(100),
            live: Some(false),
            ..Playback::default()
        };

        assert_eq!(d.resolve(Some(active.clone()), None, t0), Some(active.clone()));

        // Transient stall within grace: keeps metadata, advances & clamps VOD position.
        let held = d.resolve(None, Some(PlayState::Playing), t0 + Duration::from_secs(4)).unwrap();
        assert_eq!(held.title.as_deref(), Some("Show"));
        assert_eq!(held.position, Some(100));

        // ACB paused during stall reflects paused state without advancing position.
        let paused = d.resolve(None, Some(PlayState::Paused), t0 + Duration::from_secs(6)).unwrap();
        assert_eq!(paused.state, PlayState::Paused);
        assert_eq!(paused.position, Some(98));

        // Grace window is non-sliding: expires at t0 + 10s.
        assert_eq!(d.resolve(None, Some(PlayState::Playing), t0 + Duration::from_secs(10)), None);

        // ACB idle clears cache immediately.
        assert_eq!(d.resolve(Some(active), None, t0 + Duration::from_secs(12)), Some(Playback {
            state: PlayState::Playing,
            title: Some("Show".into()),
            picture: Some("https://assets-start.npo.nl/resources/a.jpg".into()),
            position: Some(98),
            duration: Some(100),
            live: Some(false),
            ..Playback::default()
        }));
        assert_eq!(d.resolve(None, Some(PlayState::Idle), t0 + Duration::from_secs(13)), None);
        assert_eq!(d.resolve(None, Some(PlayState::Playing), t0 + Duration::from_secs(14)), None);
    }
}
