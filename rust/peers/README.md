# Peers

Receivers and helpers for the black-box tests in `rust/crates/app/tests`. Nothing here is shipped.

```
cd rust
cargo test --locked -p farscreen-app --test end_to_end -- --ignored
cargo test --locked --release -p farscreen-app --test memory -- --ignored --nocapture
```

On Linux put `crates/engine/tests/desktop.sh` in front of these commands. It makes a desktop of its own
with an X server, a D-Bus session and PipeWire, which nobody sees or hears.

They need a screen, an H.264 encoder, node (which runs the `.ts` files as they are), and ffmpeg and
ffprobe in the path, two of them also Chrome or Chromium (`CHROME` names another one). The tests build the helper programs themselves, next to the target folder of
the workspace. With `FARSCREEN_RELEASE` set they do not compile: an installed app would use your
settings and listen on every network.

## Receivers

Each binds 127.0.0.1 only, prints JSON lines with the key `event`, and ends with its stdin. The last
line is the `summary`: what it received, what ffmpeg says about it, and broken rules in `errors`.
`--out <folder>` is where it keeps what it was sent.

| File | Plays | Based on |
|---|---|---|
| `airplay.ts` | Apple TV 3: mirroring, playing a URL. `--refuse <status>` refuses every SETUP | `test/airplay/mirror-mock.ts` |
| `raop.ts` | AirPlay speaker, `--password <text>` | `test/raop/mock-receiver.ts` |
| `cast.ts` | Chromecast | `test/cast/mock-device.ts` |
| `dlna.ts` | DLNA TV | its own |
| `browser.ts` | The receiver page, with `viewer` for WebRTC. `--no-mkv` cannot open Matroska | the protocol in `src/shared/web.ts` |
| `chrome.ts` | No protocol of its own: a real Chrome or Chromium shows the receiver page, or with `--remote <address>` the phone remote, where it taps, drags and types | its own |

`player.ts` fetches files and HLS as a receiver does, `inspect.ts` asks ffmpeg what is in them. With
`FARSCREEN_PEERS_KEEP=<folder>` everything received is kept there. It may hold the sound of this
computer.

They import from `test/` and `src/main`, which therefore have to stay until the peers have copies
of their own. The mocks in the `tests` folders of the crates are for tests inside one crate.

## Helper programs

A workspace of its own, so the lock file of the app does not know it.

- `window`: a moving picture with a counter in it. It takes no focus, has no taskbar button and
  lies behind all other windows. `--tone` plays 20 Hz at -60 dB, which nobody hears; on Linux it needs
  `pacat` of pulseaudio-utils.
- `viewer`: the WebRTC end of a browser.
- `memory <pid>`: the private working set and the handles of a process and everything it started. On
  Linux these are the memory it has written to and shares with nobody, and its open files.
  It fails when it cannot read one of them.
