"""Talk to the TV for setup: check the installed apps, offer the Homebrew repository, and hand
the webhook address to the webOS Now Playing app (also used by the Connect button)."""

from __future__ import annotations

from homeassistant.components import webhook
from homeassistant.core import HomeAssistant
from homeassistant.exceptions import HomeAssistantError
from homeassistant.helpers.network import NoURLAvailableError

from .const import HBCHANNEL_APP_ID, HOMEBREW_REPO_URL, TV_APP_ID


async def async_tv_app_problem(hass: HomeAssistant, tv_entity_id: str) -> str | None:
    """Check the TV's installed apps. Returns "app_missing" / "homebrew_missing", or None when
    the app is installed (or when the TV can't tell us: then the launch step reports it)."""
    try:
        resp = await hass.services.async_call(
            "webostv",
            "command",
            {"entity_id": tv_entity_id, "command": "com.webos.applicationManager/listLaunchPoints"},
            blocking=True,
            return_response=True,
        )
    except HomeAssistantError:
        return None
    points = ((resp or {}).get(tv_entity_id) or {}).get("launchPoints") or []
    ids = {p.get("id") for p in points if isinstance(p, dict)}
    if not ids or TV_APP_ID in ids:
        return None
    return "app_missing" if HBCHANNEL_APP_ID in ids else "homebrew_missing"


class ConnectError(HomeAssistantError):
    """Launching the TV app failed; `reason` is a translation key for the setup form."""

    def __init__(self, reason: str, detail: str = "") -> None:
        super().__init__(detail or reason)
        self.reason = reason


async def async_launch_tv_app(hass: HomeAssistant, tv_entity_id: str, webhook_id: str) -> None:
    """Open the app on the TV with the local webhook URL; the user confirms with Connect on the TV."""
    try:
        # Local address only: the TV reaches Home Assistant on the home network.
        url = webhook.async_generate_url(hass, webhook_id, allow_external=False, prefer_external=False)
    except NoURLAvailableError as err:
        raise ConnectError("no_url") from err
    try:
        await hass.services.async_call(
            "webostv",
            "command",
            {
                "entity_id": tv_entity_id,
                "command": "system.launcher/launch",
                "payload": {"id": TV_APP_ID, "params": {"webhook_url": url}},
            },
            blocking=True,
        )
    except HomeAssistantError as err:
        # Typically: the app isn't installed, or the TV went off.
        raise ConnectError("launch_failed", str(err)) from err


async def async_open_add_repository(hass: HomeAssistant, tv_entity_id: str) -> None:
    """Open Homebrew Channel on the TV with its "Add repository" box filled in with this
    project's repository, so installing the app needs one button press instead of typing a URL.
    Raises HomeAssistantError when the TV refuses."""
    await hass.services.async_call(
        "webostv",
        "command",
        {
            "entity_id": tv_entity_id,
            "command": "system.launcher/launch",
            "payload": {
                "id": HBCHANNEL_APP_ID,
                "params": {"launchMode": "addRepository", "url": HOMEBREW_REPO_URL},
            },
        },
        blocking=True,
    )
