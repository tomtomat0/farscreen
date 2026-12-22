# Farscreen on Linux

How the Linux version is built and why. `ARCHITECTURE.md` still holds for everything that is not
named here. The rules in "Port rules" bind everybody who changes a crate that has both systems.

## Port rules

1. **One program, two systems.** Same crates, same public names, same behaviour. A module that
   calls the system gets a twin (`foo/linux.rs` next to `foo/windows.rs`, or `#[cfg]` on the `mod`
   line). Logic that is not about a system stays in one place and is used by both. Never copy a
   file and change three lines of it.
2. **Windows must not change.** No behaviour, no text, no test of the Windows build changes, except
   moving code into a module. `cargo check --workspace --all-targets --target x86_64-pc-windows-gnu`
   stays free of errors and new warnings.
3. `cfg(windows)` and `cfg(target_os = "linux")`, never `not(windows)` for Linux system calls.
4. What Linux cannot do is reported as such through the contract (`Unsupported`, a hint, a missing
   entry), with a sentence that is true on Linux and never says "Windows". Nothing pretends.
5. A test that is about logic runs on both systems. Only tests that need Windows itself get
   `cfg(windows)`, and then Linux gets its own for the same promise.
6. The base is Ubuntu 22.04 / Debian 12 / Fedora 40 or newer, x86_64: glibc 2.35, GStreamer 1.20,
   WebKitGTK 4.1, GTK 3.24. An element or call that is newer is looked up at run time and has a
   fallback.
7. Nothing needs root. Nothing asks for a password, opens a prompt, or sends anything to another
   device unless the user started exactly that.

## Decisions

| Area | Linux |
|---|---|
| Screen capture, X11 | XCB through `x11rb`: RandR monitors and top-level windows, MIT-SHM images, XFixes pointer. Ids `screen:<hash of output and EDID>` and `window:<XID>` |
| Screen capture, Wayland | xdg-desktop-portal ScreenCast (`ashpd`) and PipeWire (GStreamer's `pipewiresrc`). The desktop's own dialog picks, so there is no list of windows. See "Portal sources" |
| Which one | Wayland when `XDG_SESSION_TYPE=wayland` or `WAYLAND_DISPLAY` is set, else X11. `FARSCREEN_CAPTURE=x11` or `portal` overrides |
| H.264 | GStreamer. Order: `vah264enc`/`vah264lpenc`, `nvh264enc`, `vaapih264enc`, then `x264enc`, `openh264enc`. An encoder counts only after it has encoded a test picture. Bitrate changes and key frames on request while running |
| AAC | GStreamer: `fdkaacenc`, `avenc_aac`, `voaacenc`, whichever is there; the encoder delay is taken off like on Windows |
| JPEG | the crate `jpeg-encoder` |
| Files played by us | ffmpeg only, through media's decoder (5.2, point 4). `codec::FileReader` answers `Unsupported` on Linux. The packages depend on ffmpeg |
| Computer sound | PulseAudio's protocol (`libpulse-binding`), which PipeWire also speaks: the monitor of the default output, following changes of it |
| Clock | `CLOCK_MONOTONIC` for `Timestamp`, the same clock as `Instant` |
| Tray | StatusNotifierItem over D-Bus (`ksni`). GNOME shows it only with an extension; without a tray host the panel opens as an ordinary window and closing it does not quit without saying so |
| Windows and pages | GTK 3 and WebKitGTK 4.1. Loaded when the first window opens, ended some time after the last one is hidden |
| Hotkeys | X11: `XGrabKey`. Wayland: the GlobalShortcuts portal where it exists |
| Remote input | X11: XTEST. Wayland: the RemoteDesktop portal, whose permission the user gives once |
| Keep awake | `org.freedesktop.ScreenSaver.Inhibit` and logind `Inhibit` |
| Sign-in entry | `~/.config/autostart/app.farscreen.desktop` |
| File dialog, links | FileChooser portal (GTK dialog as fallback), `xdg-open` |
| Firewall hint | looks at ufw and firewalld without root, and says nothing when it cannot know |
| Extra screen | Wayland: the portal's virtual monitor where the desktop offers it. X11: not available, says so |
| Child processes | own process group and `PR_SET_PDEATHSIG` in place of a job object |
| Secrets | AES-256-GCM as on Windows; the key in `<data>/secret.key`, mode 0600, made at first use |
| Data | `$XDG_CONFIG_HOME/Farscreen` (as Electron would), directory mode 0700 |
| Bluetooth | BlueZ over D-Bus, only as passive advertisement monitor. Where that is missing, Bluetooth counts as not available; an active scan is never started |
| Updates | `latest-linux.yml` of a release names the packages. Farscreen tells that a new version is there and opens the release page; the package manager installs it |
| Packages | `.deb`, `.rpm` and a `.tar.gz`, built by `scripts/release-linux.mjs`. App id `app.farscreen.desktop`, program `/usr/bin/farscreen` |

### Portal sources

On Wayland `video::sources::sources()` returns, in this order, all as displays:

| Id | Name | Meaning |
|---|---|---|
| `screen:portal` | "Shared screen or window" | what the user chose in the desktop's dialog last time (restore token), else the dialog |
| `screen:portal-new` | "Choose another screen or window" | always the dialog; only listed once something was chosen before |
| `screen:portal-virtual` | "Extra screen" | the portal's virtual monitor, `is_virtual`; only where the portal offers it |

The dialog opens when a pipeline starts, never when sources are listed or thumbnails are made, and
engine's 62 s capture limit already allows for it. One portal session per id is kept while a
pipeline uses it and ten seconds longer, so that a recovery never asks again. A refusal is
`VideoError::Refused`, and is not retried. The restore token is kept in the file that app sets with
`farscreen_video::portal::set_token_file`.

### Errors

`VideoError`, `CodecError`, `AudioError`, `RtcError` and `ShellError` keep their variants. Where the
Windows variant carries a `windows::core::Error`, Linux has `System { what: &'static str, detail:
String }` (`cfg(target_os = "linux")`), and `Device(String)` in `AudioError`.
`VideoError::Refused` exists on Linux only.
