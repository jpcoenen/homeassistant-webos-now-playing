# webOS Now Playing

See in Home Assistant exactly what's playing on your LG webOS TV: not just the app, but the title, episode, channel, picture, position and length.

It has two parts:

- **Home Assistant integration** (`webos_now_playing`): adds a media player to your TV's device that shows what's playing.
- **Companion TV app** (webOS Now Playing): a Homebrew Channel app with a small background reporter. It reads what's playing on the TV and sends it to Home Assistant.

Setup is simple: install the integration from the Marketplace and follow the steps. They also help you install the TV app.

## Supported apps

Support is added app by app. These apps are supported now (compatibility may vary by TV model and app version):

| App | Details |
| --- | --- |
| YouTube | Video title, channel, picture, exact position and length |
| Plex / PlxNative | Title, series, season and episode, position and length |
| NPO Start | Programme, episode, picture, live or on demand |
| Nebula | Video title, channel, series/episode, picture, exact position and length |
| Nuvio Legacy | Title, series, season and episode, picture, position and length |
| Any other app | App name, playing or paused |

See [supported apps and attributes](docs/supported-apps.md) for the full per-app attribute breakdown.

Everything is read locally on the TV and read-only. No account tokens are read, stored or sent, and nothing appears on the TV screen while it runs.

## Requirements

- An LG webOS TV that is **rooted** and has [Homebrew Channel](https://github.com/webosbrew/webos-homebrew-channel) installed. Tested on an LG C9 with webOS 4.10.
- Home Assistant 2024.8 or newer, with the TV set up through the **LG webOS Smart TV** integration.
- Home Assistant must be reachable from the TV via its local URL (Settings > System > Network).

## Easy setup

1. In Home Assistant, go to **Settings > Marketplace**, select **Add from link** and add:

   ```
   https://github.com/jpcoenen/homeassistant-webos-now-playing
   ```

2. Open **webOS Now Playing** and select **Install**.
3. With the TV on, follow the setup that opens. It also helps you install the TV app.

Prefer to install the TV app yourself? See [Install the TV app by hand](#install-the-tv-app-by-hand).

## Manual setup

Use these steps on Home Assistant older than 2026.11 (no Marketplace), or to install the TV app yourself first.

### Install the TV app by hand

1. On the TV, open **Homebrew Channel** and go to **Settings**.
2. Add this repository:

   ```
   https://raw.githubusercontent.com/jpcoenen/homeassistant-webos-now-playing/main/homebrew/apps.json
   ```

   Tip: the LG ThinQ app on your phone can act as a keyboard for the TV.
3. Go back to the app list, press the **refresh** button at the top right, and install **webOS Now Playing**.

You can also download the `.ipk` from the [latest release](https://github.com/jpcoenen/homeassistant-webos-now-playing/releases/latest) and install it with your usual webOS developer tools. You then won't get updates through Homebrew Channel.

### Install the integration by hand

1. Download the source of the [latest release](https://github.com/jpcoenen/homeassistant-webos-now-playing/releases/latest).
2. Copy its `custom_components/webos_now_playing` folder into your Home Assistant `config/custom_components` folder.
3. Restart Home Assistant.

### Connect

Add the **webOS Now Playing** integration and pick your TV. With the TV app already installed, it opens on the TV straight away: select **Connect**.

### Reconnect later

To reconnect, for example after changing Home Assistant's address, press **Connect TV app** on the TV's device page. Then select **Connect** on the TV.

## Building

The reporter is written in Rust and cross-built for the TV's 32-bit ARM userland as one static binary:

```sh
rustup target add armv7-unknown-linux-musleabihf
cd tv-app
cargo build --release
BIN=target/armv7-unknown-linux-musleabihf/release/nowplaying bash build-ipk.sh   # Linux or WSL
```

To release, set the same version in `tv-app/app/appinfo.json`, `tv-app/Cargo.toml` and `custom_components/webos_now_playing/manifest.json`, then push a tag such as `v0.3.0`. The release workflow does the rest:

- builds the IPK and attaches it to a GitHub release;
- updates `homebrew/apps.json`, so Homebrew Channel offers the new version;
- the Marketplace picks up the integration from the same release.

## Layout

| Path | What |
| --- | --- |
| `custom_components/webos_now_playing/` | Home Assistant integration (installed by the Marketplace) |
| `tv-app/src/` | Reporter that runs on the TV (with per-app detectors under `apps/`) |
| `tv-app/app/` | Homebrew Channel web app: connect screen, status, start at boot |
| `homebrew/apps.json` | Homebrew Channel repository index, written by the release workflow |
