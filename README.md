<div align="center">

<img src="./resources/icon.png" width="128" alt="Hydra Launcher icon"/>

<h1>Hydra Launcher for macOS</h1>

<p><strong>Your Hydra library on the Mac — now a native Rust + GPUI app, with Windows games handled by a managed Wine runtime.</strong></p>

[![Latest release](https://img.shields.io/github/v/release/SergNik38/hydra?label=release)](https://github.com/SergNik38/hydra/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/SergNik38/hydra/total)](https://github.com/SergNik38/hydra/releases)
[![macOS](https://img.shields.io/badge/macOS-13%2B%20%7C%20Intel%20%7C%20Apple%20Silicon-black?logo=apple)](https://github.com/SergNik38/hydra/releases/latest)
[![License: Apache 2.0 + Commons Clause](https://img.shields.io/badge/license-Apache%202.0%20%2B%20Commons%20Clause-blue)](./LICENSE)

**[⬇️ Download the latest macOS build from Releases](https://github.com/SergNik38/hydra/releases/latest)**

![Hydra Launcher](./docs/screenshot.png)

</div>

## About

This is an unofficial community macOS port of [Hydra Launcher](https://github.com/hydralauncher/hydra). It is now based on the upstream **Hydra 5** rewrite: Hydra 5 replaces the Electron app with a native Rust + GPUI application while keeping the same account and data. On the Mac, the port adds what is needed to run Windows games — no manual Wine, CrossOver or bottle setup.

Most of the Hydra experience is still here: catalogue, library, downloads, achievements, cloud saves, Big Picture, Classics, social features and more. The sections below cover what is different on macOS and what is still being ported.

## Features

- **Windows games on macOS** — Hydra downloads and manages its own Wine runtime (Wine Staging 11.18 from [Gcenx](https://github.com/Gcenx/macOS_Wine_builds)), creates a separate Wine prefix for every game, and installs DXVK plus the Visual C++ and OpenAL redistributables in it.
- **Launch, playtime and Stop** — Windows games run through the managed runtime and native `.app` games run directly. Hydra tracks playtime, and the Stop button closes the game and its Wine processes.
- **Menu-bar tray** — the app has a native macOS menu-bar icon with recent games, Open and Quit. Closing the window hides Hydra to the tray; using `--hidden` or autostart can start it without a window. If the tray cannot be created, closing still quits and clicking the app icon restores a hidden window.
- **Windows installers** — `setup.exe` installers run through the same Wine, and Hydra finds the installed game when the installer finishes.
- **Native Mac games** — launch `.app` bundles from your library and track them like any other game.
- **Cloud saves inside Wine prefixes** — save files of Windows games are found where Wine keeps them, so cloud saves work for Wine-hosted games too.
- **Finder shortcuts** — create a desktop `.app` shortcut for a game, with its icon; clicking it opens the game through Hydra.
- **Seamless v4 migration** — the first launch imports the v4 Electron app's database and local storage without touching the v4 database (see [Data and migration](#data-and-migration)).
- **Manual updates** — the packaged macOS app is built with the upstream update feed off, so new builds come from this fork's Releases page instead of an in-app updater.
- **The rest of Hydra** — catalogue, library, downloads (including torrents through the native libtorrent bridge), achievements, Big Picture, Classics, social features, profiles and custom themes.

## Installation

1. Download the latest macOS v5 build from [Releases](https://github.com/SergNik38/hydra/releases/latest). Current v5 builds are `Hydra-<version>-<arch>.zip` (`arm64` for Apple Silicon, `x64` for Intel).
2. Unzip the download and drag **Hydra** to **Applications**.
3. The app is ad-hoc signed and not notarized, so macOS blocks the first launch. Open **System Settings → Privacy & Security** and click **Open Anyway**, or remove the quarantine flag:

   ```bash
   xattr -dr com.apple.quarantine /Applications/Hydra.app
   ```

The release package is self-contained: it bundles its FFmpeg and dav1d libraries, so those Homebrew packages are not required on the Mac that runs it.

The first Windows game starts a one-time download of the Wine runtime and its components (see [Requirements](#requirements)).

Releases are published from this fork. The Releases page can still list older v4 Electron builds; check that you are downloading the Hydra 5 app. If no v5 build is published yet, use [Building from source](#building-from-source).

## Requirements

- macOS 13 Ventura or later. Native builds are available for Intel (x86_64) and Apple Silicon (arm64).
- On Apple Silicon, Rosetta 2 is required for Windows games: the managed Wine runtime is x86_64. The arm64 Hydra app itself runs natively.

  ```bash
  softwareupdate --install-rosetta --agree-to-license
  ```

- An internet connection. The first Windows game downloads the Wine runtime and components: about 215 MiB in total (Wine Staging 11.18 is ~184 MiB, DXVK ~2.7 MiB, Visual C++/OpenAL redistributables ~28.5 MiB). An existing v4 managed runtime is reused when its version matches.
- For local builds: Xcode Command Line Tools, Rust 1.85 or newer, CMake 3.24+, and `pkg-config`; self-contained packaging also needs the media dependency build tools listed under [Building from source](#building-from-source).

## Data and migration

Hydra 5 keeps its data in a folder of its own, next to the Electron app's:

- **Hydra 5 data:** `~/Library/Application Support/hydralauncher-native/`
- **Wine runtime:** `~/Library/Application Support/hydralauncher-native/wine-runtime/` (Wine, DXVK and the redistributable installers live here)
- **Wine prefixes:** `~/Library/Application Support/hydralauncher-native/wine-prefixes/<objectId>/` by default. You can choose another default folder in **Settings → Compatibility**; each game can also use its own prefix.
- **Logs:** `~/Library/Application Support/hydralauncher-native/logs/`

On first launch, Hydra copies the v4 Electron app's database and local storage from `~/Library/Application Support/hydralauncher/` into the native folder. The import runs once and does not write to the v4 database, so your v4 data remains available. If the old folder already contains a compatible managed Wine runtime or a game's prefix, Hydra reuses it in place, so those games and their saves stay where they are.

Only the database and local storage are imported. Sessions kept by Electron's embedded web views (for example Steam sign-in) and secrets encrypted through the old Keychain integration (for example RetroAchievements emulator credentials) are not migrated; sign in again if Hydra asks you to.

## Status and known limitations

| Area | Status |
|---|---|
| Intel (x86_64) | ✅ Builds and runs on Intel (development host) |
| Apple Silicon (arm64) | ✅ Native arm64 build; Windows games still run through the x86_64 Wine runtime under Rosetta 2 |
| Windows games via Wine | ✅ Managed Wine Staging 11.18, per-game prefixes, DXVK and Visual C++/OpenAL redistributables |
| Windows installers | ✅ `setup.exe` runs through the managed Wine, with the installed game found afterwards |
| Launch, Stop and playtime | ✅ Windows games and native `.app` games |
| Menu-bar tray | ✅ Native macOS menu bar with recent games, Open, Quit; close-to-tray and hidden start |
| Cloud saves in Wine prefixes | ✅ |
| v4 data migration | ⚠️ Database, local storage, Wine runtime and prefixes carry over. Steam web sessions and encrypted emulator credentials do not; sign in again if prompted |
| Profile page | ⚠️ Native GPUI Profile layout. Upstream's embedded web-profile layout is disabled on macOS |
| Screenshots, custom notification cards | ❌ Screen capture/hotkey, custom in-app achievement cards and click actions on notifications are not ported yet |
| Distribution | ✅ Self-contained x64 and arm64 zips: FFmpeg 8.1.2 (LGPL 2.1+) and dav1d 1.5.3 are bundled; ad-hoc signed |
| Windows compatibility | ⚠️ Depends on the game. Games with kernel-level anti-cheat do not work. |
| Epic Games Store | ⚠️ Unbundled and untested on macOS. Sign-in and import require a macOS Legendary build that the packaging does not fetch; managed Epic installs and launches are not supported on macOS. |
| In-game overlay | ❌ Not available on macOS; the overlay is implemented for Windows and Linux only. |
| Code signing / notarization | ❌ Ad-hoc signed only; not notarized. See [Installation](#installation). |
| Automatic updates | ❌ Manual only. The packaged app has the upstream update feed off and never installs updates itself. |

Game compatibility depends on Wine: many Windows games run, but games with kernel-level anti-cheat do not. Reports of what works are very welcome.

## FAQ

**Is this the official Hydra app?**
No. It is an unofficial community fork focused on macOS, maintained in [SergNik38/hydra](https://github.com/SergNik38/hydra). The original project is [hydralauncher/hydra](https://github.com/hydralauncher/hydra).

**Do I need to install Wine, CrossOver or Whisky?**
No. Hydra downloads and manages its own Wine runtime and prefixes. On Apple Silicon, Rosetta 2 is needed for that x86_64 Wine runtime; the Hydra app itself is native arm64.

**Do I need Homebrew?**
No. The release package bundles its FFmpeg and dav1d libraries. Homebrew is only needed when building Hydra from source.

**Where does Hydra keep my data, Wine and game prefixes?**
In `~/Library/Application Support/hydralauncher-native/`; see [Data and migration](#data-and-migration). The v4 database is imported once and left in place.

**Why does macOS say the app can't be checked for malware?**
The app is ad-hoc signed, not signed with an Apple Developer ID or notarized. Open it once with **Open Anyway**, or remove the quarantine flag with the `xattr` command in [Installation](#installation).

**How do I update?**
Download the new build from Releases and replace `/Applications/Hydra.app`. Packaged macOS builds have no automatic updater.

## Building from source

These instructions build the Hydra 5 app; the old Electron build instructions do not apply.

Requirements:

- Xcode Command Line Tools: `xcode-select --install`
- Rust 1.85 or newer (edition 2024), installed with [rustup](https://rustup.rs)
- Homebrew packages: `brew install pkg-config cmake nasm meson ninja` to build the bundled LGPL FFmpeg/dav1d; for a development build with the system FFmpeg also install `ffmpeg`
- Git, curl, tar, unzip and zip for the torrent bridge's first vcpkg build

```bash
git clone https://github.com/SergNik38/hydra.git
cd hydra
bash packaging/macos/build-bridge.sh --arch "$(uname -m)"
cp .env.example .env    # fill in the API/auth settings you need; never commit .env
cargo run -p hydra-gpui
```

The bridge script downloads vcpkg and its dependency sources on the first run. Its default output, `crates/hydra-torrent/bridge/build/macos-<arch>/stage/lib`, is found automatically. It supports `--arch arm64|x86_64|all` and `--out DIR`; with a custom output, set `HYDRA_TORRENT_LIB_DIR=<out>/lib` when building the app.

`.env` is read at compile time; rebuild after changing it.

For a self-contained release package, build the pinned LGPL FFmpeg and dav1d libraries once:

```bash
bash tools/package/build-media-deps-macos.sh
# cross-compile the arm64 prefix on an Intel Mac:
# bash tools/package/build-media-deps-macos.sh --arch arm64
```

This downloads and builds FFmpeg 8.1.2 and dav1d 1.5.3 into `~/.cache/hydra/media-macos-<target-arch>` with a macOS 13.0 deployment target. The default target is the host architecture; `--arch arm64` cross-compiles. Use `--prefix DIR` or `HYDRA_MEDIA_PREFIX` for another location.

To build an app bundle:

```bash
packaging/macos/package.sh --debug    # debug profile -> dist/Hydra.app and zip
packaging/macos/package.sh            # release profile -> dist/Hydra.app and zip
packaging/macos/package.sh --arch arm64  # cross-compile an arm64 release on an Intel Mac
```

Cross-compiling arm64 on an Intel Mac requires the Rust target (`rustup target add aarch64-apple-darwin`), an arm64 media prefix and an arm64 bridge (`bash packaging/macos/build-bridge.sh --arch arm64`). For a native build on an Apple Silicon Mac, run the same commands without `--arch`.

`package.sh` uses the media prefix above; pass `--media-prefix DIR` to point at another one. If the prefix is missing, it fails and asks you to run `build-media-deps-macos.sh` first.

`packaging/macos/package.sh` is the release packaging path; run it without `--debug` for a release-profile bundle. It builds for the host architecture by default; pass `--arch arm64|x86_64` to select the target (an arm64 target on an Intel Mac is cross-compiled) and produces `dist/Hydra.app` plus `dist/Hydra-<version>-<arch>.zip`. The script verifies that the app and every bundled dylib contain the target architecture. The zip is made with `ditto -c -k --keepParent` and contains `Hydra.app` with its signature, symlinks and extended attributes. The script refuses to overwrite an existing app or zip. It copies the torrent bridge, 7-Zip and license notices into the app and ad-hoc signs it. A macOS Legendary is bundled only if you provide a matching local `legendary/darwin/<arch>/legendary`; otherwise Epic is unavailable.

The packaged app is self-contained: `package.sh` links against the media prefix, copies its FFmpeg and dav1d dylibs into `Contents/Frameworks`, rewrites their run paths, and copies the LGPL/BSD license texts into the bundle. It then verifies that every non-system dylib resolves inside `Hydra.app`, so the app does not use Homebrew libraries at runtime. `cargo run` and `tools/bundle.sh` are development helpers and may still load the system/Homebrew libraries; they are not release packages.

## Contributing

Issues and pull requests are welcome, especially Windows game compatibility reports. When reporting a game problem, please include the game, your macOS version, your Mac's chip, the Hydra version and the log from `~/Library/Application Support/hydralauncher-native/logs/`.

## Credits

Hydra Launcher is created by [Los Broxas](https://github.com/hydralauncher) and the [Hydra contributors](https://github.com/hydralauncher/hydra/graphs/contributors); the upstream project is [hydralauncher/hydra](https://github.com/hydralauncher/hydra). This macOS port is maintained in [SergNik38/hydra](https://github.com/SergNik38/hydra).

The managed Wine runtime is based on [Gcenx's macOS Wine builds](https://github.com/Gcenx/macOS_Wine_builds), and the DXVK package on [Gcenx's DXVK-macOS](https://github.com/Gcenx/DXVK-macOS). Thanks to Gcenx for making macOS Wine viable.

## License

Hydra 5 is licensed under the [Apache License 2.0 with the Commons Clause](LICENSE): you may use, modify and share it, but you may not sell it. Upstream versions published before the license change remain under the MIT License. This fork follows the same license.

Some bundled components keep their own licenses. [NOTICE](NOTICE) lists them, and the app bundle carries the license texts in `Contents/Resources/licenses/`. The bundled FFmpeg is LGPL 2.1 or later and dav1d is BSD-2-Clause; their license notices are included in the app.
