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
| Screen capture, X11 | XCB through `x11rb`: RandR monitors and top-level windows, MIT-SHM images, XFixes pointer. Ids `screen:<hash of output and EDID>` and `window:<XID>`. `sources::resolve` waits 0.3 s for the server, which another program may hold for itself, and then answers from memory |
| Screen capture, Wayland | xdg-desktop-portal ScreenCast (`ashpd`) and PipeWire (GStreamer's `pipewiresrc`). The desktop's own dialog picks, so there is no list of windows. See "Portal sources" |
| Which one | Wayland when `XDG_SESSION_TYPE=wayland` or `WAYLAND_DISPLAY` is set, else X11. `FARSCREEN_CAPTURE=x11` or `portal` overrides |
| H.264 | GStreamer. Order: `vah264enc`/`vah264lpenc`, `nvh264enc`, `vaapih264enc`, then `x264enc`, `openh264enc`. An encoder counts only after it has encoded a test picture. One of a card that never comes back from that is not tried again; one in software is, as soon as its test has ended, because then the whole computer stood still. As long as one in software is late, the error is `VideoError::Busy` and never the advice to install an encoder, and a pipeline that worked goes on trying for ten minutes instead of two. No more than three of one encoder hang at a time (`MAX_HANGING`); until one of them ends, it is not even tested. Bitrate changes and key frames on request while running |
| AAC | GStreamer: `fdkaacenc`, `avenc_aac`, `voaacenc`, whichever is there; the encoder delay is taken off like on Windows |
| JPEG | the crate `jpeg-encoder` |
| Files played by us | ffmpeg only, through media's decoder (5.2, point 4). `codec::FileReader` reads only AIFF on Linux and answers `Unsupported` for everything else. The packages depend on ffmpeg. The setting "Convert files a device cannot play" does not switch this off, as nothing else decodes here |
| Computer sound | PulseAudio's protocol (`libpulse-binding`), which PipeWire also speaks: the monitor of the default output, following changes of it. Dropping `SystemAudio` waits at most 400 ms for a server that hangs; its thread goes on unmuting, and the next one leaves the marker file alone until then |
| Conversions | ffmpeg; order: nvenc, qsv, vaapi, amf, libx264, libopenh264, and one counts only after a test encode. The files are in `$XDG_CACHE_HOME/farscreen/convert` (else `~/.cache`), mode 0700, not in `/tmp`, which is often in memory |
| Silence this computer | On PipeWire the mute switch of the output, as its monitor is taken before that. On PulseAudio, whose monitor follows the switch, an output of our own that leads nowhere (`farscreen_silent`) becomes the default. A marker file says which, so that the next start can undo it after a crash |
| Clock | `CLOCK_MONOTONIC` for `Timestamp`, the same clock as `Instant` |
| Tray | StatusNotifierItem over D-Bus (`ksni`). GNOME shows it only with an extension; without a tray host the panel opens as an ordinary window and closing it does not quit without saying so. It has pictures of its own (`tray-linux-*.ico`), for light and dark panels. XFCE, MATE and others do not tell the colour of their panel, so there the light one gets a dark line around it |
| Windows and pages | GTK 3 and WebKitGTK 4.1. WebKitGTK is loaded when the first window opens, ended some time after the last one is hidden. Through GModule and not `dlopen`: that and GStreamer's loading of plugins would wait for each other for ever. Where it is missing, a GTK dialog names the package. Where the panel has a title bar, its page leaves out the pin and its own close button |
| Hotkeys | X11: `XGrabKey` for the key that has the letter in the layout that the user has switched to. Wayland: the GlobalShortcuts portal where it exists. A portal that comes later is asked then. `shell/desktop-shortcuts` keeps what the desktop took and what the user was told. See "Shortcuts on Wayland" |
| Remote input | X11: XTEST. Wayland: the RemoteDesktop portal, whose permission the user gives once. Refused while logind says that the screen is locked. GNOME drops characters that the keyboard layout has no key for and types another one for those that need Shift with AltGr, so there both are left out and named on the phone and in the panel (`input/linux/layout.rs`). GNOME says which layout is active only after the user has switched, and only while IBus runs; until then, after a layout was removed and added again or "one layout per window" was switched off while Farscreen runs, and where each window has its own, a character that another layout would turn into something else is left out too, and one that another layout lacks is typed and named. GNOME and KDE apply Caps Lock to what they type for us, so letters are turned around while its light in `/sys/class/leds` is on, unless the option `grp_led:caps` lets that light show the layout. KDE does so only for characters of the active layout, which its settings and its D-Bus list tell together (without a `kxkbrc`, the list and the `XKB_DEFAULT_*` of the session), and KWin 6.6.0 to 6.6.5 for none; before 6.6.0 it leaves out what that layout lacks (`input/linux/kwin.rs`) |
| Keep awake | `org.freedesktop.ScreenSaver.Inhibit` and logind `Inhibit`. The panel says once that the screen may go off where no service keeps it on (wlroots) |
| Sign-in entry | `~/.config/autostart/app.farscreen.desktop` |
| File dialog, links | FileChooser portal (GTK dialog as fallback), `xdg-open` |
| Firewall hint | looks at ufw and firewalld without root. The rules of ufw can usually not be read; then the panel says that ufw is on and how to allow the port (`firewall_unread`), and never that devices can reach Farscreen |
| Extra screen | Wayland: the portal's virtual monitor where the desktop offers it. X11: not available, says so |
| Child processes | own process group and `PR_SET_PDEATHSIG` in place of a job object |
| Secrets | AES-256-GCM as on Windows; the key in `<data>/secret.key`, mode 0600, made at first use |
| Data | `$XDG_CONFIG_HOME/Farscreen` (as Electron would), directory mode 0700. Never in `/tmp`: without a home the start ends with a message. Only conversions may go there, into a folder that belongs to this user alone |
| Bluetooth | BlueZ over D-Bus, only as passive advertisement monitor. BlueZ offers that only with its experimental interfaces, which are off by default (`Experimental = true` in `/etc/bluetooth/main.conf`). Where it is missing, Bluetooth counts as not available; an active scan is never started |
| Updates | `latest-linux.yml` of a release names the packages. Farscreen tells that a new version is there and opens the release page; the package manager installs it. The running copy sees that its program file was replaced (`UpdateInfo.restart`) and offers to restart; nothing restarts by itself |
| Packages | `.deb`, `.rpm` and a `.tar.gz`, built by `scripts/release-linux.mjs`. App id `app.farscreen.desktop`, program `/usr/bin/farscreen`. A copy counts as installed when its file is called `farscreen`; Cargo's own is `Farscreen` |

### Portal sources

On Wayland `video::sources::sources()` returns, in this order, all as displays:

| Id | Name | Meaning |
|---|---|---|
| `screen:portal` | "Shared screen or window", "Shared screen" where the desktop shares no windows | what the user chose in the desktop's dialog last time (restore token), else the dialog. Always listed; without a portal, starting it says what to install |
| `screen:portal-new` | "Choose another screen or window", "Choose another screen" where the desktop shares no windows | always the dialog; only listed once something was chosen before |
| `screen:portal-virtual` | "Extra screen" | the portal's virtual monitor, `is_virtual`; only where the portal offers it |

The dialog opens when a pipeline starts, never when sources are listed or thumbnails are made, and
engine's 62 s capture limit already allows for it. Only a wish of the user may open it: whoever starts
a portal source for the user calls `portal::may_ask` first. Any other start that would need the dialog,
such as a recovery without a usable token, ends with `VideoError::NeedsDialog`. Only the last click counts,
for one start, and not beyond the end of a share or of the last session that waits for it. When the user cancels
a change or does not answer while something is sent, the pipeline goes back to what it showed, but only while the
desktop still shares it (`CaptureTarget::Shared`): going back never opens a share, whatever is allowed. When the
desktop ends that share while the dialog is open, sending ends at once and the dialog closes. The event
`Shows` tells what is shown after each dialog. Until then sessions and pages name the source from before, what is
paused stays paused, and a change of the sound waits. Only `selectedSource` in `farscreen.json` names the wish
already: a start after Farscreen was ended meanwhile asks for it again, and after a refusal the source from before
is stored again, so that the next start sends nothing else.

Sound alone is no share. A browser page gets nothing while the dialog is open and is named as connecting with the
wish, while a receiver that fetches a stream keeps the sound. After a refusal the sound goes on for both.
The same way back (`go_back` in sessions) is for a receiver that has lost its connection, and with it the pipeline,
while the dialog was open: after a refusal it takes up the source from before, without a dialog, and ends only if the
desktop has stopped that. An answer in the dialog of another receiver counts for one that is still away, too.

What is paused never shows the screen as it is now (every system): a change of the sound waits for the end of the
pause, and a receiver that comes back gets its still stream again or a new one that starts black. While a
dialog is open, the still stream stays only if another receiver waits for the same dialog. Else the dialog closes with
the connection and opens again with the next, and the new stream is black, also after a refusal. Where others get the same stream live, the paused receiver itself
stands still and loads nothing until it goes on. One that refuses to pause goes on live, and the command says so.
Choosing once more what is sent already ends no pause, also when "something new" is then called `screen:portal`. If
that takes back a wish whose dialog is open, the picture turns black. So does that of a receiver that is paused only
while the dialog is open, also after a refusal: the capture that waits for the dialog has no picture to keep, only the
encoder repeats one. Not so where others fetch the same stream.
After a yes the old picture goes within half a second, also when no new one comes. A receiver that was paused beside
others during the dialog then loads a stream of its own, which is black.
"Choose another" once more has the same name as what is sent. The engine asks by itself then, and sessions note
that the question is open (`asks_anew`), so that it is a change like any other: also for a pause, and for a receiver
that comes back meanwhile.
"Choose another" counts once: when its last session has ended, `screen:portal` is selected again.
One portal session per id is kept while a
pipeline uses it and ten seconds longer, so that a recovery never asks again. A pipeline that waits for a
dialog keeps the one it showed, so that each goes back to its own picture. A refusal is
`VideoError::Refused`, and is not retried. The restore token is kept in the file that app sets with
`farscreen_video::portal::set_token_file`.

What desktops do differently: wlroots opens its chooser in `SelectSources`, not in `Start`, so both wait
for a person. Its portal may start with a picture without a time, from which GStreamer worked out a start
far in the future; the pipeline therefore has no clock. That picture is marked as damaged because it is
given away before the screen is copied into it, and on a still screen no other comes, so the capture waits
until it is complete and shows it (`Unfinished` in `pipewire.rs`). It tags a rotated screen instead of turning the
picture, but not yet with that first one: `outputs.rs` then asks the compositor for the monitor at the place that
the portal names. An empty picture that comes meanwhile is held back for a second. `AvailableSourceTypes` is 0
for as long as that portal does not run, and only a session starts it, so 0 is no refusal.

While any dialog is open, the end of the session or of the portal ends the wait, as no answer would come.
Whatever only says goodbye to a service (the portal, the screen saver) carries `NoAutoStart`: D-Bus would start one
that has gone, in the middle of the end of the desktop. For the same reason the shortcuts give a front end that has
gone eleven seconds to come by itself (`AWAY`) before they start it with a question, and so does a capture that
starts without a click: a dialog that ended with the portal and opens again (`source_tried_again`), or the old
source that goes on. A click ends that wait. A portal that begins during the end stays for the next desktop, and
may offer nothing there.

The portal can stand still for more than a minute without a crash. That is `VideoError::NoAnswer`, told as "does not
answer right now", and what the portal offers then counts as not known yet, not as missing. The file dialog and
remote input say the same then (`is_slow` in platform).

When PipeWire ends, `pipewiresrc` does not say so, so the capture watches the connection itself. The
end is then `VideoError::Interrupted` and not `SourceGone`: nobody has stopped anything, so engine
reports it as `Internal`, sessions try again, and the restore token opens the share without a dialog.

A buffer of `pipewiresrc` is only let go on the thread that brings it (`Held` in `capture/linux/pipewire.rs`). On any
other thread the plugin can lock itself for ever, seen with the extra screen of GNOME, which sends empty buffers. So
the pictures do not get into the appsink. Buffers go back when the next one comes, and where the desktop would have
none left for that, the picture is copied at once.

As a net under it, the capture asks every 5 s whether the plugin still gets the lock that it needs for everything.
That works on a still screen too, from which no picture comes for hours. Without an answer for 10 s the share is
closed, also as `Interrupted`: nobody gets it any more, its threads stay behind, and the next start opens another.

### Shortcuts on Wayland

A desktop remembers a shortcut by its id. GNOME and Plasma both answer a known id at once with the keys they
have for it, without a dialog and without regard to the wanted keys, and Plasma also after a refusal, then
without any keys. So the ids are "1" for the panel and "2" for stopping, and "1.<time>" once the plain one
is used up: a new id is what makes the desktop ask. Ids that a session leaves out are forgotten, so every bind
names all of them. The keys in the answer count, not the ones that were asked for, and Settings follows
them. GNOME reports its Cancel button as a failure without a reason; after a time in which only a person
answers, that is taken as "no". Every session is closed, also after a refusal, else Plasma calls it as well.
Hyprland shows no keys; people bind the plain id there. No keys then mean "not known", and a press is what
shows that a shortcut works.

After a "no" the shortcut goes on with its old keys, and Settings shows them again. GNOME still knows the old
id then. Plasma forgets at any answer what was not in the request, so the old id is in it beside the new one,
and one more bind without a dialog drops the id that is not needed. Plasma names the keys in the language of
the desktop; `org.kde.kglobalaccel` tells them as Qt's numbers. GNOME puts them into a translated sentence,
and what cannot be read out of it is looked up in dconf. Keys that cannot be read count as others.
KWin never calls Shift with a digit or Plus, as it looks for the character without Shift, so these are
refused on Plasma without asking. So are letters and digits that no layout of the user has without Shift: the
digits of a French keyboard, and letters where there is only a Russian layout. A dialog of GNOME can be answered after Farscreen has quit; the next start
takes what it finds in dconf with the wanted keys. The state lists the shortcuts that do not work
(`idleShortcuts`), and Settings says so beside their keys.

Plasma's dialog ends with Farscreen, and the settings have the new keys by then. The program can end at any
moment of a change, so each choice is in the notes (`asked`) before anything else happens, also one that waits
behind a dialog, and the id is added before the desktop is asked for it. The next start looks that id up: with
keys the answer was yes, and else it goes back to the old keys and says so. In GNOME it goes back only when no
dialog can be open. The line goes when the desktop has given the keys, or when a start finds the old ones in
the settings. The file is replaced as a whole. GNOME and Plasma give the same keys to both shortcuts and call
one of them. The one that has them already keeps them, and the other one is refused.

The desktops, X11 and Windows look for the letter and not for its place, so Settings record the letter that
the layout gives (`characterOf` in `src/ui/logic.ts`). Where that is no Latin one, the place on an American
keyboard counts, as on X11 and GNOME. Digits go by their place, as French keyboards have them behind Shift.
On a Turkish keyboard, Shift with the key of the dotless ı gives a plain I. The page cannot tell it from the
other I, so the shortcut then works with the key of the i.
Keys of the numeric pad are others for all of the Linux desktops, so there they are refused.

An id that the desktop does not know opens a dialog, also at a start, for example after the user removed all
shortcuts in the desktop's settings. So Farscreen first looks at what the desktop knows: Plasma lists it in
a new session, and GNOME has it in dconf (`/org/gnome/settings-daemon/global-shortcuts/app.farscreen/`), as
its portal does not tell. GNOME leaves a shortcut without keys out of its answers and signals. A session is
never closed while its dialog is open: GNOME's back end crashes when that dialog is answered. A choice made
meanwhile waits for the answer.

The front end (`xdg-desktop-portal`) and the back end of the desktop can each start again alone, and with
either the keys are gone, so both names are watched. The front end takes the app id only as the first call
of a connection, so each one gets a new connection. When it was only the front end, GNOME's back end goes on
naming the old session with every key, and that session is closed in the back end directly. If its dialog
may still be open, that waits until the back end names it with a key. After five ends in a row nothing is
asked for until the user chooses a shortcut again.

A window without an activation token may not come to the front. A panel that is open but covered is therefore
hidden and shown again, which the desktops allow.

GNOME takes the click on a button of a notification for a start of Farscreen, and starts nothing again until
that has ended, or 15 seconds have passed. A window ends it. "Quit Farscreen" opens none, and GTK 3 cannot
say it otherwise on Wayland, so `shell/src/display/startup.rs` sends the one request itself.

### The process

- **One copy.** The first one holds a lock and listens on a socket in `XDG_RUNTIME_DIR`. A second one
  passes on the token of its launcher and ends. A copy that is about to end closes its socket first, and
  a second one then waits up to 15 s for the lock and takes over. One that hangs is named in a message.
- **Ends in order** on SIGTERM, SIGINT and SIGHUP. What was ignored at the start (`nohup`) stays ignored.
  A second Ctrl+C ends it at once; a second SIGTERM does not.
- **When the display dies** it ends in order too. On Wayland GDK then calls `_exit`, but writes a line first, and
  our writer of GLib's log does not return from that before the shutdown is done (`ShellOptions::finish`).
  GTK and GDK also wait inside their own functions, for the token that brings a window to the front for
  example, and there some wait for ever once the connection has ended. The main loop does not turn again then.
  So the thread `farscreen-lookout` watches the connections and the signals as well
  (`shell/src/display/lookout.rs`). When one of them says that the program has to end and the main loop has not
  begun with that after 2 s, or is not done 5 s after it began, the thread ends the program in order without
  it. A main loop that only stands still is no reason.
- **Memory.** glibc is held to 2 heaps, maps blocks from 1 MB on their own, and gives freed memory back
  when nothing is sent. Private memory, measured: about 15 MB in the tray, 8 MB after sending, 25 MB after
  the panel was open once, because GTK and WebKitGTK cannot be unloaded.
- **Threads.** `PR_SET_PDEATHSIG` acts when the *thread* that started a child ends, so media starts them
  all on `farscreen-children`, which lives as long as the program. `farscreen-desktop` speaks D-Bus.
- **Messages without a page** are GTK dialogs (`farscreen_shell::show_message`) and lines on stderr.
- **Files.** WebKitGTK's are in `<data>/shell`, in place of `webview2`. A settings file that cannot be read
  is renamed to `.bad`, and the user is told. As root, Farscreen does not start with the data folder of
  another user.
- **X11 input** keeps a note of borrowed keycodes and held buttons in the root window property
  `_FARSCREEN_INPUT`, so that the next start can undo what a crash left behind.
- **Adapters.** The sockets of the search are opened again when an adapter has a new interface index, also
  if its address is the same: the kernel has then dropped their groups.

### Tests

`crates/engine/tests/desktop.sh <command>` gives a private X server, D-Bus and PipeWire. CI runs the
ignored tests through it ("cargo test on a desktop"), after the default ones. `peers/chrome.ts` drives a
real Chrome in the end-to-end tests, and shell's `tests/wayland.rs` and one test of app run in a headless sway
(1.7 or newer).
CI builds on Ubuntu 22.04 for its glibc. The PipeWire 0.3 there cannot play the desktop's part
(`pipewiresink` hands out no pictures), so CI leaves out the tests of the portal, and two of sound.

### Errors

`VideoError`, `CodecError`, `AudioError`, `RtcError` and `ShellError` keep their variants. Where the
Windows variant carries a `windows::core::Error`, Linux has `System { what: &'static str, detail:
String }` (`cfg(target_os = "linux")`), and `Device(String)` in `AudioError`.
`VideoError::Refused`, `NeedsDialog`, `Missing`, `NoAnswer`, `Interrupted` and `Busy` exist on Linux only.
