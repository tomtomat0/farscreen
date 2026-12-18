# Farscreen

Send your Windows screen, a single window, your computer's sound or a media file to the TVs, speakers and browsers on your network.

> **Alpha.** Everything below works against simulated devices and in real runs on one PC, but Apple TV, Chromecast, DLNA and AirPlay have not yet been tried on real hardware. Please report what happens on yours.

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

## Install

Download `Farscreen-Setup-<version>.exe` from [Releases](../../releases) and run it. It installs for your Windows account only, so it needs no administrator rights, and adds Farscreen to the Start menu. Windows may warn that the installer is unsigned; choose **More info → Run anyway**.

Farscreen keeps itself up to date: new releases download in the background and install the next time you quit Farscreen, or straight away with **Restart to update** in the panel. You can turn this off, or check by hand, in Settings → About.

Optional: install ffmpeg for file conversion, for example with `winget install Gyan.FFmpeg`. Farscreen finds it on its own.

Windows Firewall will ask whether Farscreen may use the network. Allow private networks, or devices won't be able to fetch the stream.

## Build from source

Requires Node.js 26 or later.

```powershell
npm install
npm start          # build and run
npm test           # run the test suite
npm run typecheck
npm run package    # build the installer into out/
```

The installer build fails if the project folder's path is very long (NSIS cannot open files with paths over 260 characters); build from a short path such as `C:\dev\farscreen`.

## Releasing

1. Set the new version in `package.json` (alpha and beta versions such as `0.2.0-beta.1` are published as pre-releases).
2. Commit, then tag and push: `git tag v0.2.0-beta.1` and `git push origin main --tags`.
3. The **Release** workflow tests, builds and publishes the installer with its update files. Installed copies pick it up within a few hours.

Installed copies only update from releases that contain the `.yml` update file, so publish through the workflow (or `npm run release` with `GH_TOKEN` set, plus `EP_PRE_RELEASE=true` for a pre-release), not by uploading an installer by hand.

## Known limits

- Apple TV mirroring sends sound as ALAC; receivers that accept only AAC-ELD for screen sound get the picture only.
- The mouse pointer is always shown when sending a whole screen.
- Bluetooth discovery is not supported; add devices by address instead.
- H.264 encoding for real-time mirroring runs in software, so very busy 1080p screens may use a lot of CPU.

## License

GPL-3.0-or-later. Farscreen includes code ported from [doubletake](https://github.com/omarroth/doubletake) (LGPL-3.0-or-later); see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
