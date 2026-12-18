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

Download `Farscreen-win32-x64-<version>.zip` from [Releases](../../releases), unzip it anywhere and run `Farscreen.exe`. Windows may warn that the app is unsigned; choose **More info → Run anyway**.

Optional: install ffmpeg for file conversion, for example with `winget install Gyan.FFmpeg`. Farscreen finds it on its own.

Windows Firewall will ask whether Farscreen may use the network. Allow private networks, or devices won't be able to fetch the stream.

## Build from source

Requires Node.js 24 or later.

```powershell
npm install
npm start          # build and run
npm test           # run the test suite
npm run typecheck
npm run package    # build a portable Windows folder in out/
```

## Known limits

- Apple TV mirroring sends sound as ALAC; receivers that accept only AAC-ELD for screen sound get the picture only.
- The mouse pointer is always shown when sending a whole screen.
- Bluetooth discovery is not supported; add devices by address instead.
- H.264 encoding for real-time mirroring runs in software, so very busy 1080p screens may use a lot of CPU.

## License

GPL-3.0-or-later. Farscreen includes code ported from [doubletake](https://github.com/omarroth/doubletake) (LGPL-3.0-or-later); see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
