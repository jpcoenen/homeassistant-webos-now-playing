"""webOS Now Playing: shows what a rooted LG webOS TV is playing, reported by its webOS Now Playing app.

The TV pushes JSON reports to a webhook; entities are linked to the TV's existing device (matched
by its network connections), so they appear on the LG webOS device page.
"""

from __future__ import annotations

from dataclasses import dataclass
from http import HTTPStatus
import logging

from aiohttp import web

from homeassistant.components import webhook
from homeassistant.config_entries import ConfigEntry
from homeassistant.const import Platform
from homeassistant.core import HomeAssistant
from homeassistant.exceptions import ConfigEntryNotReady
from homeassistant.helpers import device_registry as dr, entity_registry as er
from homeassistant.helpers.device_registry import DeviceInfo
from homeassistant.helpers.dispatcher import async_dispatcher_send

from .const import CONF_TV_ENTITY, CONF_WEBHOOK_ID, DOMAIN, signal_update

_LOGGER = logging.getLogger(__name__)

PLATFORMS: list[Platform] = [Platform.MEDIA_PLAYER, Platform.BUTTON]


@dataclass
class WebOSNowPlayingData:
    """Runtime data for one TV."""

    tv_entity_id: str
    webhook_id: str
    device_info: DeviceInfo


type WebOSNowPlayingConfigEntry = ConfigEntry[WebOSNowPlayingData]


async def async_setup_entry(hass: HomeAssistant, entry: WebOSNowPlayingConfigEntry) -> bool:
    """Set up webOS Now Playing from a config entry."""
    tv_entity_id: str = entry.data[CONF_TV_ENTITY]
    webhook_id: str = entry.data[CONF_WEBHOOK_ID]

    ent = er.async_get(hass).async_get(tv_entity_id)
    device = dr.async_get(hass).async_get(ent.device_id) if ent and ent.device_id else None
    if device is None or not (device.connections or device.identifiers):
        raise ConfigEntryNotReady(f"TV device for {tv_entity_id} not found yet")

    # Link-only device info: attach our entities to the TV's existing device without changing it.
    if device.connections:
        device_info = DeviceInfo(connections=set(device.connections))
    else:
        device_info = DeviceInfo(identifiers=set(device.identifiers))

    entry.runtime_data = WebOSNowPlayingData(tv_entity_id, webhook_id, device_info)

    async def handle_webhook(
        hass: HomeAssistant, webhook_id: str, request: web.Request
    ) -> web.Response:
        try:
            data = await request.json()
        except ValueError:
            return web.Response(status=HTTPStatus.BAD_REQUEST)
        if not isinstance(data, dict):
            return web.Response(status=HTTPStatus.BAD_REQUEST)
        async_dispatcher_send(hass, signal_update(entry.entry_id), data)
        return web.Response(status=HTTPStatus.OK)

    webhook.async_register(
        hass,
        DOMAIN,
        entry.title,
        webhook_id,
        handle_webhook,
        local_only=True,
        allowed_methods=["POST"],
    )
    entry.async_on_unload(lambda: webhook.async_unregister(hass, webhook_id))

    await hass.config_entries.async_forward_entry_setups(entry, PLATFORMS)
    return True


async def async_unload_entry(hass: HomeAssistant, entry: WebOSNowPlayingConfigEntry) -> bool:
    """Unload a config entry."""
    return await hass.config_entries.async_unload_platforms(entry, PLATFORMS)
