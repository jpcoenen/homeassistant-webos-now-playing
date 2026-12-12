# TV Now Playing for LG webOS

Shows in Home Assistant exactly what is playing on a rooted LG webOS TV: not just the app, but the title, episode, channel, picture, position and length.

It has two parts:

- **TV Now Playing**, a Homebrew Channel app on the TV. It runs a small background reporter that reads what is playing and posts it to Home Assistant.
- **The `tv_now_playing` integration** for Home Assistant. It adds a **Now playing** media player and a **Connect TV app** button to your existing LG webOS TV device.

## What it reads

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

## 1. Install the TV app

The easiest way: skip this step. When you set up the integration (step 3) and the app is missing, Home Assistant opens Homebrew Channel on the TV with this repository already filled in. You only press **Add repository** and then install **TV Now Playing**.

By hand:

1. On the TV, open **Homebrew Channel** and go to **Settings**.
2. Add this repository:

   ```
   https://raw.githubusercontent.com/jpcoenen/homeassistant-webos-now-playing/main/homebrew/apps.json
   ```

3. Go back to the app list and install **TV Now Playing**.

Updates show up in Homebrew Channel the same way.

## 2. Install the integration

With [HACS](https://hacs.xyz):

1. Go to **HACS**, open the menu (three dots) and choose **Custom repositories**.
2. Add `https://github.com/jpcoenen/homeassistant-webos-now-playing` with type **Integration**.
3. Download **TV Now Playing (LG webOS)**, then restart Home Assistant.

Without HACS, copy `custom_components/tv_now_playing` into your `config/custom_components` folder, then restart.

## 3. Set it up

With the TV on and the remote at hand:

1. Go to **Settings > Devices & services > Add integration** and pick **TV Now Playing**.
2. Choose your LG webOS TV.
3. Home Assistant checks that the TV app is installed. If it isn't, Homebrew Channel opens on the TV with an **Add repository** box already filled in. Select **Add repository**, install **TV Now Playing** from the app list, then press **Submit** in Home Assistant.
4. TV Now Playing opens on the TV and asks whether to connect to your Home Assistant. Press **Left**, then **OK**.
5. Setup finishes by itself as soon as the TV reports in.

The TV app starts by itself at every boot. To reconnect later, for example after changing Home Assistant's address, press **Connect TV app** on the TV's device page.

## Building

The reporter is written in Rust and cross-built for the TV's 32-bit ARM userland as one static binary:

```sh
rustup target add armv7-unknown-linux-musleabihf
cd tv-app
cargo build --release
BIN=target/armv7-unknown-linux-musleabihf/release/nowplaying bash build-ipk.sh   # Linux or WSL
```

To release, set the same version in `tv-app/app/appinfo.json`, `tv-app/Cargo.toml` and `custom_components/tv_now_playing/manifest.json`, then push a tag such as `v0.2.1`. The release workflow does the rest:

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
