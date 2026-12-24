# Farscreen

[![Latest release](https://img.shields.io/github/v/release/tomtomat0/farscreen?include_prereleases&sort=semver&label=release&style=flat-square)](https://github.com/tomtomat0/farscreen/releases/latest)
[![Release build](https://img.shields.io/github/actions/workflow/status/tomtomat0/farscreen/release-rust.yml?label=build&style=flat-square)](https://github.com/tomtomat0/farscreen/actions/workflows/release-rust.yml)
[![Downloads](https://img.shields.io/github/downloads/tomtomat0/farscreen/total?style=flat-square)](https://github.com/tomtomat0/farscreen/releases)
[![License: GPL-3.0](https://img.shields.io/github/license/tomtomat0/farscreen?style=flat-square)](LICENSE)
[![Windows 10 and 11](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0078D6?style=flat-square)](#windows)
[![Linux x86_64](https://img.shields.io/badge/platform-Linux%20x86__64-FCC624?logo=linux&logoColor=black&style=flat-square)](#linux)
[![Built with Rust](https://img.shields.io/badge/Rust-native-B7410E?logo=rust&logoColor=white&style=flat-square)](rust/ARCHITECTURE.md)

Send your screen, a single window, your computer's sound or a media file to the TVs, speakers and browsers on your network. For Windows and Linux.

> **Alpha.** Everything below works against simulated devices and in real runs on one PC, but Apple TV, Chromecast, DLNA and AirPlay have not yet been tried on real hardware. Please report what happens on yours. The Linux version is newer still, and nobody has used it on an everyday desktop yet.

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
- **Extended desktop:** use a TV as a second screen, on Windows with the free [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver), on Linux where the Wayland desktop offers it.
- **Phone remote:** a web page on your phone with the play queue, live previews, and mouse and keyboard control. Pair it with a QR code or a six-digit code.
- **Add by address** for devices discovery doesn't find.

## Settings

<p align="center">
  <img src="docs/images/settings-picture.png" width="420" alt="Farscreen settings for picture quality, frame rate and sound">
  &nbsp;
  <img src="docs/images/settings-remote-dark.png" width="420" alt="Farscreen settings showing the QR code and six-digit code for pairing a phone remote">
</p>

## Install

### Windows

Download `Farscreen-Setup-<version>.exe` from [Releases](../../releases) and run it. It installs for your Windows account only, so it needs no administrator rights, and adds Farscreen to the Start menu. Windows may warn that the installer is unsigned; choose **More info → Run anyway**.

To update, run the installer of a newer version over the installed one: it replaces the app and keeps your settings. Or use **Check now** in Settings → About. You can also turn on **Download updates automatically** there: new releases then download in the background and install the next time you quit Farscreen, or straight away with **Restart to update** in the panel. Automatic updates are off in new installs.

Windows Firewall will ask whether Farscreen may use the network. Allow private networks, or devices won't be able to fetch the stream.

For file conversion, install ffmpeg, for example with `winget install Gyan.FFmpeg`. Farscreen finds it on its own.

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

Farscreen needs glibc 2.35, GStreamer 1.20 and WebKitGTK 4.1 (2.44 or newer): Ubuntu 22.04, Debian 12 or Fedora 40, with their updates, or anything newer. To install a file from [Releases](../../releases) by hand:

```sh
sudo apt install ./farscreen_<version>_amd64.deb        # Debian, Ubuntu, Mint
sudo dnf install ./farscreen-<version>-1.x86_64.rpm     # Fedora
tar -xzf farscreen-<version>-linux-x86_64.tar.gz && sh farscreen-<version>-linux-x86_64/install.sh   # others, without root
```

The `.deb` and the `.rpm` bring the GStreamer plugins with them. With the `.tar.gz` you install those yourself; its `install.sh` names what is missing. On Fedora, ffmpeg and the x264 encoder are partly in [RPM Fusion](https://rpmfusion.org); without it Farscreen encodes with OpenH264.

Farscreen does not install updates on Linux by itself. It tells you when a new version is out, and you install that the same way. If Farscreen is running then, its panel offers to restart into the new version.

What works depends on the kind of session:

| | X11 | Wayland |
|---|---|---|
| Send a screen or a window | chosen in Farscreen, with previews | chosen in your desktop's own dialog, which opens on the computer |
| Extra screen | not available | where the desktop's portal offers it |
| Shortcuts | yes | where the desktop has the GlobalShortcuts portal |
| Mouse and keyboard from the phone | yes | after you allow it once in your desktop's dialog |

GNOME shows no tray icons by itself: install the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/) (`gnome-shell-extension-appindicator`, in Ubuntu 26.04 part of `gnome-shell-ubuntu-extensions`). Without it the panel is an ordinary window.

If devices cannot fetch the stream, the firewall may be blocking Farscreen's port, 4747 unless Settings → Network shows another:

```sh
sudo ufw allow 4747/tcp                                                                  # ufw
sudo firewall-cmd --permanent --add-port=4747/tcp && sudo firewall-cmd --reload          # firewalld
```

AirPlay and the search for devices also receive UDP on changing ports. If devices are not found or AirPlay breaks off, allow your home network as a whole, for example `sudo ufw allow from 192.168.1.0/24`.

## Build from source

Farscreen is written in Rust (`rust/`); its pages for the panel, the browser and the phone remote are TypeScript (`src/`). It needs Node.js 26 or later, the Rust toolchain `1.100.1-x86_64-pc-windows-gnu`, MinGW-w64 and CMake.

```powershell
npm install
npm run build      # the pages
cd rust
cargo run -p farscreen-app --release   # a development copy with its own settings, on this PC only
cargo test --workspace
```

On Linux it needs Rust `1.100.1-x86_64-unknown-linux-gnu`, a C compiler, CMake and these packages (names of Debian and Ubuntu):

```sh
sudo apt install build-essential cmake pkg-config libgtk-3-dev libwebkit2gtk-4.1-dev libpulse-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
```

`rust/ARCHITECTURE.md` describes the design and `rust/LINUX.md` what is different on Linux. The headers of `scripts/release-rust.mjs` and `scripts/release-linux.mjs` say how the installer and the packages are built.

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

When crates have changed, run `node scripts/release-rust.mjs notices` and then `node scripts/release-linux.mjs notices`; the workflow checks that both are up to date.

1. Set the new version in `package.json`, `package-lock.json` and `rust/Cargo.toml`, for example `0.2.0-alpha.1`, and write `docs/releases/<version>.md`.
2. Commit, then tag and push the tag: `git tag v0.2.0-alpha.1` and `git push origin v0.2.0-alpha.1`.
   Or without a tag: push the commit to `main`, choose **Run workflow** for [Release (Rust)](../../actions/workflows/release-rust.yml) on `main` and type the version under "publish". GitHub then creates the tag together with the release.
3. The **Release (Rust)** workflow tests, builds and publishes a release with the Windows installer, the Linux packages and their update files; it shows as Latest on the repo page. Copies on Windows with automatic updates on pick it up within a few hours.

Installed copies only update from releases that contain the `.yml` update file, so publish through the workflow, not by uploading an installer by hand.

## Known limits

- Apple TV mirroring sends sound as ALAC; receivers that accept only AAC-ELD for screen sound get the picture only.
- The mouse pointer is always shown when sending a whole screen.
- An Apple TV found over Bluetooth can be on another network. Connecting works only if your PC can reach that network.
- On Linux there is no extra screen on X11, and with Wayland a phone remote cannot pick another screen or window: that dialog opens on the computer.

## License

GPL-3.0-or-later. Farscreen includes code ported from [doubletake](https://github.com/omarroth/doubletake) (LGPL-3.0-or-later); see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
