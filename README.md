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

You only need the Home Assistant side; Home Assistant installs the TV side with your help on the TV. Have the TV on and the remote at hand.

### 1. Install the integration with HACS

1. In Home Assistant, go to **HACS**, open the menu (three dots) and choose **Custom repositories**.
2. Add `https://github.com/jpcoenen/homeassistant-webos-now-playing` with type **Integration**.
3. Download **webOS Now Playing**, then restart Home Assistant.

### 2. Add the integration

1. Go to **Settings > Devices & services > Add integration** and pick **webOS Now Playing**.
2. Choose your LG webOS TV and press **Submit**.

### 3. Install the TV app

If the TV app isn't installed yet, Home Assistant opens Homebrew Channel on the TV with an **Add repository** box, already filled in with this project's repository. On the TV:

1. Select **Add repository**. If the repository is already in Homebrew Channel's list, press **Back** instead.
2. Go back to the app list and press the **refresh** button at the top right, so the new repository is loaded.
3. Install **webOS Now Playing**.

Then press **Submit** in Home Assistant.

### 4. Connect

1. webOS Now Playing opens on the TV and asks whether to connect to your Home Assistant. Press **Left**, then **OK**.
2. Setup finishes by itself as soon as the TV reports in.

You now have a **Now playing** media player and a **Connect TV app** button on the TV's device page. The TV app starts by itself at every boot, and updates show up in Homebrew Channel.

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

Add the integration as in [step 2](#2-add-the-integration) of the easy setup. With the TV app already installed, setup goes straight to [connecting](#4-connect).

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
