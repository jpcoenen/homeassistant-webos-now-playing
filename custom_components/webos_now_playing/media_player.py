"""Media player entity showing what the TV is playing (read-only)."""

from __future__ import annotations

from datetime import timedelta
from typing import Any

from homeassistant.components.media_player import (
    MediaPlayerEntity,
    MediaPlayerEntityFeature,
    MediaPlayerState,
    MediaType,
)
from homeassistant.const import STATE_OFF, STATE_UNAVAILABLE
from homeassistant.core import Event, EventStateChangedData, HomeAssistant, callback
from homeassistant.helpers.dispatcher import async_dispatcher_connect
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback
from homeassistant.helpers.event import async_call_later, async_track_state_change_event
from homeassistant.util import dt as dt_util

from . import WebOSNowPlayingConfigEntry
from .const import signal_update

# The TV re-sends at least every 30 s while something plays; after this, treat it as stopped.
STALE_AFTER = timedelta(seconds=90)

STATES = {
    "playing": MediaPlayerState.PLAYING,
    "paused": MediaPlayerState.PAUSED,
    "idle": MediaPlayerState.IDLE,
    "off": MediaPlayerState.OFF,
}

MEDIA_TYPES = {"episode": MediaType.EPISODE, "movie": MediaType.MOVIE, "track": MediaType.MUSIC}


async def async_setup_entry(
    hass: HomeAssistant,
    entry: WebOSNowPlayingConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    async_add_entities([NowPlayingEntity(entry)])


class NowPlayingEntity(MediaPlayerEntity):
    """What's on the TV: title, series/channel, artwork, position and length."""

    _attr_has_entity_name = True
    _attr_name = "Now playing"
    _attr_icon = "mdi:television-play"
    _attr_should_poll = False
    _attr_supported_features = MediaPlayerEntityFeature(0)  # read-only (must be the flag type)
    _attr_media_image_remotely_accessible = True  # artwork URLs are public (YouTube thumbnails)

    def __init__(self, entry: WebOSNowPlayingConfigEntry) -> None:
        self._entry = entry
        self._tv_entity_id = entry.runtime_data.tv_entity_id
        self._attr_unique_id = f"{entry.entry_id}_now_playing"
        self._attr_device_info = entry.runtime_data.device_info
        self._attr_state = MediaPlayerState.IDLE
        self._extra: dict[str, Any] = {}
        self._cancel_stale: Any = None

    async def async_added_to_hass(self) -> None:
        self.async_on_remove(
            async_dispatcher_connect(self.hass, signal_update(self._entry.entry_id), self._handle_report)
        )
        self.async_on_remove(
            async_track_state_change_event(self.hass, [self._tv_entity_id], self._handle_tv_state)
        )
        self.async_on_remove(self._cancel_stale_timer)
        tv = self.hass.states.get(self._tv_entity_id)
        if tv is not None and tv.state in (STATE_OFF, STATE_UNAVAILABLE):
            self._clear(MediaPlayerState.OFF)

    @property
    def extra_state_attributes(self) -> dict[str, Any]:
        return self._extra

    # ---------------------------------------------------------------- updates

    @callback
    def _handle_report(self, d: dict[str, Any]) -> None:
        state = STATES.get(str(d.get("state")), MediaPlayerState.IDLE)
        tv = self.hass.states.get(self._tv_entity_id)
        if tv is not None and tv.state == STATE_OFF:
            state = MediaPlayerState.OFF  # a late report must not wake a TV that HA sees as off
        if state in (MediaPlayerState.IDLE, MediaPlayerState.OFF):
            self._clear(state)
            self._attr_app_id = d.get("app_id") if state == MediaPlayerState.IDLE else None
            self._attr_app_name = d.get("app") if state == MediaPlayerState.IDLE else None
            self.async_write_ha_state()
            return

        self._attr_state = state
        self._attr_app_id = d.get("app_id")
        self._attr_app_name = d.get("app")
        self._attr_media_title = d.get("title") or d.get("app")
        series = d.get("series")
        self._attr_media_series_title = series
        self._attr_media_artist = series or d.get("channel")
        self._attr_media_season = _str(d.get("season"))
        self._attr_media_episode = _str(d.get("episode"))
        self._attr_media_content_id = _str(d.get("content_id"))
        self._attr_media_content_type = MEDIA_TYPES.get(
            d.get("media_type"), MediaType.EPISODE if d.get("season") else MediaType.VIDEO
        )
        self._attr_media_image_url = d.get("picture")
        self._attr_media_duration = _int(d.get("duration"))
        position = _int(d.get("position"))
        self._attr_media_position = position
        self._attr_media_position_updated_at = dt_util.utcnow() if position is not None else None
        self._extra = {
            k: d[k] for k in ("subtitle", "channel", "year", "live") if d.get(k) not in (None, "")
        }
        self._arm_stale_timer()
        self.async_write_ha_state()

    @callback
    def _handle_tv_state(self, event: Event[EventStateChangedData]) -> None:
        new = event.data["new_state"]
        if new is not None and new.state in (STATE_OFF, STATE_UNAVAILABLE):
            self._clear(MediaPlayerState.OFF)
            self.async_write_ha_state()
        elif self._attr_state == MediaPlayerState.OFF and new is not None:
            self._clear(MediaPlayerState.IDLE)  # TV back on: idle until the first report
            self.async_write_ha_state()

    @callback
    def _clear(self, state: MediaPlayerState) -> None:
        self._cancel_stale_timer()
        self._attr_state = state
        for attr in ("media_title", "media_artist", "media_series_title", "media_season",
                     "media_episode", "media_content_id", "media_content_type", "media_image_url",
                     "media_duration", "media_position", "media_position_updated_at"):
            setattr(self, f"_attr_{attr}", None)
        if state == MediaPlayerState.OFF:
            self._attr_app_id = None
            self._attr_app_name = None
        self._extra = {}

    @callback
    def _arm_stale_timer(self) -> None:
        self._cancel_stale_timer()

        @callback
        def _stale(_now: Any) -> None:
            self._cancel_stale = None
            self._clear(MediaPlayerState.IDLE)
            self.async_write_ha_state()

        self._cancel_stale = async_call_later(self.hass, STALE_AFTER, _stale)

    @callback
    def _cancel_stale_timer(self) -> None:
        if self._cancel_stale is not None:
            self._cancel_stale()
            self._cancel_stale = None


def _int(v: Any) -> int | None:
    try:
        return int(v) if v is not None else None
    except (TypeError, ValueError):
        return None


def _str(v: Any) -> str | None:
    return str(v) if v not in (None, "") else None
