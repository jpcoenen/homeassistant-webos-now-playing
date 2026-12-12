use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PlayState {
    #[default]
    Idle,
    Playing,
    Paused,
}

impl PlayState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PlayState::Idle => "idle",
            PlayState::Playing => "playing",
            PlayState::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Playback {
    pub state: PlayState,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub series: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub channel: Option<String>,
    pub content_id: Option<String>,
    pub picture: Option<String>,
    pub position: Option<i64>,
    pub duration: Option<i64>,
    pub media_type: Option<String>,
    pub year: Option<i64>,
    pub live: Option<bool>,
}

impl Playback {
    pub(crate) fn new(state: PlayState) -> Self {
        Self { state, ..Self::default() }
    }

    pub(crate) fn idle() -> Self {
        Self::new(PlayState::Idle)
    }

    /// Build the flat JSON payload expected by Home Assistant (`webos_now_playing`) and `app.js`.
    pub(crate) fn to_snapshot(&self, app_id: Option<&str>, app_name: Option<&str>) -> Map<String, Value> {
        let mut snap = Map::new();
        let app_id = app_id.filter(|s| !s.is_empty());
        let app_name = app_id.and(app_name);
        snap.insert("app_id".into(), app_id.map_or(Value::Null, |s| json!(s)));
        snap.insert("app".into(), app_name.map_or(Value::Null, |s| json!(s)));
        snap.insert("state".into(), json!(self.state.as_str()));

        // Nothing playing: never leak stale metadata fields.
        if self.state == PlayState::Idle {
            return snap;
        }

        insert_opt(&mut snap, "title", self.title.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "subtitle", self.subtitle.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "series", self.series.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "season", self.season.map(|v| json!(v)));
        insert_opt(&mut snap, "episode", self.episode.map(|v| json!(v)));
        insert_opt(&mut snap, "channel", self.channel.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "content_id", self.content_id.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "picture", self.picture.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "position", self.position.map(|v| json!(v)));
        insert_opt(&mut snap, "duration", self.duration.map(|v| json!(v)));
        insert_opt(&mut snap, "media_type", self.media_type.as_deref().map(|v| json!(v)));
        insert_opt(&mut snap, "year", self.year.map(|v| json!(v)));
        insert_opt(&mut snap, "live", self.live.map(|v| json!(v)));
        snap
    }
}

fn insert_opt(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(v) = value {
        map.insert(key.into(), v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idle_snapshot_omits_details_even_when_set() {
        let pb = Playback {
            state: PlayState::Idle,
            title: Some("Stale Title".into()),
            position: Some(42),
            live: Some(true),
            ..Playback::default()
        };
        let snap = Value::Object(pb.to_snapshot(Some("cdp-30"), Some("Plex")));
        assert_eq!(
            snap,
            json!({
                "app_id": "cdp-30",
                "app": "Plex",
                "state": "idle",
            })
        );
    }

    #[test]
    fn unknown_foreground_app_emits_explicit_nulls() {
        let snap = Value::Object(Playback::idle().to_snapshot(None, None));
        assert_eq!(
            snap,
            json!({
                "app_id": null,
                "app": null,
                "state": "idle",
            })
        );

        let empty_id = Value::Object(Playback::idle().to_snapshot(Some(""), Some("Ignored")));
        assert_eq!(empty_id, snap);
    }

    #[test]
    fn playing_snapshot_keeps_zero_and_false_and_omits_none() {
        let pb = Playback {
            state: PlayState::Playing,
            title: Some("Journaal".into()),
            position: Some(0),
            live: Some(false),
            ..Playback::default()
        };
        let snap = Value::Object(pb.to_snapshot(Some("dev.homebrew.npotv"), Some("OPeN")));
        assert_eq!(
            snap,
            json!({
                "app_id": "dev.homebrew.npotv",
                "app": "OPeN",
                "state": "playing",
                "title": "Journaal",
                "position": 0,
                "live": false,
            })
        );
    }
}
