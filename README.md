# kettle

> **Alpha.** The library, downloader and launcher work; expect rough edges. Steam still has to run in the background for games that use Steam DRM, achievements or multiplayer.

A lean, native Steam library client for Linux, written in Rust. I built it because the official client's web UI crawls on the Steam Deck's desktop mode. kettle opens instantly, idles at 0% CPU and draws with OpenGL through egui.

## What it does

- **Library**: every game you own plus everything installed in your Steam library folders, with covers, hero art, playtime, last played, size, Deck rating and update state. It reads Steam's own cache first, so it works offline and starts with no network.
- **Downloads**: its own depot downloader talks to Steam's content servers directly. It installs, updates, verifies and repairs games, resumes interrupted downloads, reuses unchanged chunks on updates, and respects beta branches. Installs land in your normal Steam library folders with a standard `appmanifest`, so the official client sees them too.
- **Launch**: through Steam (overlay, cloud saves, Steam Input), or directly with the same Proton, Steam Linux Runtime and launch options Steam would use, without the Steam UI.
- **Sign in**: scan a QR code with the Steam Mobile App, or use account name and password with Steam Guard. kettle stores only Steam's refresh token (`~/.local/share/kettle/session.json`, mode 600), never the password.

## Install

Download the latest `kettle-*-x86_64-linux.tar.gz` from Releases, then:

```sh
tar xf kettle-*-x86_64-linux.tar.gz
kettle-*-x86_64-linux/install.sh
```

That puts `kettle` in `~/.local/bin` and adds it to your app menu. The binary runs on any x86_64 distro with glibc 2.35 or newer, including SteamOS.

### From source

```sh
scripts/install.sh
```

That builds a release binary into `~/.cargo/bin/kettle` and adds a desktop entry. For the Steam Deck or any older distro, `PORTABLE=1 BIN_DIR=~/.local/bin scripts/install.sh` builds against glibc 2.35 with `cargo zigbuild`.

## Keys

| Key | Action |
| --- | --- |
| Arrows | Move through the library |
| Enter | Play, install or update the selected game |
| `/` or Ctrl+F | Search |
| Esc | Clear the search |

On the Deck, Steam's desktop controller layout maps the D-pad to arrows and A to Enter, so the whole library works from the controller.

## Command line

```sh
kettle installed              # list installed apps
kettle install <appid> [library] [linux|windows]
kettle launch-cmd <appid>     # print the direct launch command
kettle pics <appid>...        # dump product info
kettle bench <suite>          # chunks, cdn, ui [n], art, thumbs, library, connect
```

## Performance

Measured with `kettle bench` and `KETTLE_TRACE=1` on a Steam Deck OLED in desktop mode:

| | |
| --- | --- |
| First frame / covers on screen | 87 ms / 103 ms (402 ms with an empty cache) |
| Idle CPU / memory | 0% / about 100 MB (Steam's web helper: about 940 MB) |
| UI frame, 5,000-game library, scrolling | 0.22 ms CPU |
| Search keystroke, 5,000 games | 0.53 ms |
| Online (Steam connection) | about 0.45 s |
| Chunk decrypt, decompress, verify | 1.2 GB/s on 8 threads |

Downloads run at line rate: chunks go to whichever Steam content server is measured fastest at the moment, since their speeds differ tenfold. Covers are decoded once and kept as small QOI thumbnails.

## Limits

- Games that use Steamworks (DRM, achievements, multiplayer) still need the Steam client running in the background; kettle starts it silently when you launch through Steam.
- Steam reads appmanifests at startup, so a game kettle installs while Steam runs may only show up in Steam after a Steam restart.
- No store, friends, chat, Workshop, family sharing or password-protected betas yet.

## License

GPL-3.0
