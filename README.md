# Farscreen

[![Latest release](https://img.shields.io/github/v/release/tomtomat0/farscreen?include_prereleases&sort=semver&label=release&style=flat-square)](https://github.com/tomtomat0/farscreen/releases/latest)
[![Release build](https://img.shields.io/github/actions/workflow/status/tomtomat0/farscreen/release-rust.yml?label=build&style=flat-square)](https://github.com/tomtomat0/farscreen/actions/workflows/release-rust.yml)
[![Downloads](https://img.shields.io/github/downloads/tomtomat0/farscreen/total?style=flat-square)](https://github.com/tomtomat0/farscreen/releases)
[![License: GPL-3.0](https://img.shields.io/github/license/tomtomat0/farscreen?style=flat-square)](LICENSE)
[![Windows 10 and 11](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0078D6?style=flat-square)](#install)
[![Built with Rust](https://img.shields.io/badge/Rust-native-B7410E?logo=rust&logoColor=white&style=flat-square)](rust/ARCHITECTURE.md)

Send your Windows screen, a single window, your computer's sound or a media file to the TVs, speakers and browsers on your network.

> **Alpha.** Everything below works against simulated devices and in real runs on one PC, but Apple TV, Chromecast, DLNA and AirPlay have not yet been tried on real hardware. Please report what happens on yours.

<p align="center">
  <img src="docs/images/panel-sending-dark.png" width="260" alt="The Farscreen panel sending the built-in screen with sound to a living room TV and an iPad">
  &nbsp;
  <img src="docs/images/panel-devices.png" width="260" alt="The Farscreen panel listing TVs, an Apple TV, a browser and speakers found on the network">
  &nbsp;
  <img src="docs/images/panel-media-dark.png" width="260" alt="The Farscreen panel playing a video file with subtitles on a living room TV">
</p>

## What it does

- **Mirror** a whole screen or one window, with sound, to several devices at once.
- **Apple TV and AirPlay TVs:** real-time screen mirroring with sound, or a video stream a few seconds behind as a fallback. Photos and videos too.
- **Google Cast** (Chromecast, Google TV, Nest Hub) and **DLNA smart TVs**.
- **AirPlay and Cast speakers:** send just the computer's sound or a music file.
- **Any browser:** open the address Farscreen shows on a phone, tablet or TV browser to watch with almost no delay.
- **Media files** with a play queue, subtitles and 5.1 sound. Files a device can't play are converted on the fly when ffmpeg is installed.
- **Extended desktop:** use a TV as a second screen, with the free [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver).
- **Phone remote:** a web page on your phone with the play queue, live previews, and mouse and keyboard control. Pair it with a QR code or a six-digit code.
- **Add by address** for devices discovery doesn't find.

## Settings

<p align="center">
  <img src="docs/images/settings-picture.png" width="420" alt="Farscreen settings for picture quality, frame rate and sound">
  &nbsp;
  <img src="docs/images/settings-remote-dark.png" width="420" alt="Farscreen settings showing the QR code and six-digit code for pairing a phone remote">
</p>

## Install

Download `Farscreen-Setup-<version>.exe` from [Releases](../../releases) and run it. It installs for your Windows account only, so it needs no administrator rights, and adds Farscreen to the Start menu. Windows may warn that the installer is unsigned; choose **More info → Run anyway**.

To update, run the installer of a newer version over the installed one: it replaces the app and keeps your settings. Or use **Check now** in Settings → About. You can also turn on **Download updates automatically** there: new releases then download in the background and install the next time you quit Farscreen, or straight away with **Restart to update** in the panel. Automatic updates are off in new installs.

### Linux

```sh
curl -fsSL https://raw.githubusercontent.com/tomtomat0/farscreen/main/install.sh | sh
```

[`install.sh`](install.sh) gets the latest release for x86_64, checks it, and installs the `.deb` with apt or the `.rpm` with dnf or zypper, which asks for your password. On other systems it installs below `~/.local` without root. Run it again to update. Options go after `sh -s --`:

| Option | Does |
|---|---|
| `--user` | installs below `~/.local` in any case |
| `--version X.Y.Z` | installs that version |
| `--uninstall` | removes Farscreen and keeps your settings |
| `--dry-run` | downloads and checks, and only shows what it would run |

### ffmpeg

Optional: install ffmpeg for file conversion, for example with `winget install Gyan.FFmpeg`. Farscreen finds it on its own.

Windows Firewall will ask whether Farscreen may use the network. Allow private networks, or devices won't be able to fetch the stream.

## Build from source

Farscreen is written in Rust (`rust/`); its pages for the panel, the browser and the phone remote are TypeScript (`src/`). It needs Node.js 26 or later, the Rust toolchain `1.100.1-x86_64-pc-windows-gnu`, MinGW-w64 and CMake.

```powershell
npm install
npm run build      # the pages
cd rust
cargo run -p farscreen-app --release   # a development copy with its own settings, on this PC only
cargo test --workspace
```

`rust/ARCHITECTURE.md` describes the design, and the header of `scripts/release-rust.mjs` how the installer is built.

The Electron version up to 0.1.0 is still in `src/main` and no longer released:

```powershell
npm start          # build and run
npm test           # run the test suite
npm run typecheck
npm run package    # build the installer into out/
npm run screenshots  # re-render the README screenshots from the demo data
```

The installer build fails if the project folder's path is very long (NSIS cannot open files with paths over 260 characters); build from a short path such as `C:\dev\farscreen`.

## Releasing

1. Set the new version in `package.json`, `package-lock.json` and `rust/Cargo.toml`, for example `0.2.0-alpha.1`, and write `docs/releases/<version>.md`.
2. Commit, then tag and push the tag: `git tag v0.2.0-alpha.1` and `git push origin v0.2.0-alpha.1`.
3. The **Release (Rust)** workflow tests, builds and publishes a release with the installer and its update files; it shows as Latest on the repo page. Installed copies with automatic updates on pick it up within a few hours.

Installed copies only update from releases that contain the `.yml` update file, so publish through the workflow, not by uploading an installer by hand.

## Known limits

- Apple TV mirroring sends sound as ALAC; receivers that accept only AAC-ELD for screen sound get the picture only.
- The mouse pointer is always shown when sending a whole screen.
- An Apple TV found over Bluetooth can be on another network. Connecting works only if your PC can reach that network.

## License

GPL-3.0-or-later. Farscreen includes code ported from [doubletake](https://github.com/omarroth/doubletake) (LGPL-3.0-or-later); see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
