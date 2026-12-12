# webOS Now Playing

Shows in Home Assistant exactly what is playing on a rooted LG webOS TV: not just the app, but the title, episode, channel, picture, position and length.

It has two parts:

- **webOS Now Playing**, a Homebrew Channel app on the TV. It runs a small background reporter that reads what is playing and posts it to Home Assistant.
- **The `tv_now_playing` integration** for Home Assistant. It adds a **Now playing** media player and a **Connect TV app** button to your existing LG webOS TV device.

## Supported apps

| App | Details |
| --- | --- |
| YouTube | Video title, channel, picture, exact position and length |
| Plex | Title, series, season and episode, position and length |
| OPeN (NPO) | Programme, episode, live or on demand |
| Any other app | App name, playing or paused |

Everything is read locally on the TV and read-only. No account tokens are read, stored or sent, and nothing appears on the TV screen while it runs.

## Requirements

- An LG webOS TV that is **rooted** and has [Homebrew Channel](https://github.com/webosbrew/webos-homebrew-channel) installed. Tested on an LG C9 with webOS 4.10.
- Home Assistant 2024.8 or newer, with the TV set up through the **LG webOS Smart TV** integration.
- Home Assistant must be reachable from the TV via its local URL (Settings > System > Network).

## Easy setup

With the TV on:

1. In HACS, add `https://github.com/jpcoenen/homeassistant-webos-now-playing` as a custom repository (type **Integration**), download **webOS Now Playing** and restart Home Assistant.
2. Add the **webOS Now Playing** integration and pick your TV.
3. Homebrew Channel opens on the TV with the repository filled in. Select **Add repository**, press **refresh** (top right) in the app list, install **webOS Now Playing**, then press **Submit** in Home Assistant.
4. When the app asks on the TV, press **Left**, then **OK**.

## Manual setup

Use these steps if you'd rather not use HACS, or want to install the TV app yourself first.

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
2. Copy its `custom_components/tv_now_playing` folder into your Home Assistant `config/custom_components` folder.
3. Restart Home Assistant.

### Connect

Add the **webOS Now Playing** integration and pick your TV. With the TV app already installed, it opens on the TV straight away: press **Left**, then **OK**.

### Reconnect later

To reconnect, for example after changing Home Assistant's address, press **Connect TV app** on the TV's device page. Then press **Left** and **OK** on the TV.

## Building

The reporter is written in Rust and cross-built for the TV's 32-bit ARM userland as one static binary:

```sh
rustup target add armv7-unknown-linux-musleabihf
cd tv-app
cargo build --release
BIN=target/armv7-unknown-linux-musleabihf/release/nowplaying bash build-ipk.sh   # Linux or WSL
```

To release, set the same version in `tv-app/app/appinfo.json`, `tv-app/Cargo.toml` and `custom_components/tv_now_playing/manifest.json`, then push a tag such as `v0.2.2`. The release workflow does the rest:

- builds the IPK and attaches it to a GitHub release;
- updates `homebrew/apps.json`, so Homebrew Channel offers the new version;
- HACS picks up the integration from the same release.

## Layout

| Path | What |
| --- | --- |
| `custom_components/tv_now_playing/` | Home Assistant integration (installed by HACS) |
| `tv-app/src/` | Reporter that runs on the TV (with per-app detectors under `apps/`) |
| `tv-app/app/` | Homebrew Channel web app: connect screen, status, start at boot |
| `homebrew/apps.json` | Homebrew Channel repository index, written by the release workflow |
