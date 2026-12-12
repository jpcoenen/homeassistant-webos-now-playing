"""Button that (re)connects the TV app: hands it this integration's webhook address."""

from __future__ import annotations

from homeassistant.components.button import ButtonEntity
from homeassistant.const import EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from . import WebOSNowPlayingConfigEntry
from .connect import async_launch_tv_app


async def async_setup_entry(
    hass: HomeAssistant,
    entry: WebOSNowPlayingConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    async_add_entities([ConnectButton(entry)])


class ConnectButton(ButtonEntity):
    """For reconnecting later (TV reset, app reinstalled); setup already connects once."""

    _attr_has_entity_name = True
    _attr_name = "Connect TV app"
    _attr_icon = "mdi:link-variant"
    _attr_entity_category = EntityCategory.CONFIG

    def __init__(self, entry: WebOSNowPlayingConfigEntry) -> None:
        self._data = entry.runtime_data
        self._attr_unique_id = f"{entry.entry_id}_connect"
        self._attr_device_info = entry.runtime_data.device_info

    async def async_press(self) -> None:
        await async_launch_tv_app(self.hass, self._data.tv_entity_id, self._data.webhook_id)
