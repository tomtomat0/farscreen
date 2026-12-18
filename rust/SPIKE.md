# What the spike taught us

Design inputs for the Rust version, measured on one laptop (Intel Iris Xe + RTX 3050 Ti, 2400x1600 at 120 Hz, Windows 11). Read this before changing capture, encoding, sending or windows.

## Numbers

| | Electron | Rust spike |
|---|---|---|
| Tray only | 210 MB | 1.5 MB (3 MB after the panel was used) |
| Panel open | 227 MB | 55-59 MB |
| Sending 1080p60 to a browser | not measured | 127-142 MB, plus 100-150 MB shared graphics memory |

Private working set over all processes. The Rust tray figures are the shell alone: server, discovery and runtime come on top.

## Video

- Opening the Intel encoder takes over a second and leaks about 4 handles inside the driver. Keep a pipeline for 30 s after its last user and avoid reopening it.
- Intel ignores bitrate changes in constant bitrate mode, so both modes use capped variable bitrate. A large raise costs a key frame.
- Below about 3 Mbit/s at 1080p the encoder stops following; lower the resolution instead.
- Media Foundation and the WinRT factories need COM to stay up for the life of the process.
- Starting and stopping can block for up to a second. Never do it on the window thread or on an async worker.
- NVIDIA's encoder only activates when that card is the process default. Unused so far.
- On a 120 Hz screen a 60 fps source next to other movement repeats and skips pictures (about 39 of 60 new). To fix.
- Standby during a capture left the worker spinning. Pipelines must stop on the suspend notice.

## Sound

- Loopback of the default device is taken after the volume on this laptop: muted means silent. The default source is therefore process loopback of everything except our own process tree, which is unaffected by volume and mute.
- That leaves out sound made by Farscreen or its child processes. Files are decoded to PCM directly and never played first.

## WebRTC

- The pacer allows only 1.1 times its estimate, so always pass the encoder's rate on with `set_rates`.
- Pictures are held until a key frame arrives; the encoder must answer key-frame requests at once.
- Only connections on the same PC were tested.

## Windows and tray

- WebView2 is used directly, without wry or tao. Its types come from `windows` 0.62, the rest uses 0.101; neither shows in public APIs.
- `--disable-gpu` saves about 40 MB with the panel open.
- `WebView2Loader.dll` must be beside the exe, and the exe needs a manifest for per-monitor DPI awareness v2.
- A failed tray command is not shown by the shell; the app turns it into a notice.
