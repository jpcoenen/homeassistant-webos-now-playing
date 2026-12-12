"""Config flow for TV Now Playing.

1. user:    pick the LG webOS TV.
   install: only shown when the TV app is missing. Opens Homebrew Channel on the TV with this
            project's repository filled in, then "check again" (optionally reopening the box).
   homebrew: only shown when Homebrew Channel itself is missing; "check again".
2. connect: HA opens the TV app with a freshly generated webhook address and shows a spinner
            until the TV's first report arrives on that webhook (the user pressed OK on the TV).
3. failed:  the reason (app missing, cancelled/no answer, ...) with a retry.
"""

from __future__ import annotations

import asyncio
import secrets
from typing import Any

from aiohttp import web
import voluptuous as vol

from homeassistant.components import webhook
from homeassistant.config_entries import ConfigFlow, ConfigFlowResult
from homeassistant.const import STATE_OFF, STATE_UNAVAILABLE
from homeassistant.core import HomeAssistant
from homeassistant.exceptions import HomeAssistantError
from homeassistant.helpers import entity_registry as er
from homeassistant.helpers.selector import EntitySelector, EntitySelectorConfig

from .connect import (
    ConnectError,
    async_launch_tv_app,
    async_open_add_repository,
    async_tv_app_problem,
)
from .const import CONF_TV_ENTITY, CONF_WEBHOOK_ID, DOMAIN, HOMEBREW_REPO_URL

CONNECT_TIMEOUT = 120  # seconds to press OK on the TV
CONF_REOPEN = "reopen"


class TVNowPlayingConfigFlow(ConfigFlow, domain=DOMAIN):
    """Set up a TV and connect its app in one go."""

    VERSION = 1

    def __init__(self) -> None:
        self._tv_entity_id: str | None = None
        self._title: str = ""
        self._webhook_id = f"tv-now-playing-{secrets.token_hex(16)}"
        self._connect_task: asyncio.Task[str | None] | None = None
        self._error: str | None = None
        self._repo_offered = False  # Homebrew Channel's Add repository box was opened once

    # ------------------------------------------------------------------ 1. pick the TV

    async def async_step_user(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        errors: dict[str, str] = {}
        if user_input is not None:
            ent = er.async_get(self.hass).async_get(user_input[CONF_TV_ENTITY])
            state = self.hass.states.get(user_input[CONF_TV_ENTITY])
            if ent is None or ent.device_id is None:
                errors[CONF_TV_ENTITY] = "no_device"
            elif state is None or state.state in (STATE_OFF, STATE_UNAVAILABLE):
                errors[CONF_TV_ENTITY] = "tv_off"
            else:
                await self.async_set_unique_id(ent.device_id)
                self._abort_if_unique_id_configured()
                self._tv_entity_id = ent.entity_id
                self._title = state.name
                return await self.async_step_install()

        schema = vol.Schema(
            {
                vol.Required(CONF_TV_ENTITY): EntitySelector(
                    EntitySelectorConfig(domain="media_player", integration="webostv")
                ),
            }
        )
        return self.async_show_form(step_id="user", data_schema=schema, errors=errors)

    # ------------------------------------------------------------------ 1b. is the app installed?

    async def async_step_install(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        """Check the TV's apps. If TV Now Playing is missing, open Homebrew Channel's Add
        repository box on the TV (first time, or again on request) and offer to check again."""
        problem = await async_tv_app_problem(self.hass, self._tv_entity_id)
        if problem is None:
            return await self.async_step_connect()
        if problem == "homebrew_missing":
            return self.async_show_form(
                step_id="homebrew",
                data_schema=vol.Schema({}),
                errors={"base": problem} if user_input is not None else {},
                description_placeholders={"tv": self._title},
            )

        errors: dict[str, str] = {}
        reopen = bool(user_input and user_input.get(CONF_REOPEN))
        if not self._repo_offered or reopen:
            # Each launch opens another box on the TV, so only once unless asked again.
            self._repo_offered = True
            try:
                await async_open_add_repository(self.hass, self._tv_entity_id)
            except HomeAssistantError:
                errors["base"] = "repo_open_failed"
        elif user_input is not None:
            errors["base"] = "app_missing"  # checked again, still not installed
        return self.async_show_form(
            step_id="install",
            data_schema=vol.Schema({vol.Optional(CONF_REOPEN, default=False): bool}),
            errors=errors,
            description_placeholders={"tv": self._title, "repo_url": HOMEBREW_REPO_URL},
        )

    async def async_step_homebrew(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        """Homebrew Channel itself is missing (form shown by install): check again."""
        return await self.async_step_install(user_input or {})

    # ------------------------------------------------------------------ 2. connect the TV app

    async def async_step_connect(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        if self._connect_task is None:
            self._connect_task = self.hass.async_create_task(self._async_connect())
        if not self._connect_task.done():
            return self.async_show_progress(
                step_id="connect",
                progress_action="press_ok",
                progress_task=self._connect_task,
                description_placeholders={"tv": self._title},
            )
        try:
            self._error = self._connect_task.result()
        except Exception:  # noqa: BLE001 - shown as a generic failure with retry
            self._error = "unknown"
        self._connect_task = None
        return self.async_show_progress_done(next_step_id="failed" if self._error else "finish")

    async def _async_connect(self) -> str | None:
        """Launch the app and wait for its first report. Returns an error key, or None."""
        hass = self.hass
        reported = asyncio.Event()

        async def handle_first_report(
            hass: HomeAssistant, webhook_id: str, request: web.Request
        ) -> web.Response:
            try:
                data = await request.json()
            except ValueError:
                return web.Response(status=400)
            if isinstance(data, dict):
                reported.set()
            return web.Response(status=200)

        # Listen on the webhook before the TV can send; handed over to the entry afterwards.
        webhook.async_register(
            hass, DOMAIN, f"{self._title} (setup)", self._webhook_id, handle_first_report,
            local_only=True, allowed_methods=["POST"],
        )
        try:
            await async_launch_tv_app(hass, self._tv_entity_id, self._webhook_id)
            async with asyncio.timeout(CONNECT_TIMEOUT):
                await reported.wait()
        except ConnectError as err:
            return err.reason
        except TimeoutError:
            return "no_answer"
        finally:
            webhook.async_unregister(hass, self._webhook_id)
        return None

    async def async_step_finish(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        return self.async_create_entry(
            title=self._title,
            data={CONF_TV_ENTITY: self._tv_entity_id, CONF_WEBHOOK_ID: self._webhook_id},
        )

    # ------------------------------------------------------------------ 3. failed: retry

    async def async_step_failed(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        if user_input is not None:
            return await self.async_step_connect()  # try again
        return self.async_show_form(
            step_id="failed",
            data_schema=vol.Schema({}),
            errors={"base": self._error or "unknown"},
            description_placeholders={"tv": self._title},
        )

    def async_remove(self) -> None:
        """Dialog closed mid-way: stop waiting (the task unregisters the webhook)."""
        if self._connect_task is not None and not self._connect_task.done():
            self._connect_task.cancel()
