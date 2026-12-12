"""Constants for webOS Now Playing."""

DOMAIN = "webos_now_playing"

CONF_TV_ENTITY = "tv_entity_id"
CONF_WEBHOOK_ID = "webhook_id"

# The Homebrew Channel app on the TV that runs the reporter.
TV_APP_ID = "dev.homebrew.webosnowplaying"
# Homebrew Channel itself (present on rooted TVs).
HBCHANNEL_APP_ID = "org.webosbrew.hbchannel"


def signal_update(entry_id: str) -> str:
    """Dispatcher signal carrying a new report from the TV."""
    return f"{DOMAIN}_update_{entry_id}"


# Homebrew Channel repository that serves the TV app (Settings > Add repository on the TV).
HOMEBREW_REPO_URL = (
    "https://raw.githubusercontent.com/jpcoenen/homeassistant-webos-now-playing/main/homebrew/apps.json"
)
