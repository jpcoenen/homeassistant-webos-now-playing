# Supported apps & attributes

All apps populate the Home Assistant `media_player` entity (`state`, `app_id`, `app_name`) whenever the TV is on. When nothing is playing (`idle` or `off`), all media attributes are cleared.

## Attribute matrix

| Home Assistant attribute | YouTube | Plex | PlxNative | NPO Start | Nebula | Nuvio Legacy | Other apps |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `state` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| `app_id` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| `app_name` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| `media_title` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | app name |
| `media_content_type` | `video` | `episode` / `movie` / `music` / `video` | `episode` / `movie` / `music` / `video` | `episode` / `video` | `episode` / `video` | `episode` / `movie` | `video` |
| `media_artist` | ✓ (channel) | episodes | episodes | ✓ (series or channel) | ✓ (series or channel) | episodes | — |
| `media_series_title` | — | episodes | episodes | VOD series | episodic shows | episodes | — |
| `media_season` | — | episodes | episodes | VOD episodes | episodic shows | episodes | — |
| `media_episode` | — | episodes | episodes | VOD episodes | episodic shows | episodes | — |
| `media_content_id` | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | — |
| `entity_picture` | ✓ | — | — | ✓ | ✓ | ✓ | — |
| `media_position` (+ `_updated_at`) | VOD only | ✓ | ✓ | VOD only | ✓ | ✓ | — |
| `media_duration` | VOD only | ✓ | ✓ | VOD only | ✓ | ✓ | — |
| `subtitle` *(extra)* | — | — | — | ✓ | — | — | — |
| `channel` *(extra)* | ✓ | — | — | ✓ | ✓ | — | — |
| `year` *(extra)* | — | ✓ | ✓ | — | — | ✓ | — |
| `live` *(extra)* | ✓ | `false` | `false` | ✓ | `false` | `false` | — |

## Per-app notes

- **YouTube** (`youtube.leanback.v4`): reads the active video ID from Cobalt's heap, fetches public title/channel/duration/live metadata without account tokens, and uses the TV's hardware decoder timestamp for seek-accurate position (falling back to playback stats). `entity_picture` uses YouTube's public `hqdefault.jpg` thumbnail. On active livestreams `live` is `true` and position/duration are omitted.
- **Plex** (`cdp-30`): reads timeline reports (`playing`, `paused`, `buffering` → `playing`) and item metadata (`episode`, `movie`, `clip`, `track`) from the Plex web app renderer. `media_series_title`, `media_artist`, `media_season`, and `media_episode` are populated for episodes only.
- **PlxNative** (`com.beb.plxnative`, `.nightly`, `.debug`): reads playback state and `ratingKey` from PlxNative's local event log, item metadata from process memory, and live position from the hardware decoder. Live TV streams without a library `ratingKey` fall back to playing/paused state without item details.
- **NPO Start** (`npo`): reads `<player-metadata>`, `@npo/player`, and `NPOPlayerPage` via the local Chromium inspector (`127.0.0.1:9998`). Populates public `assets-start.npo.nl` artwork (programme image on VOD, channel logo on live), `media_content_id`, broadcaster/channel, and VOD series/season/episode details. On live streams `live` is `true` and position/duration are omitted.
- **Nebula** (`tv.nebula.webos`): reads the active `video_episode` ID and metadata from the Nebula renderer's V8 heap pages, play/pause state from ACB, and position from the hardware decoder. Episodic shows with a season/episode badge populate `media_series_title`, `media_season`, and `media_episode`; standalone videos set `media_artist` to the channel name.
- **Nuvio Legacy** (`space.nuvio.native.legacy`): reads playback points from Nuvio's own session log and the title ID from its saved progress (or from the log's Trakt/Simkl lines), and fetches public title, episode name, year and poster from Cinemeta without account tokens. Position and duration appear with the first saved point, up to about 30 s after playback starts; so does the title unless Trakt or Simkl is connected. IDs other than IMDb are reported without a title. Trailers and live channels report playing/paused only.
- **Any other app**: reports `app_id`, `app_name`, and `playing` / `paused` / `idle` from webOS's ACB media service (`media_title` falls back to `app_name` while active).
