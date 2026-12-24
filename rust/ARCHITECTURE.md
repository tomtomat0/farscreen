# Architecture of the Rust version

This document settles every decision that more than one port shares. Read `SPIKE.md` first. It was written against commit d1f63cb plus the uncommitted work in `crates/{model,rtc,shell,video}` of 2026-12-19, then corrected after a review while core was built, after the reports of wave B (packages 1 to 4, 6, 9, 13, 14, 16 to 18, 20, 21 and 23) and after those of wave C (packages 5, 7, 8, 10 to 12, 15, 19 and 22, each built and then reviewed). Where it and the code of core differ, the code counts. It describes Windows; what is different on Linux is in `LINUX.md`.

Words used for evidence: **measured** (run on the development laptop, method given), **read** (seen in source, not run), **estimate**. Paths like `core/types.ts` are relative to `src/main`.

## 1. Crates

Every crate is `farscreen-<name>` in `rust/crates/<name>`. "Lines" is an estimate without tests unless the crate exists.

| Crate | Responsibility | Replaces | May depend on | Lines |
|---|---|---|---|---|
| model | State, commands, settings, web messages, validation | `src/shared/{model,commands,ipc,web}.ts`, `shell/settings.ts`, `server/validate.ts` | nothing of ours | 2600, exists |
| core | Contract (section 3), events, state hub, command bus, notices, log, shutdown helpers, test fakes | `core/*`, types of `shared/engine.ts` | model | exists: 3800 with its tests, and 2900 for the fakes and theirs |
| net | Addresses, network list, HTTP client, TLS settings, precise pacing timer | `server/network.ts`, all `fetch` and `http.request` use | core | exists |
| crypto | AES-CBC/CTR/GCM, SRP, RSA-OAEP, HKDF, digest auth | `receivers/airplay/crypto.ts`, `receivers/raop/crypto.ts` | nothing of ours | exists |
| fairplay | FairPlay handshake. **LGPL-3.0-or-later**. Uses aws-lc-rs itself (AES-128-ECB, HMAC-SHA1, SHA-512), not our crypto crate | `receivers/airplay/mirror/fairplay/*` | nothing of ours | exists |
| store | farscreen.json, secrets, lock file | `shell/store.ts` | core | exists |
| server | HTTP, WebSocket hub, pages, published files, phone remote | `server/*` except network and validate | core | exists |
| discovery | mDNS, SSDP, registry, pinned receivers | `discovery/*` | core, net | exists |
| cast | Cast driver | `receivers/cast/*` | core, net | exists |
| dlna | DLNA driver | `receivers/dlna/*` | core, net | exists |
| browser | Driver for browser pages | `receivers/browser/*` | core | exists |
| raop | AirPlay 1 sound, ALAC framing | `receivers/raop/*` | core, net, crypto | exists |
| airplay | Pairing, control connection, mirroring | `receivers/airplay/*` without fairplay | core, net, crypto, fairplay, raop | exists |
| streams | fMP4, MPEG-TS, HLS, live HTTP | `streams/*` without `webm.ts` | core | exists |
| media | Queue, probing, subtitles, ffmpeg, conversions, the ffmpeg decoder for engine | `media/*` | core | exists |
| codec | Media Foundation file reader, AIFF reader, AAC encoder, JPEG through WIC. No ffmpeg | Chromium | core | exists |
| video | Capture and H.264 | `src/capture` | nothing of ours | 4100, exists |
| rtc | WebRTC, system sound, Opus | `src/capture` | nothing of ours | 4000, exists |
| engine | Pipelines, encoder sharing, sources, thumbnails, previews | `engine/*`, rest of `src/capture` | core, codec, video, rtc | exists |
| sessions | Sessions, recovery, playback queue | `sessions/*` | core | exists |
| platform | Virtual display, firewall check, remote input, login item, file picker, keep-awake | `platform/*`, `shell/helpers.ts`, parts of `shell/index.ts` | core | exists |
| update | Update check, download, hand-over to the installer | `shell/updater.ts`, electron-updater | core, net | exists |
| shell | Tray, panel, settings window, hotkeys, power notices | `shell/{windows,tray,tray-menu,placement}.ts` | nothing of ours | 4500, exists |
| app | The program `Farscreen.exe`: wiring, start, shutdown | `main.ts`, rest of `shell/index.ts`, `toasts.ts`, `wording.ts`, `trust.ts` | all | 1200 |

- A crate depends only on crates above it, so there are no cycles. Drivers never depend on each other, except airplay on raop (today `mirror/audio.ts` uses `raop/packets.ts`). Sessions, media, streams and drivers reach each other only through traits of core.
- `#![forbid(unsafe_code)]` in core, crypto, fairplay, server, discovery, the drivers, streams, sessions and update. media has `deny(unsafe_code)` and allows it in one module, `tools/job` (the job object for ffmpeg, its kernel32 functions declared by hand until media gets the `windows` crate, 11.1; on Linux `prctl` and signals). net needs `unsafe` in two small modules (adapter list, precise timer), store in one (DPAPI, Windows only); codec, platform, video, rtc and shell call Windows throughout.
- **fairplay**: `license = "LGPL-3.0-or-later"`, its own `LICENSE` (LGPL and GPL text) and `NOTICE` with the doubletake attribution, taken from `THIRD_PARTY_NOTICES.md`, and an SPDX line in every file. Ported files that stay LGPL get the LGPL header of their origin back, also where the TypeScript copy speaks of conveying under the GPL. It takes and returns bytes and knows nothing of Farscreen. The program as a whole stays GPL-3.0-or-later; LGPL-3.0 code may be linked into it. `mirror/{session,stream,clock,audio}.ts` are our own GPL code, so their port belongs in airplay. Their notices go along.
- **Display rate when porting `mirror/session.ts`** (main c24dde9): an Apple TV 3 reports `refreshRate` as the time of one frame (1/60 s), not Hz. Port `displayRate` and `MIN_MIRROR_FPS` (10) with the same test vectors; never clamp to 1 fps. Reading it as Hz froze classroom projectors on the first picture.
- `spike-e2e` is deleted when engine and app can do what it does. Then `rt-multi-thread` moves from the workspace's tokio to rtc's dev-dependencies, where the example `send.rs` still needs it.
- `RtcSignal` exists twice: in model (`sdp_m_line_index`) and in rtc (`sdp_mline_index`), with the same JSON. The contract uses model's. engine converts in one module and nowhere else.
- `src/ui` and `src/web` stay TypeScript. `npm run build` makes `dist/`, which app embeds.

## 2. Concurrency

### 2.1 Threads

| Thread | Runs | Lives |
|---|---|---|
| main | `Shell::run`: windows, tray, hotkeys | always |
| core | one tokio `LocalRuntime` (`core::local_runtime()`): every service, all sockets except those below | always |
| log | in core: writes the log file | always |
| blocking pool | tokio's, at most 8 threads, 5 s keep-alive, through `core::blocking`: files and short computing (SRP). **Nothing that can hang**. Open: discovery looks up pinned host names with `tokio::net::lookup_host`, which runs here; `DiscoveryOptions::resolve_host` is where net's lookup should go | on demand |
| name lookup | in net: one short-lived thread per lookup (`farscreen-dns`); a caller that gives up discards the answer | per lookup |
| engine control | in engine, one: opens, changes, stops and **drops** every object of video, rtc and codec | first use, ends with the engine |
| thumbnails | in engine, one: `BitBlt` and `PrintWindow`, which can block for ever on a hung window. After 2 s without an answer the thread is given up and a new one takes over, leaving that window out; at most 3 may be lost that way | while somebody watches |
| capture, encoder | in video | while a pipeline exists; video keeps the encoder a little longer |
| rtc | one per WebRTC connection, in rtc | per connection |
| sound | in rtc: one capture thread for all formats, plus one thread with a half-second queue per consumer | while something listens |
| file reader, AAC | in codec and engine, one per pipeline. A Windows call that hangs past codec's 5 s limit leaves its thread behind, detached | per pipeline |
| ffmpeg | in media, started for engine (5.2): one child for the sound and one for the pictures per file pipeline, new ones per seek. engine reads them on one reader thread per file (`farscreen-ffmpeg-reader`), never on its control thread | per pipeline |
| pacer | in raop: one per speaker connection | per connection |
| mirror | in airplay: one for the picture socket and one for sound | per connection |
| input | in platform: `SendInput` in order | first use, ends after 60 s idle |
| file dialog | in platform: `IFileOpenDialog` | while it is open |
| PowerShell, pnputil | in platform: hidden children with a time limit, in a job object that ends them with us | per script |

**Zero tokio worker threads.** Nothing on the core thread is heavy, Node did the same work on one thread, idle workers only cost stacks, and one thread keeps the ordering the TypeScript relies on. Measured: hyper, WebSocket upgrade and a rustls client on such a runtime with non-`Send` services use 0.75 MB private working set after 200 requests (the whole test process).

**Why an engine control thread** (read in the sources): `video::Pipeline` joins its threads when dropped, which can take up to 5 s, and so do `RtcPeer` and `SystemAudio`. A `start` inside `spawn_blocking` cannot be cancelled either. So what core holds (`Rc<dyn Pipeline>`) is only a sender to that thread, also in its `Drop`. A start whose caller has gone away finishes on the control thread and is closed there.

tokio timers are too coarse for media on Windows. Measured: 100 sleeps of 1 ms took 829 ms, of 8 ms 1.56 s. Anything paced (RAOP sends every 7.98 ms, mirror sound) runs on its own thread with `net::PreciseTimer` (a high-resolution waitable timer, as in video; `clock_nanosleep` on Linux) and sends late packets in a burst. Such a thread first calls `net::timer::raise_thread_priority()`, which changes only that thread: at normal priority a busy PC woke it 2.87 ms late (median) and up to 28 ms late (measured, WP1). Never call `timeBeginPeriod`, with one exception: video's `FineTimer` holds `timeBeginPeriod(1)` while a hardware encoder runs, because Intel's encoder otherwise delivers on a 15.6 ms grid and drops or repeats about every 15th picture at 60 fps (measured).

### 2.2 Two planes

- **Control plane** is the core thread. Services are `Rc`, state is in `Cell` or `RefCell`, futures are not `Send`. No `Mutex`, no lock order.
- **Data plane** is the media threads. Pictures and sound go from producer to sender without touching the core thread: encoder callback to `MediaSender` (WebRTC) or to a `Box<dyn VideoWriter>` / `Box<dyn PcmWriter>` (AirPlay). Only HTTP and HLS output passes through core, over a bounded channel (256 packets), because that path is buffered for seconds anyway.
- From a media thread to core: `tokio::sync::mpsc`, bounded for media. Control events go into core's own queues (2.3) at the first step on the core thread, so they are bounded too. From core to a media thread: the thread's own channel. No data is shared under a lock except one published value at a time (`parking_lot::Mutex<Arc<T>>`, held only to clone the `Arc`).
- Blocking work from core: `core::blocking` for files and short computing, the threads of 2.1 for the rest. A dev build logs every poll of the core thread longer than 50 ms.

### 2.3 Events

In `core/src/events.rs`, all single-threaded:

| Item | What it is |
|---|---|
| `Events<E>` | Broadcast of a service: `emit`, `subscribe() -> EventStream<E>` |
| `events() -> (EventSender<E>, EventStream<E>)` | A queue with one listener. `EventSender` can be cloned, so it is also the mailbox of a task: several sources, one order |
| `EventStream::forward`, `Events::forward` | Pass events on into a mailbox until the returned `Lease` is dropped. For a stream, `wrap` gets `None` once when the source vanished without a last event |
| `Lease` | Undoes something when dropped: `new`, `none`, `and`, `keep`. `keep` never undoes and leaks what the lease holds: only for wiring done once |
| `trait Event` | `replaces(&self, older)`, `comes_after(&self, older)` and `is_last(&self)`, all `false` by default. A mailbox message that wraps an event passes them on to it |

**No queue grows without end.** Every event type says through `Event` how it may be shed:

- `replaces`: the new event takes the place of a waiting one with older news (state of the app, statistics, positions, volume, "changed"). So a listener that sleeps finds at most one `AppState`.
- `comes_after`: a waiting event that must be read first. Nothing in front of it is replaced, so values of one step shrink to the newest while the steps keep their order: a position never replaces a different player state, and `Ended` is never replaced.
- Everything else waits in order, at most 1024 per listener. Then the oldest goes and an error is logged: a listener that far behind is a bug.
- `is_last`: the terminal event (`Stopped`, `Closed`, `Ended`). It is never dropped, and nothing is accepted after it.

Rules for every port:

1. **`emit` never calls anyone.** A listener runs later, in its own task, and reads the current state from the service. This replaces "the emitter copies its listener set".
2. **Change state first, then emit.** State is readable the moment an event is seen.
3. **Never hold a `RefCell` borrow across `.await` or while calling another object.** Copy out, drop the borrow, then call. Crates on the control plane set `#![deny(clippy::await_holding_refcell_ref)]`.
4. **One owner per piece of state.** Anything with a life (session, connection, live stream, discovery) is one task with a mailbox and local variables, not shared cells changed by many futures.
5. **Late results need a generation.** Dropping a `Lease` stops new events, but some may already be queued. Messages about a replaceable object carry a counter; the owner ignores old ones.
6. `wrap` only builds a value.
7. **Opened objects have exactly one listener.** Where several need the events, the owner re-broadcasts them: `SharedStreams` in sessions takes the only receiver of a `LiveStream` and passes its events on to each `StreamLease`. It also keeps the final state, and a session that joins late gets it at once.

**One accepted exception to rule 4 (WP11):** the AirPlay control connection (`airplay/src/connection.rs`) keeps its state in one `Rc<RefCell<State>>` inside `Conn`, which wire, event channel, timers and RAOP callbacks reach through `Weak<Conn>`, not in a task with a mailbox. Accepted because the rules that rule 4 protects hold there: no borrow is held across `.await` (clippy's `await_holding_refcell_ref` is denied), every callback copies out before it calls anyone (rule 3), late results are fenced by a generation counter (rule 5), and `load` runs in a spawned task so that a late `/play` answer still gets its `POST /stop`. The review found no defect that came from it, and a rewrite into a mailbox would touch most of the 3600 lines without fixing anything. A new piece of AirPlay state follows the same pattern or moves the connection to a mailbox as a whole; nothing else copies it.

### 2.4 Where the TypeScript relies on its single thread

| Place | What it relies on | In Rust |
|---|---|---|
| `sessions/session.ts` `tail`, `revision`, `SUPERSEDED`, `guard()`, three `AbortController`s | Steps in order; a newer wish discards an older one | The session task of 2.5: one mailbox, connecting and delivery as separate futures in `select!`, controls in a queue. A newer wish drops **only the delivery** |
| `session.ts` interrupt and failure handling on `busy` | Synchronous check and set | The task's local variable, no re-entry possible |
| `sessions/index.ts` `host.removed` called from `close()` | Synchronous callback into the manager | Still a call into the manager (`Host::removed`), which only takes the session out of its list, keeps it among the leaving ones and awaits its `close()` in a task of its own |
| `queue-player.ts` `progress` re-entry, recapture count | Event handler calls back into itself | A message to itself, handled next |
| `sessions/shared-streams.ts` leases | Counting without races | `SharedStreams` with a `StreamLease` per holder; the stream stops as soon as the last lease drops, with no grace time, as today. It is the one listener of the stream and passes its events on (2.3, rule 7); a holder that joins after the end gets only the end |
| `engine/pipeline-handle.ts` `queueMicrotask`, 500 event buffer | Consumers attach late | `Opened`: the queue exists before the object starts |
| `receivers/cast/channel.ts` emits `message` before the request resolves | Order inside one tick | Connection task: status updates are applied before the answer is sent on |
| `discovery/registry.ts` `onReleased` and sync events | Callback into discovery | discovery owns the registry. `set_in_use(id, false)` removes the receiver or schedules its drop itself, no callback. `RegistryEvent` stays `Changed`, `Online`, `Offline` |
| `core/command-bus.ts` synchronous handlers | Effects visible after `execute` returns | `execute` puts the handler into a local task at once. Commands **start in arrival order and then overlap**, so a 20 s `receiver.connect` never holds back `receiver.disconnect`. Where order matters after that, the owner's mailbox keeps it (the session task, the input thread). Effects are visible once the returned task is awaited. Awaiting is optional: dropping it cancels nothing |
| `core/state-hub.ts` `invalidate` in a loop | Coalescing timer | Same 66 ms, in a task |
| `server/pairing.ts` lock-outs, `server/remote.ts` limits | Check and count in one go | No `.await` between check and count |
| `main.ts` HTTP restart chain | Promise chain | One app task handles port changes in order |
| `media/queue.ts` + probe results | Item may be gone | Look the item up by id again after the `.await` |

### 2.5 Cancellation

- A `Task` is lazy: an operation nobody awaits does not happen. Fire-and-forget calls use `core::spawn_logged("what", task)`. **One exception:** `CommandBus::execute` starts the command when it is called; its task only waits for the outcome, and dropping that cancels nothing.
- **`&self` and `'static`:** a service keeps a `Weak` to itself (`Rc::new_cyclic`) or is a thin struct around `Rc<Inner>`, and a method moves a clone into an `async move` block. No `self: Rc<Self>`, no borrowed arguments inside the future.
- **Dropping a `Task` cancels it**, so implementations clean up with guards. `connect`, `open_*`, `create` and `prepare` leave nothing behind when dropped. Requests on a shared protocol connection are written by the connection task; dropping the caller only discards the answer, never half a message.
- **Dropping never blocks.** An object whose end takes time (pipelines, peers, sound) is dropped on its own thread, see 2.1.
- `tokio_util::sync::CancellationToken` only for whole scopes: one for the app, one child per service.
- `close()` says goodbye to the receiver and has a limit of its own. Dropping the object without it may just cut the connection; browser says goodbye on drop as well (a dropped connection or RTC channel behaves like its `close()`).
- Time limits are set by the caller with `core::within` and keep the values of `session.ts`: connect 20 s, request 15 s, prepare 30 s, engine ready 25 s, capture start 62 s, WebRTC 20 s, disconnected 8 s, close 5 s, fetch 15 s, healthy after 30 s; retry after 0.5, 2, 4, 8, 15, 15 s. sessions keeps them in `SessionTimeouts`.

**The session task** (`sessions/session.ts` has three kinds of work with two abort signals, `life` and `wire`; the port keeps that):

| Work | Runs as | Ended by |
|---|---|---|
| Connect, authenticate, wait for a PIN | One future of its own | Only closing the session. A new source chosen while the user types the PIN changes the wish and nothing else |
| Delivery: prepare, start the stream, load | One future, replaced by a newer wish | A newer wish, a lost connection, closing |
| Controls: play, pause, seek, subtitle | An ordered queue, one at a time, next to the delivery | A lost connection, closing. **Not** by a newer wish |
| Volume and mute | Sent at once, beside everything else, newest value wins | Closing |

Connecting and delivery never run at once: delivery starts only on a connection. A command that waits at a PIN or password prompt returns at once (a phone gets `AuthRequired`), it does not hang. Timers set from outside the task wake it. A panic in a session task is caught (`catch_unwind`) and ends that session with an error notice and nothing else.

### 2.6 Shell and core

- `ShellHandler` runs on the main thread. `command` and `event` send to core over `mpsc`; `snapshot` and `tray_state` read the last published `Arc<AppState>` (`StateHub::published`) and serialise it there, so nothing is serialised while no window is open.
- **The shell thread may wait for core, core never waits for the shell thread.** All `ShellHandle` methods only queue or read atomics today (read); they must stay that way.
- The shell waits in two places, each on a one-shot `std::sync::mpsc` channel with a limit: `ShellEvent::Suspend`, 1.8 s (Windows gives about 2 s), and `end_session`, 2.8 s (Windows may end the process as soon as it returns).

**Standby, in this order.** The order matters: a session that only sees its pipeline stop treats that as a failure and starts another one.

1. Without any `await`: `bus.refuse` for every origin, mark all sessions as ending (no recovery, no new step), and call `engine.stop_all()`, whose refusal begins with the call.
2. Together, within 1.8 s: await `sessions.stop_all` and that `engine.stop_all`. The engine calls `video::Pipeline::suspend` and `release_idle`. Whatever is still open then stays with the control thread.
3. On `Resume`: `engine.allow_start()`, drop the refusal, rescan. Sessions do not come back by themselves, as today.

`end_session` does the same after a `store.flush()` and never undoes it.

- `ShellEvent::DisplayOn(false)` does nothing by itself. Keep-awake keeps the display on during video sessions, as today.
- The shell holds the panel open during prompts of Windows with `ShellHandle::system_prompt`. app wraps that into core's `HoldPanel` (`Rc<dyn Fn() -> Lease>`) and gives it to platform, which holds it during the administrator prompt and the file dialog.

### 2.7 Shutdown

The core task runs these in order with `core::run_steps`, each with a limit in ms. An error, a panic or a limit is logged and the next step runs. `core::Watchdog`, on its own thread, ends the process 12 s after quit was asked for. main holds it until the core thread has ended; dropping it calls it off. The step limits add up to 11.4 s and the runtime's `shutdown_timeout` to 11.9 s, so the watchdog only acts when something blocks a thread past its limit.

| Step | Limit | Step | Limit |
|---|---|---|---|
| stop taking commands and events | 100 | discovery | 1000 |
| `store.flush` | 1000 | drivers, in parallel | 200 |
| hide windows and tray icon | 500 | HTTP server | 1500 |
| stop all sessions | 3000 | `engine.stop_all` | 500 |
| sessions | 1500 | platform (power requests, children) | 500 |
| live streams, media, remote | 200 each | `store.flush`, release the lock file | 1000 |

Then `update.finish_quit()` starts the installer if one is ready, `shell.quit()` returns `run`, the runtime is dropped with `shutdown_timeout(500 ms)` and the process ends. The instance guard is released last.

**The installer's hash has a budget of its own.** `finish_quit` hashes the installer again on the core thread, through a handle that denies writing (7.2). Measured once in a debug test build with a warm cache: 1.04 s for 100 MiB; update refuses installers over 1 GiB (`manifest::MAX_INSTALLER`), which would take about 10 s, more on a cold disk or behind a virus scanner. The steps may already use 11.4 of the watchdog's 12 s. So after the last step, and only when an installer is ready, app replaces the shutdown watchdog: it starts a new `core::Watchdog` of 30 s for `finish_quit` and the rest of the end, then drops the 12 s one (`Watchdog` is `Send` and disarms when dropped, so main keeps it in a slot it shares with the core thread, such as an `Arc<Mutex<Option<Watchdog>>>`, and the new one ends the process just as the old one would). If even that runs out, the process ends without starting the installer and the download stays for the next quit; nothing is half installed. Today's installer is about 100 MB.

**`Shell::run` can also return by itself**, when another program closes our windows (`WM_CLOSE`, `WM_DESTROY`) or the message loop fails. So main does not trust it: after `run` it sends core the same quit request, which does nothing when the shutdown already ran, and waits for the core thread under the same watchdog.

Start order: arguments and profile (section 8), instance guard, lock file, log, store, `LocalMute::new(marker).restore()` (3.2, rule 10), core services in the order of `main.ts`, shell. The tray icon must not wait for the network: the server and discovery start after it is shown. Before all of that, app counts starts that did not last (section 7.2).

## 3. Contract

**The code is the contract.** The traits and types that this section used to list are now `rust/crates/core/src/contract/*.rs`, with their rules as doc comments: run `cargo doc -p farscreen-core --open` or read the files. Every trait is object safe, has a fake (3.5) and is used as `Rc<dyn Trait>` by a test in `core/src/testing/tests`. A change to a signature goes through the coordinator.

| File | Holds |
|---|---|
| `contract/basics.rs` | `Result`, `Task`, `Opened`, `BaseDeps`, `AppInfo`, `WallClock`, `Store`, `NetworkInfo` |
| `contract/http.rs` | `HttpService`, `HttpHandler`, `Body`, `Published`, `WebHub`, `WebClient` |
| `contract/engine.rs` | Media types and writers, `EngineClient`, `Pipeline`, `SourcesService` |
| `contract/decode.rs` | media's ffmpeg decoder for engine: `DecodeRequest`, `FileDecoder`, `DecoderFactory`, `PcmChunk`, `Nv12Frame` (5.2); `Send`, unlike the rest |
| `contract/receivers.rs` | `ReceiverRegistry`, `ReceiverDriver`, `ReceiverConnection`, the links, `RaopClient` |
| `contract/streams.rs` | `LiveStreamService`, `LiveStream`, `MediaLibrary`, `PreparedMedia` |
| `contract/platform.rs` | `PlatformService`, `HoldPanel` |

### 3.1 Structs of core

Concrete, because they are pure and need no fake. `BaseDeps::new(app, store, clock)` makes hub, bus and notices and keeps the slices `settings` and `notices` in the state.

- **`StateHub`**: `provide(name, fill)`, `invalidate()`, `snapshot()`, `published()` (the only `Send` part), `events()`. Rebuilds at most every 66 ms and **pushes only a state that differs**, so calling `invalidate` too often costs a rebuild and nothing else. A `fill` that panics keeps the last value of its slice and is logged once. `published()` holds the empty state until the first push and can be 66 ms old.
- **`BaseDeps::device_name()`** is the name other devices see (the setting, else the computer's name). It can change, so it is asked each time; never use `AppInfo::computer_name` for that.
- **Who invalidates.** Every owner, whenever its slice changed. The TypeScript polls three things once a second instead (`main.ts`): whether discovery is scanning, the number of connected phones, the port. Discovery, remote and server must announce those themselves; discovery does (WP6), remote does for phones and codes (WP5, see 3.3), and the port is app's (3.3, remote). Until WP24 has checked them, app keeps a 1 s tick that calls `invalidate()`.
- **`CommandBus`**: `register(types, handler)` panics on a second handler; `unhandled()` lets app check at start that nobody is missing; `refuse(origins, text)` blocks commands while its lease lives (standby, shutdown); `execute` checks the rules for phones, starts the handler at once and turns errors and panics into a `CommandResult`.
- **`Notices`**: as today: at most 6, `Info` for 8 s, the same text only once.
- **Tasks**: `spawn_logged`, `spawn_scoped` (ends with its lease), `supervise` (starts a task of the app again after a panic, waiting longer each time), `blocking`, `within`. A long-lived task is started with one of these, never with a bare `spawn_local`, so no panic goes unseen. `run_steps` and `Watchdog` are for 2.7.
- **`ids`**: `new_id`, `random_id`, `random_code`, `safe_equal` (constant time).
- **`DlnaFeatures`**: the `contentFeatures.dlna.org` header. In core because media, streams and dlna need it.

Rules that go with them:

- **Errors.** Contract methods return `farscreen_model::FarscreenError`: a code, a sentence for the user, and the cause. A crate uses its own `thiserror` enum inside and converts at the contract. The sentence is shown as it is, **also with the code `Internal`**: the TypeScript writes many of those for users. Only a panic gives the general "Something went wrong inside Farscreen." The cause goes to the log.
- **Log.** `tracing` with the target `farscreen_<crate>`; `core::log::Log` writes it to the same file as today, in the same line form, with rotation at 2 MB. No service takes a logger. A dev build may add tracing-subscriber; the program does not need it.
- **Redaction.** `src/main/core/log.ts` removes nothing; the TypeScript relies on every caller to leave secrets out. core now has `redact()`, which the log applies to every line: values behind names like `password`, `pin`, `token`, `secret` or `key` (also in camelCase and at the end of longer names), as JSON (also escaped inside another text), debug prints, headers (`Authorization`, `Cookie`) or URL parameters (`k`, `key`, `code`), AirPlay's SDP keys `rsaaeskey` and `aesiv`, six-digit pairing codes, and `user:pass@` in URLs. It is a net, not a permission: callers still never log secrets, and paths and receiver names do reach the log, as today.
- **Numbers from devices.** `parse::<f64>` accepts `NaN` and `inf`; drivers drop numbers that are not finite.
- **mDNS service types** are written in lower case, with `.local` and without a dot at the end (`_googlecast._tcp.local`), in `MdnsService::kind` and in `ReceiverDriver::mdns_types`. discovery compares them without regard to ASCII case.
- **Command owners** stay as they are: sessions (`source.select`, `receiver.connect`, `.disconnect`, `.setVolume`, `.setMuted`, `.submitAuth`, `.cancelAuth`, `session.*`, `sessions.stopAll`, playback `media.*`), media (queue `media.*`), discovery (`discovery.rescan`, `receiver.addByAddress`, `.forget`), engine (`sources.refresh`), platform (`virtualDisplay.*`, `app.openSystemCast`, `input.*`), server (`remote.*`), update (`app.checkForUpdates`, `.installUpdate`), app (the rest). `ShellHandle::run_window_command` is asked first. The owner of a state slice is the service that owns its commands.

### 3.2 Rules of the engine contract

1. **What may be shared.** The capture of a source is always shared. An encoder is shared only between `Packets` outputs whose `VideoParams`, pacing, key-frame interval, profile and rate control are all equal, and only while they are live: one that is paused beside others gets an encoder of its own with the picture and the size of that moment, and keeps it when it goes on. A change of the quality reconfigures the pipeline of one that is paused; a new one would not have its picture. **Every WebRTC connection and every Mirror has an encoder of its own**: each steers its bitrate, holds pictures back and asks for key frames. `set_paused` concerns one consumer, never the others. rtc has a design for one encoder behind several connections (merge key-frame requests, hold only when all are behind); it may replace this rule only after somebody specified and measured how the bitrate is chosen for viewers of different speed.
2. **Capabilities.** `known_capabilities()` is the remembered answer, for code that cannot wait. Before its first plan a session awaits `capabilities()` once.
3. **Positions** (`FileInput.start_sec`, `Seek`, `PlayerStatus`) always count from the start of the file. The engine does every seek, also the one that starts ffmpeg again. `PlayerStatus.error` carries the text for the user.
4. **Flush.** The engine calls `PcmWriter::flush` on the media thread, in order with the samples, on pause, on seek and when the input changes, for `Pcm` and for the sound of a Mirror. For a file the engine calls `rtc::PcmFeed::flush`, and calls `PcmWriter::flush` when a block arrives with `PcmBlock.flush` set.
5. **Mirror** gets a key frame every `key_frame_every` (10 s today, `MIRROR_KEY_FRAME_MS`) besides those asked for. Its sound is 44.1 kHz in blocks of 352 pairs (`PcmTarget`). When the sound fails the picture goes on, and `Running { sound: false }` says so. If a receiver refuses the sound, `MirrorLink::sound` is `None`.
6. **Writers can be taken once**, by type: `PcmLink`, `MirrorLink` and `RaopLink` hand over the boxed writer itself. Another pipeline needs another link.
7. **One clock, one sample form.** `MediaTime` is QPC in 100 ns steps. rtc stamps with `Instant` and delivers `f32`: engine converts with `MediaTime::from_instant` and `pcm_from_f32`, nowhere else.
8. **`EncodedPicture.config`** is in every picture. video tells it only with key frames, so the engine keeps the last one.
9. **Previews**: `previews()` announces each renewed JPEG with its version. The remote service listens to it; without it the phone's picture never changes.
10. **Silencing this computer** (`AudioParams.mute_local`) is rtc's `LocalMute`, given to `SystemAudio::new(source, Some(mute))` by engine and switched by `SoundTrack::start(.., mute_local)`. It writes a marker file before it mutes, mutes only what was not muted, restores only what is still muted, and keeps the marker for a device that is gone, so a crash or a change of device never leaves a computer silent. Only together with process loopback, which still hears the muted programs. `SystemAudio` restores only once somebody listens, so **app calls `LocalMute::new(marker).restore()` at program start** (2.7), with the marker in the data folder. app does so on the core thread, right after the store and before any service; without a marker file it touches no sound device. **Tests use a fake, never the real device.**
11. **A file that is over** does not end its pipeline or stream: `Player` with state `Ended` tells that. `Stopped(None)` means we stopped it, `Stopped(Some(SourceGone))` that the captured window or screen is gone (TypeScript's `ended` without error).

### 3.3 Structs without a trait, used by app only

```rust
impl Sessions { pub fn new(deps: SessionDeps) -> Rc<Self>;
    pub fn with_timeouts(deps: SessionDeps, timeouts: SessionTimeouts) -> Rc<Self>; pub fn list(&self) -> Vec<SessionView>;
    pub fn selected_source(&self) -> Option<SourceSpec>; pub fn playback(&self) -> PlaybackStatus;
    pub fn auth_prompt(&self) -> Option<AuthPrompt>;
    /// Marks every session as ending before it returns; the task waits for them.
    pub fn stop_all(&self, reason: Option<String>) -> Task<()>;
    pub fn events(&self) -> &Events<()>; pub fn close(&self) -> Task<()>; }
impl RemoteService { pub fn new(deps: RemoteDeps) -> Rc<Self>; pub fn connected(&self) -> u32; pub fn local_key(&self) -> String;
    pub fn pairing_info(&self) -> PairingInfo; pub fn reset_pairing(&self); pub fn set_code_entry_open(&self, open: bool);
    pub fn is_valid_key(&self, key: &str) -> bool; pub fn close(&self) -> Task<()>; }
impl Updater { pub fn new(deps: UpdateDeps) -> Rc<Self>; pub fn info(&self) -> UpdateInfo; pub fn check(&self, manual: bool) -> Task<()>;
    pub fn install_on_quit(&self, relaunch: bool) -> Result<()>;
    /// Whether the installer was started; at most once. app may ignore the value.
    pub fn finish_quit(&self) -> bool;
    /// Ends the schedule and any running check or download; no check starts afterwards. Dropping does the same.
    pub fn close(&self); }
```

Each `XDeps` is `BaseDeps` plus the `Rc<dyn Trait>`s that `wiring.ts` lists for that service. Besides those:

- `PlatformDeps` has `hold: HoldPanel`. app calls `Platform::new` inside the core runtime, before sources and engine. app calls `refresh_virtual_display()` at start and after Resume, and `close()` in the shutdown step "platform". `open_url` opens https, and http only on loopback (so `app.openReceiverPage` passes `http://127.0.0.1:<port>/`); the list of help hosts of `trust.ts` stays with app, which registers `app.openExternal`.
- Discovery: app makes the registry first, `discovery::Registry::new(RegistryDeps { store, state, clock, drop_after, web_drop_after })`, then the drivers, then `Discovery::new(DiscoveryDeps { base, net, drivers, registry }, options)`, then `start()`; `stop()` is the shutdown step and `rescan()` runs on Resume. `SocketOptions::default()` is the release profile (binds 0.0.0.0); a development copy passes `enabled: false`, or with `--lan` `listen_any: false` (section 8).
- browser takes the registry as a lazy `RegistryRef` closure, as the TypeScript did, and takes the hub's receiver pages: nothing else may call `WebHub::receivers`. `BrowserDriver::new` spawns tasks, so it runs inside the core runtime.
- store: `LockFile::acquire(dir, 3 s)` before `JsonStore::open(data_dir, computer_name)`, held until the last step. The store is changed inside the core runtime (its writer task starts at the first change); what is not flushed is lost on drop.
- media: `Library::new(MediaDeps { base, http, decode_probe }, MediaOptions)`. `Library::close` is synchronous; 2.7 gives media 200 ms.
- engine: `Engine::with_decoder(EngineOptions { .. }, farscreen_media::decoder_factory())` in a release; `Engine::new(options)` refuses files that need ffmpeg as `Unsupported`. `Sources::new(&base)` registers `sources.refresh` and provides the slice `sources`. `EngineOptions.mute_marker` must be set for `mute_local` to work (3.2, rule 10).
- update: `UpdateDeps { base, install_dir, github, launcher, quit, first_check, interval }`, on Linux with `open_page` and `program` in place of `launcher`. In a release `GitHub::new(net::Client::new("Farscreen/<version>"), FeedOptions::default(), GitHub::default_pending_dir()?)` and `launcher: Rc::new(SystemLauncher)`; `install_dir: None` for a development copy or without `LOCALAPPDATA`. `Updater::new` runs inside the core runtime and registers `app.checkForUpdates` and `app.installUpdate`. `close()` is the shutdown step "updates" if app wants one. For the check after crashed starts (7.2) app calls `GitHub::find`, `GitHub::download` and `farscreen_update::install` directly, inside a tokio runtime, without `BaseDeps`.
- remote: `RemoteService::new` provides the slice `remote`: it sets `AppState.remotes` and only the fields `server.remote_url`, `server.remote_code` and `server.local_key`. Whoever fills the rest of `server` (port, base URLs, receiver URL, firewall) must **assign its fields and never replace `ServerInfo`**, or the pairing fields vanish depending on the order of providers. remote invalidates on phone connect and leave, code change, reset and network change, but not when the HTTP port changes, which the pairing URL contains: app invalidates after the server started or moved. If `hub.remotes()` was already taken, the service accepts no phones and logs nothing.
- sessions: `SessionDeps` is `base, engine, sources, registry, drivers, live, media`. sessions registers `media.play`, which media's `play = true` relies on.
- engine gets media's ffmpeg decoder from app as core's `DecoderFactory` (5.2), and media gets `FileReader::probe` from app (5.3), so neither depends on the other.
- `UpdateDeps` has the install folder, or `None` for a copy that was not installed. app finds it (registry; on Linux from the path of the program), because update has no `unsafe`.
- **`SourcesService::set_watching` has one user**: app counts who looks (the panel, each phone) as `shareWatching` in `shell/helpers.ts` does. WP24, with the ported case "sources are watched while anybody wants it".

### 3.4 Departures from the TypeScript

| Change | Reason |
|---|---|
| `Task<T>`: boxed, `'static`, not `Send`; no `async fn` in traits, no async-trait | Object safe, and a call can be kept in a `select!` without borrowing the service |
| `Opened { handle, events }` for pipelines, connections, streams, mirror, RTC channel | These have exactly one listener, and listeners that attach late lost events |
| Optional methods became default methods plus `features()` | Rust has no "method missing" |
| Media goes through `Send` writers, not events | Pictures and sound never wait for the core thread |
| `EngineClient` has no `ready` or `lost` | There is no capture process to lose. An encoder failure is `Stopped` of one pipeline |
| `restartRecorder` is gone | Every key frame starts a valid fMP4 fragment; a new HTTP client gets the kept group of pictures |
| `player` input is a file, not a URL | Media Foundation opens files |
| `RecorderFormat` and codec lists are gone | Always H.264 with AAC, Opus, ALAC or PCM |
| `AbortSignal` is gone | Dropping the task |
| `PreparedMedia::dispose`, `Disposable`, `Unsubscribe` are `Lease` or `Drop` | Cannot be forgotten |
| `StateHub::provide` fills fields | Typed without string keys |
| Keep-awake, login item, URLs and the file picker moved to platform | They were Electron calls inside the shell |
| `PcmSink`, `MirrorSink` became links with the writer inside | A writer taken twice would mix two streams |
| `set_value(key, None)` removes | Old plain-text pairing keys have to go |
| `LiveStream::mime` returns a `String` | It changes while the stream runs |
| The state is pushed only when it differs | Cheap polling, quiet phones |
| `from_mdns`, `from_ssdp` are `draft_from_mdns`, `draft_from_ssdp` | Rust reserves `from_*` for constructors |
| discovery: receivers sorted by lower-case name, then exact name, then id (not `localeCompare`); `parse_address` normalises an IP literal; driver calls run under `catch_unwind`; `WSAECONNRESET` and `WSAEMSGSIZE` on a UDP receive are ignored | No locale in Rust; the TypeScript's try/catch; on UDP Windows reports those after an ICMP answer or for an oversized packet, and the socket still works |
| platform: elevation by `ShellExecuteEx` with `runas`, not PowerShell `Start-Process`; the Cast URI read from HKCR, not with `reg.exe`; links and the Cast panel opened by `ShellExecute`, not `explorer.exe`; input on a `SendInput` thread that ends after 60 s idle, not a PowerShell helper with 5 min, so the notice "input helper could not start" is gone; scripts write UTF-8 | Fewer child processes, no text protocol to a helper |
| media refuses paths that are not UTF-8 ("That is not a valid file name.") | They cannot be saved in the queue's JSON |
| store refuses a settings patch with any unusable value as a whole | As `FakeStore` and the TypeScript `settings.update` handler |

**Old names.** `PipelineHandle` is `Pipeline`; `SessionManager` is `Sessions`; `DriverRegistry` is `Drivers`; `dlnaContentFeatures` is `DlnaFeatures::header`; `withTimeout` is `within`; `DiscoveryService` and `DiscoveryBundle` are `discovery::Discovery` with the registry; `HttpServerBundle` is `HttpServer`; `PublishedResource` is `Published`; `PublishFileOptions` is `PublishOptions`; `MediaConvertTarget` is `ConvertTarget`; `DriverDeps` and the `Create*` types are `XDeps` structs and `new`; `CommandHandler` is the closure of `register`; `Logger` is `tracing`; `Subscribable` and `emitter.ts` are `Events`.

### 3.5 Test seams

- `farscreen_core::testing` (feature `testing`, only in `dev-dependencies`) has one fake per trait: `FakeClock`, `FakeStore`, `FakeNet`, `FakeHttp`, `FakeHub` with `FakePage`, `FakeEngine` with `FakePipeline` and `FakeWriter`, `FakeSources`, `FakeRegistry`, `FakeDriver` with `FakeConnection`, `FakeSink` and `FakeChannel`, `FakeRaop`, `FakeLive` with `FakeStream`, `FakeMedia`, `FakePlatform`, `FakeDecoders` (a file decoded without ffmpeg, with a log of opens and seeks), and `fake_deps()` for a `BaseDeps`. They record calls in public fields and send events when the test says so.
- **`Answers`** decides what a fake answers: yes until told otherwise, `fail(code, text)`, or `hold()` until the test calls `release()`. `Held::is_cancelled` tells whether the code under test gave up.
- `FileServer` is a real HTTP server on 127.0.0.1 for files in memory, with ranges, for drivers whose peer fetches what it plays (WP7, WP8). `TempFolder` removes itself. Sample functions (`receiver`, `capture_sources`, `media_item`, `remote_hello` and others) are exported from `testing` directly.
- **Time.** All control-plane code uses `tokio::time`. Tests use `#[tokio::test(flavor = "local", start_paused = true)]`; `settle()` runs tasks until none is ready, and `FakeClock` follows the paused time. `start_paused` needs tokio's `test-util`. The feature `testing` switches it on, so every crate with that dev-dependency has it.
- Paused time jumps ahead while a test waits for a real socket. So logic tests use fakes or `tokio::io::duplex`; tests with sockets use real time and short limits.
- Pacers and clocks are pure functions (`due(now, sent) -> count`) with a thin thread around them; only the function is tested closely.
- Randomness in handshakes goes through a `fn(&mut [u8])` parameter, so the vectors of `test/airplay` apply.

## 4. Server, network, TLS, crypto

### 4.1 Server

hyper 1.13 (`http1` only) directly on the core runtime, `tokio-tungstenite` on the upgraded connection. No axum, no tower, no reqwest: routing is a longest-prefix list of about ten entries, and they require `Send` services or bring worker threads.

Keep every number of `server/*`: port 4747, then the next 19, then any; 400 connections, 64 per address (loopback exempt); header 16 KB and 15 s; keep-alive 15 s; URL 4096. Node's 60 s request limit has no counterpart: requests with a body get `413` and `Connection: close`, and hyper's 15 s header limit covers the head and an idle connection. Hub: hello within 10 s, ping every 6 s and gone after 3, 256 KB per message, 64 clients and 16 per address, 250 messages/s with bursts of 500, 4 MB unsent, 20 invalid messages. Also the redirect from the PC's name to its address.

**Protections that must stay**, each with its ported test:

| Protection | Today in |
|---|---|
| Phones get a state without paths, hosts, ports and `meta` (`projectState`), and no path in the error of a command either (`scrubPaths`) | `server/projection.ts` |
| The address of the request must be a trusted `Host` for `/api` | `server/origin.ts` |
| `Origin` check for WebSockets, before the hello | `server/origin.ts`, hub |
| CORS only for `/media /sub /live /hls`, **not** for `/api/info`, which names this computer | `server/index.ts` |
| `Content-Security-Policy` of our pages, with `frame-ancestors 'none'`, and `X-Frame-Options: DENY` | `server/index.ts` |
| `Content-Security-Policy: sandbox` on published files, so that a file cannot act as our page | `server/files.ts` |
| The key of this computer works only from loopback, and is new at every start | `server/remote.ts` |
| Keys of phones are stored as SHA-256, the pairing key sealed (section 6) | `server/pairing.ts` |
| Keys and codes are compared in constant time (`core::ids::safe_equal`) | `core/ids.ts` |
| Only the commands that `CommandType::refusal_for_remote` allows, checked by the bus | model, core |

**Wire bytes match Node's.** hyper writes header names as spelled in a parsed request it is handed at start (`spelling.rs`: `ETag`, `contentFeatures.dlna.org`, `Sec-WebSocket-Accept` and others), and `wire.rs` adds `Date`, `Connection` with `Keep-Alive: timeout=15`, and `Content-Length` in Node's order. WP4's `every_head_matches_node` compares 27 heads with goldens captured from the TypeScript server (`server/src/tests/node`). Intended differences: 413 for a body (Node: 405 on `/api/info`), `431` for a head over 16 KB (Node: 400), `Content-Length: 0` on the 400 for a broken request line, ETags from SHA-256. **Never call `HeaderMap::remove` on a reply**: it moves the last header into the gap and changes the order on the wire; build a new map. The live answer's headers go `connection: close` first, then content type, cache control, the CORS pair, accept-ranges.

**Hub.** It passes pongs on to `WebClient::incoming` (browser checks with them which tab is alive, so the remote service must ignore them, and does), and `WebOut::close(reason)` sends `Bye { reason }` before it closes. Only a request with both `Upgrade: websocket` and `Connection: upgrade` goes to the hub; one with `Upgrade` alone is served like any other, as Node did. A page counts against the hub's limits (64, 16 per address) from the moment its 101 is decided, so a burst of upgrades cannot pass them, and the place is given back when an upgrade fails. A page that was sent away and does not read is cut 1.5 s after its goodbye, as in the TypeScript.

**Stopping the server** can take up to 1.7 s (the hub waits 1.5 s for goodbyes, then 200 ms), against 1.5 s for the step "HTTP server" in 2.7. `run_steps` logs that and goes on, so nothing hangs; WP24 either gives the step 1.7 s (taken from "hide windows and tray icon", which needs far less than 500 ms) or shortens the hub's wait.

**Pages** come from `include_bytes!`. app's `build.rs` lists `dist/ui`, `dist/web` and `dist/assets` (875 KB) and stops with "run npm run build" when a release build lacks them. Debug builds read `dist/` from disk (`shell::FolderAssets`). One ETag per file, made at build time from its SHA-256.

**Ranges**: single `bytes=` ranges, suffix ranges, `If-Range`, 416 with the size, as in `range.ts`. A file is read in 256 KB pieces on the blocking pool with one piece of read-ahead.

### 4.2 Live streams without chunked encoding

TVs and Cast devices got `HTTP/1.1 200` with `Connection: close`, no length and no chunked encoding. hyper always adds `Transfer-Encoding: chunked` to such an HTTP/1.1 answer (measured), and only omits it for HTTP/1.0.

Decision: for `Body::Live` the server marks the answer as version 1.0 and the socket wrapper, which we need anyway to count connections, writes `HTTP/1.1` in place of the first eight bytes of that head. The wrapper only acts when the handler has set the connection's flag. The flag and the counters are `Arc` atomics: hyper wants the socket of a connection with upgrades to be `Send`, and this is the one exception to the `Rc` rule. Vectored writes stay on: the head is the first slice of such a write. Before the live head the wrapper waits for one flush, so the end of an earlier answer cannot come in front; hyper 1.13 already reads a pipelined request only after the answer before it was flushed (read in `proto/h1/conn.rs`), so the wait is a guard against a later hyper. Tested in WP4: the live answer alone, after a pipelined answer of 1.5 MB, and to a reader with an 8 KB buffer. hyper's `max_buf_size` is fixed when a connection is accepted, so there is **one value for all connections**: 64 KB, which keeps little of a live stream behind a slow reader. Measured with a 512 MB file in a release build and curl: 541 to 697 MB/s, against 77 to 276 MB/s for the TypeScript server.

**Stalled live clients (done in the review of WP4).** streams drops a live client that stops reading at once (its queue freed, the body ended), but hyper polls the body only while it can buffer, so the socket stayed open until the client read again. Now the socket wrapper cuts a `Body::Live` connection whose writes make no progress for `HttpLimits::live_stall` (10 s by default); files and pages are not cut. The TypeScript also destroyed, 5 s after a soft end, a receiver that never read its last bytes.

### 4.3 HTTP client

`net::http::Client`: hyper's client over our own connection, one request per connection, https through tokio-rustls. `Request::get` or `post` with a body cap (1 MiB), a total time limit (15 s, redirects included) and a redirect count (0, so a 3xx comes back as it is; DLNA keeps 0) for every call; `send` gives `local_address` for receivers, `open` a streaming read for the updater. https never redirects to http. Connect, lookup, TLS and timeout errors become `Unreachable`. Used for Cast `eureka_info`, DLNA descriptions and SOAP, and GitHub. Header names go out in title case (`Soapaction`, not `SOAPACTION`); whether every TV accepts that is checked in WP8. Known gap: it ignores a system proxy, which Electron honours for updates.

`net::LanNetwork` is core's `NetworkInfo`: it reads the adapter list from first use every 5 s and emits only when it changes. The default route comes from `GetBestRoute2`, on Linux from netlink, not from the UDP connect of the TypeScript, which could make Windows ask about the firewall. It must be made on the core thread.

### 4.4 TLS and the crypto provider

- **aws-lc-rs is the only provider.** str0m already brings it. rustls 0.23.49 with `default-features = false, features = ["std", "tls12", "aws_lc_rs"]`, always through `ClientConfig::builder_with_provider`; nobody installs a process default. Never enable a `ring` feature. CI runs `cargo tree -i ring -e normal --target x86_64-pc-windows-gnu`, which must find nothing. It finds nothing with the dependencies of all crates declared (run with WP0). `Cargo.lock` does list ring, for other systems.
- **GitHub**: `rustls-platform-verifier` (Windows certificate store), https only, also after redirects.
- **Cast (8009, and eureka on 8443)**: certificates are self-signed and name no host. A `ServerCertVerifier` in net accepts every certificate and every handshake signature without parsing them: a checked signature by an unknown key proves nothing, and webpki refuses some old device certificates. It is called `AnyCertificate` and only cast may use it (`Request::any_certificate()`, and `tls::any_certificate_config()` for the channel on 8009); nothing enforces that at compile time. Nothing secret goes over this line.
- **What aws-lc-rs lacks** (checked in its source), each in crypto only: GCM with a 16-byte IV for AirPlay's legacy pairing (`aes-gcm`, `AesGcm<Aes128, U16>`), MD5 for digest auth (`md-5`), modular exponentiation for SRP (`num-bigint`, on the blocking pool). It does have AES-CBC and CTR without padding, RSA-OAEP with SHA-1, X25519, Ed25519, HKDF and ChaCha20-Poly1305. No other crypto crates.

### 4.5 Sockets

Discovery uses one mDNS and one SSDP socket per address, as today, IPv4 only, with `socket2` for address reuse and the multicast interface. Every listening socket asks the profile (section 8) for its bind address, so test runs stay on 127.0.0.1: discovery's `SocketOptions.listen_any` binds 0.0.0.0 in the release profile and only the addresses `NetworkInfo` lists otherwise. WP6's loopback test sends real mDNS and SSDP on 127.0.0.1, ports 4828 and 4829.

## 5. Replacing Chromium

| Chromium did | Replacement |
|---|---|
| Screen capture, H.264 | `video` |
| WebRTC, Opus, loopback sound | `rtc`. Computer sound excludes our process tree, so files are never played |
| MediaRecorder | `streams`: our own fMP4, MPEG-TS and HLS from H.264 and AAC |
| AAC | Media Foundation's AAC encoder in codec |
| WebM with VP8 or Opus | Nothing. **WebM output is dropped** |
| Hidden `<video>` player | `codec::FileReader` with a pacing clock in engine |
| `getDisplayMedia` sources, thumbnails | Own enumeration. `BitBlt` per display, `PrintWindow(PW_RENDERFULLCONTENT)` per window, hung windows skipped, JPEG through WIC |
| Previews | One picture of a running capture, scaled and encoded with WIC |
| safeStorage | Section 6 |
| Notifications | Balloon of the tray icon (`NIF_INFO`), shown by Windows 10 and 11 as a toast |

### 5.1 Streams

- **AAC**: raw AAC-LC stereo, 96 to 192 kbit/s. codec can encode 44.1 or 48 kHz, but the contract does not carry the rate, and streams writes 48 kHz stereo into ADTS and `esds` (`LiveOptions.aac_sample_rate`). So `Packets` sound is 48 kHz until the coordinator adds the rate and channels to `AacFrame` or `AudioParams`. Measured: 500 frames in 235 ms, first output after the third input. fMP4 and HLS use it raw, MPEG-TS gets ADTS headers from us. `AacFrame.captured` is already net of the encoder delay: Windows' encoder takes it off itself, and codec stamps each frame with the capture time of its first sample (measured, WP16).
- Track ids are fixed: picture 1, sound 2. Without composition offsets in `EncodedPicture`, presentation equals decoding time.
- **fMP4** for Cast and as DLNA fallback, **MPEG-TS** first for DLNA, **HLS** with TS segments first for AirPlay and fMP4 for Cast. One key frame per second, HLS segments of 2 s, 6 in the playlist and 6 older ones kept. Keep the rest of `streams/*`: the broadcaster starts a client at the kept group of pictures, drops it when it is more than max(4 MB, 6 s) behind, a group is at most 32 MB, the first playlist waits up to 12 s for two segments.
- **WebM** is not a live format of the Rust version: `LiveContainer` has only `Mp4` and `MpegTs`, so cast lists fMP4 alone and its port of "live formats, limits and file support follow the device" leaves out the WebM assertions (WP7). The TypeScript listed WebM behind fMP4 only for engines that could not make H.264, and Media Foundation always can: where no hardware encoder works, its software encoder does. A `LiveContainer::Webm` (with VP8 and Opus) would be added only if such an engine appears. Parsing MKV and WebM headers in media stays.

### 5.2 Playing files: the decision

Needed when a receiver cannot play a file itself: AirPlay speakers (PCM), sending files as a live picture. It must work without ffmpeg.

| Test file (20 s, sound) | Media Foundation | symphonia 0.6.1 |
|---|---|---|
| mp3, aac, m4a, flac, wav, alac, ogg vorbis | yes | yes |
| ac3, wma, opus, webm/opus, mkv/ac3, avi/mp3 | yes | no |
| ts | yes | 0.26 s only |
| mp4 with HEVC picture | yes | no |
| aiff | no | yes |
| Licence | part of Windows | MPL-2.0, compatible |
| Pictures | yes | no |

Pictures with Media Foundation, to NV12 on the CPU, 600 of 600 each: mp4/H.264, mp4/HEVC, mkv/H.264, ts/H.264, avi/MPEG-4, in 1.0 to 1.7 s per 20 s of film. webm/VP9 gave none in the spike's synchronous reader; codec's asynchronous reader decodes VP9 and AV1 on the same laptop (measured, WP16).

**Use Media Foundation's Source Reader for sound and picture. No symphonia.**

1. **Asynchronous mode only** (`IMFSourceReaderCallback`). In synchronous mode `ReadSample` never returned at the end of ogg, opus, mkv and webm; in asynchronous mode all ended properly (measured). A reader without an answer for 5 s is an error, not a wait; the hung Windows call keeps its thread, detached.
2. Ogg, Opus, WebM, HEVC, VP9 and AV1 depend on extensions from the Microsoft Store that were installed on the test laptop. Windows N and LTSC may lack them. So `FileReader::probe` decides per file, never a list by extension.

   **Media Foundation itself may be missing**: Windows N has none until the Media Feature Pack is installed, and an import of `mfplat.dll` or `mfreadwrite.dll` would stop `Farscreen.exe` from starting there. GNU ld has no `/DELAYLOAD`, so codec and video open them from System32 at the first use (`mfapi.rs` in each, twins because the crates share nothing; the function pointers stay for the life of the process). **Never call an `MF*` function of the `windows` crate directly**: that brings the import back, and the release script refuses such an exe (7.3). Its types, interfaces and constants import nothing. Without the DLLs, `Runtime::enter` fails before anything is made: codec with `CodecError::NoMediaFoundation` (`Unsupported`, a text that names the Media Feature Pack), video with `VideoError::NoEncoder`. The probe at the start then finds no encoder, so a TV or an AirPlay receiver is refused before a pipeline starts, with TypeScript's "… does not support any live format this computer can produce."; a browser takes WebRTC, which is not refused by the probe, and gets engine's "This computer cannot encode video.". Only the log names the pack there; sound for a TV (AAC) names it to the user, and sound for a browser (Opus) works. `FileReader::probe` then fails for everything but AIFF, which codec reads itself, and media takes that as "Windows cannot play it": it goes on to ffmpeg, or offers it when it is not installed (app's `decode_probe` drops the error, so the pack is not named there). Even with ffmpeg, a film that is played here and sent live needs video's encoder and fails; files sent as they are or converted by ffmpeg do not touch Media Foundation. The TypeScript had no wording that names the cause. Tried with a copy of the debug exe in which the two DLL names were changed, against a DLNA and a browser peer; not on a real Windows N.
3. AIFF: a small PCM reader of our own, in codec.
4. Otherwise ffmpeg, when installed. **media owns finding and running it** (WP15); codec stays Media Foundation only. media puts the path into `FileInput.ffmpeg` when Windows cannot play the file. The decoder is core's contract (`contract/decode.rs`): `DecoderFactory` (`Arc<dyn Fn(&DecodeRequest) -> io::Result<Box<dyn FileDecoder>> + Send + Sync>`), with `FileDecoder::{read_pcm, read_picture, seek, picture_format}`, `PcmChunk` (s16 stereo at 48 kHz) and `Nv12Frame`, each stamped in seconds from the start of the file; `FakeDecoders` in `testing`. media implements it (`decoder_factory()`), app hands it to `Engine::with_decoder`. ffmpeg runs in media's job object as two children per position, sound as s16le on one stdout and pictures as YUV4MPEG on the other, turned into NV12 by media; not through a named pipe. engine opens the decoder on the file's player thread and reads it ahead on one reader thread per file, never on its control thread, because every call may block (opening and seeking up to media's 10 s for the first picture). A read that hangs keeps that reader thread and its ffmpeg until ffmpeg ends or we do; there is no stop handle yet (11.1). The pipe tells no length, so `PlayerStatus.duration_sec` is `None` for such files; sessions keeps the probed `item.duration_sec` before the player's (read in `session.rs`). Every pause is a seek for the player, so with ffmpeg each pause starts a new pair of children and the next play waits for them. Colours are taken as BT.709 from 720 lines up and BT.601 below, video range. Without a decoder the item is `Unsupported` with a text that offers ffmpeg, as today.
5. Seeking uses `SetCurrentPosition`, for ffmpeg a new process. Raw mp3 and AAC seek up to 50 ms off; FLAC seeks decode from the start, so a late seek in a 2 h FLAC may take 10 s (measured). The player starts paused on the first picture, reports every 500 ms and repeats the last picture while paused.

video takes such pictures as `PipelineSource::Frames(FrameFeed)` (`PipelineSpec.source` is an `Option`): NV12 in memory or as textures, paced by the producer, square pixels only. The producer stamps on a clock that never goes back, also across seeks. Sound goes through rtc's `PcmSource` trait (`subscribe(spec, sink)`), which `SystemAudio` and `PcmFeed` implement: engine pushes a file's samples with `PcmFeed::push(samples, due)` and gives the feed to `SoundTrack::start(&dyn PcmSource, media, kbps, mute_local)` in place of the system sound.

**Sources.** video's ids are `screen:<hash of the device path>`, stable across restarts, and `window:<HWND>`. Ids that Electron saved do not match any of them, so the first start after the update has no preselected screen. Thumbnail versions and the last thumbnail of a window that cannot be read now are kept by engine.

### 5.3 Probing and ffmpeg

`parse-*.ts` are ported as they are: they give codec names in ffprobe's vocabulary, which the drivers compare. ffprobe, conversion to files and HLS, embedded subtitles and decoding for engine (5.2) use ffmpeg when it is there, found in the same places; all of that is media's (WP15). `chromiumCanPlay` becomes `FileReader::probe` and `FileInfo::is_playable`. media gets it as a function from app, so it does not depend on codec. `is_playable` cannot see tracks that Media Foundation does not list (FFV1 in MKV), so media compares the result with its own container parse. Child processes belong to a job object that ends with us.

WP14 left three seams in `media/src/library.rs` for WP15, each marked: the body of `MediaLibrary::prepare` (today `Unsupported`, "Playing files on devices is not available in this version yet."), the body of `refresh_tools` (today only the restore of the queue), and the call of `set_tools(tools, ffprobe)` once ffmpeg is found, which also adds or drops embedded subtitles. `entry(id)` gives the probe result, sidecars and cover art. media gets `FileReader::probe` as `DecodeProbe` (`Arc<dyn Fn(&Path) -> Option<Decoded> + Send + Sync>`) and does not use it yet.

The queue is saved under the value `media.queue` as `{version, paths, repeat, shuffle}` and restored at the first `add` or `refresh_tools`, so creating the library reads nothing.

## 6. Settings and secrets

`%APPDATA%\Farscreen\farscreen.json` keeps version 1 and its form: `settings`, `credentials` (receiver id to base64), `pinned`, `values`. Unknown fields are written back. Same 300 ms delay, temp file and rename with 4 tries, `.bad` copy of a broken file, undecryptable secrets kept. `deviceName` is written as `''` when it equals the PC's name. A settings patch with any unusable value is refused as a whole. Keys of `values` and unknown fields come back sorted (no `preserve_order`); Electron reads that. Going back to Electron works as long as no field changes its meaning: a new meaning gets a new key in `values`. Measured in WP3 with Electron 45.8.1 running the real `store.ts`: each side reads and writes back the other's file and opens the other's secrets.

**Secrets keep Electron's form, in both directions.** Measured with Electron 45.8.1:

- A secret is `v10`, 12-byte nonce, ciphertext, 16-byte tag: AES-256-GCM. The key is in `Local State` at `os_crypt.encrypted_key`: base64 of `DPAPI` followed by the 32-byte key wrapped with `CryptProtectData` for the current user, no extra entropy.
- Our own code decrypted Electron's secrets, and Electron decrypted a secret that our own code sealed, also with a `Local State` containing nothing but a key we had made.
- Rules: never change or delete an existing `Local State`. Create it only when it is missing, before the first secret. A file that exists but cannot be read leaves secrets unavailable and is not replaced.
- Departure from 2.2: because `Store` is synchronous, reading `Local State`, calling DPAPI and creating a missing `Local State` happen on the core thread, inside the first `credential` or `set_credential`. That is once per process and a few hundred bytes; the settings file itself is written on the blocking pool.
- WebView2 has a `Local State` of its own, so its folder is `<data>\webview2`. Electron's other folders (`Cache`, `GPUCache` and so on) stay until 0.2.0 is final, then app removes them by name.

**Never two copies.** Electron holds `<data>\lockfile` open while it runs. Measured both ways: opening it without sharing fails while Electron runs, and Electron's `requestSingleInstanceLock()` returns false while we hold it. So the store opens it with share mode 0 and delete-on-close for its whole life, after `shell::acquire_instance`. If that fails for 3 s, app says that an older Farscreen is still running and ends. Only the real data folder needs this, but all profiles do it.

Login item (platform): value `Farscreen` in the `Run` key, written as `"<exe>" --hidden`; Electron's unquoted form is read too. Switching it on deletes the `StartupApproved` value, as Electron did; an odd first byte there means it was switched off in Task Manager. A development copy never reads or writes it. Path and value stay valid after the update, if the exe path is the same (7.1).

## 7. Updates and release

### 7.1 From alpha.2 to Rust

Keep electron-builder for packaging, for every release: `electron-builder --win nsis --x64 --prepackaged <folder>`. Measured with 26.18.0: a folder with a Rust exe gives `Farscreen-Setup-<version>.exe`, its `.blockmap` and `latest.yml`, from the same NSIS template as today. The installer was **not run**.

| Item | Value, and why it stays |
|---|---|
| App id | `app.farscreen.desktop`, so GUID `597c7842-3f17-5941-8eee-2649de727d08` for the uninstall entry |
| Folder, exe | `%LOCALAPPDATA%\Programs\farscreen\Farscreen.exe`. Same path: Windows' firewall rule, the Run value and pinned shortcuts remain valid. The installer is per user and cannot add a firewall rule |
| Feed | alpha.2 reads `releases.atom`, asks for `alpha.yml`, falls back to `latest.yml` (read) and checks SHA-512. There is no `publisherName`, so no signature check. No `app-update.yml` is needed any more |
| Arguments | `--updated /S`, plus `--force-run` to start again |
| Running app | The installer waits about 1.3 s, then ends everything that runs from the folder |
| Electron files | The old uninstaller empties the folder before the new files are copied (read in the template) |
| Our exe | Must accept `--updated`, `--hidden`, `--show-panel`; unknown arguments are ignored. Sets the AUMID to the app id |

- Every later release needs `latest.yml` too, since some copies will still be on alpha.2.
- Settings for the builder go to `rust/installer/builder.json`, so the Electron build keeps its own. It needs a dummy `electronVersion` and `packElevateHelper: false`.
- The path of this working copy is too long for makensis (measured). `scripts/release-rust.mjs` therefore stages in a temp folder: `Farscreen.exe`, `WebView2Loader.dll`, `LICENSE.txt`, `THIRD_PARTY_NOTICES.md`.
- `WebView2Loader.dll` comes from `webview2-com-sys` 0.39.1 in the cargo registry (`x64/`), which `Cargo.lock` pins. SHA-256 `86545b66cdb0603bc26b626fb9ad610cb6e71f28d468f5ea66df23b03dda96d5`; the script checks it. Its licence is open, see section 14.

**Channels.** The channel is the first word of the pre-release part of a version: `alpha`, `beta`, `rust`, or none for a stable version. What each copy installs, always only a version higher than its own:

| Copy | Takes | Basis |
|---|---|---|
| alpha.2 (Electron) | alpha, beta, stable. **Skips `rust`** and every other name | read in `GitHubProvider.js` of electron-updater |
| `0.1.0-rust.N`, opt-in | rust, alpha, beta, stable | ours. With the rule of electron-updater a copy with a channel name of its own only sees that name, and opt-in users would never reach 0.2.0 |
| Rust, alpha | alpha, beta, stable | ours, as today |
| Rust, beta | beta, stable. Never back to alpha | ours, as today |
| Rust, stable | stable | ours, as today |

- Versions compare by semver. `0.1.0-alpha.2 < 0.1.0-rust.1 < 0.2.0-alpha.1`, so an opt-in copy moves on to the first public Rust version by itself. `0.1.0-beta.1` would be lower than any `0.1.0-rust.N`: do not plan one.
- Our updater walks the feed from the newest entry it may take. An entry without `latest.yml` (a release that is still being filled) is passed over and the next one tried.
- **Keep an entry that alpha.2 accepts in the feed.** `releases.atom` shows only the newest releases (about ten, from memory). When `rust.N` builds push the last alpha out, alpha.2 reports "No published versions on GitHub". `release-rust.mjs` reads the feed after publishing and fails loudly when no alpha, beta or stable entry is left; then old opt-in releases have to go.

### 7.2 Our own updater

Newest version that 7.1 allows in `releases.atom`, then `latest.yml` of that release, then the installer. First check after 30 s, then every 4 h; the same states and texts.

- Automatic checks run only while `autoUpdate` is on, and it is **off by default** (main 491d34c). Turning it on checks within 30 s. **Check now** always works and downloads; the download installs on quit or with Restart to update. A saved choice is kept.
- The Rust installer is the normal way to upgrade, including from the Electron version: same app id and folder (7.1), so the old uninstaller removes the Electron files and `%APPDATA%\Farscreen` stays.

- All https from `github.com` and where it redirects. The file name may not contain a path. Size and SHA-512 must match, and the version must be higher than ours; we never go back.
- Download to `%LOCALAPPDATA%\farscreen-updater\pending`. Directly before the start the hash is computed again, through a handle that denies writing and stays open until the installer runs.
- A copy counts as installed when `Uninstall Farscreen.exe` is beside the exe and the uninstall entry names its folder. app looks and passes the folder to update. Others show `unavailable`.
- `latest.yml` is read by a small reader for the fields we use. No YAML crate, no differential download.
- **A version that crashes at the start must be able to leave.** The normal check comes after 30 s, which such a version never reaches. So a release build counts its starts in a small file beside `pending`, before it does anything else, and clears the count after 60 s or at an orderly end. When two starts in a row did not last, the third looks for an update **first**, before engine, discovery, server and WebView2, with only log, store and net, and offers it in a plain message box. Without an update, or when the user declines, it goes on as usual. Part of app (WP24); update offers the check without needing the rest.

### 7.3 Release workflow

Tag `v*` on `windows-latest`:

1. Node 26, `npm ci`, the tag equals the version in `package.json` and in `rust/Cargo.toml`.
2. Typecheck, TypeScript tests, `npm run build`.
3. `rustup toolchain install 1.100.1-x86_64-pc-windows-gnu`, MinGW-w64 and cmake from the runner (versions printed; whether they suffice for aws-lc-sys and opusic-sys is not checked), cache for `~/.cargo` and the target folder.
4. `cargo fmt --check`, `clippy -D warnings`, `cargo test --workspace --locked`.
5. `FARSCREEN_RELEASE=1 cargo build --release --locked -p farscreen-app`, then `objdump -p` must list system DLLs only. The release script checks the same without objdump and fails on a DLL that is not part of Windows, and on a normal import of Media Foundation (5.2).
6. `release-rust.mjs`, with `--publish never`.
7. `gh release create --draft`, upload installer, blockmap and `latest.yml`, then publish. A release is never visible without its `latest.yml`.
8. Ask GitHub what was published: draft, pre-release and "Latest" must be what step 7 wanted.

**"Latest" on the repository page.** `gh release create` gives it to the new release unless told otherwise, and `README.md` links to `releases/latest`.

- Opt-in builds (`rust.N`) always get `--prerelease --latest=false`, or the README would hand them to everybody.
- The first public alphas (`0.2.0-alpha.N`): today's workflow publishes every tag as a full release on purpose, "shown as Latest" (read in `release.yml`). Marking alphas as pre-releases would leave that link on the old Electron version. So they keep today's way, unless the user wants it otherwise (section 14). The updater does not care: the feed contains both.

app's `build.rs` uses `winresource` (windres of MinGW) for icon, version (with `FileDescription` `Farscreen`, which Windows shows as the header of our toasts) and the manifest with per-monitor DPI v2, UTF-8 and long paths.

## 8. Development isolation

`Profile` is chosen once at start. Only a build with `FARSCREEN_RELEASE=1` is an installed app; every `cargo run` is a development copy, so nobody can touch the user's data by accident.

| | Release build | Any other build |
|---|---|---|
| Data folder | `%APPDATA%\Farscreen` | `%APPDATA%\Farscreen-dev`, or `--data-dir` |
| Instance name | `Farscreen` | `Farscreen-dev`, or `--instance` |
| Port | setting, 4747 | 4810, or `--port` |
| Listens on | 0.0.0.0 | 127.0.0.1; `--lan` for real receivers (Windows then asks about the firewall) |
| Discovery | on | off without `--lan`; receivers by `receiver.addByAddress`, which accepts loopback here |
| Updates, login item | on | off |
| Files in `dist/` | embedded | from disk in debug builds |

Development builds also have `--headless --stdio`: no windows, one JSON command per line on stdin, one `AppState` per change on stdout. Black-box tests drive the program with it.

## 9. Tests

| TypeScript | Use |
|---|---|
| `test/cast/mock-device.ts`, `test/airplay/{mock,mirror-mock}.ts`, `test/raop/mock-receiver.ts`, the simulator in `test/dlna/dlna.test.ts` | **Black-box peers.** `rust/peers/<name>.ts` starts one on `127.0.0.1` with `--port`, prints JSON lines (what it received, broken rules) and ends with stdin. `mirror-mock.ts` has such a command line already. Rust tests start them with `node` and are `#[ignore]` without it; CI runs them |
| `test/airplay/{vectors,fairplay}.test.ts`, `test/streams/synth.ts`, parser tests of media and discovery | **Ported**: plain vectors, inputs as files in `tests/data` |
| `test/sessions/*`, `test/server/*` without `page.test.ts`, `test/remote/server.test.ts` | **Ported** with the fakes of 3.5, same names for the cases, so a missing one is visible |
| `test/server/page.test.ts`, `test/remote/{link,logic}.test.ts`, `test/shell/{ui,qr}.test.ts` | **Stay TypeScript**: they test the pages, which stay TypeScript. The QR code is drawn by `src/ui`, so there is none in Rust |
| `test/engine/*.test.ts` | Those about the capture logic, the player and display names go to engine. Those about losing the capture process have no counterpart |
| `test/engine/harness` | Replaced by the tests of video and rtc, and a browser against app |
| `test/core/*` | In core and model (done) |
| Golden files of model | Exist; the JSON of both languages is compared |

Who ports which file is in 11.2.

- The simulators were written against the TypeScript drivers. They show that the port behaves the same, not that a real TV accepts it. `src/` stays until the peers no longer import from it.
- Tests that need a screen, an encoder or WASAPI are `#[ignore = "needs ..."]` and run with `--ignored` on a real PC. Tones stay at amplitude 0.001 or less.
- Tests listen on port 0. Where a fixed port is needed, WP n uses the three from 4810 + 3n.
- **No test may bind an address other than 127.0.0.1**: Windows asks the user about the firewall. `RtcOptions.network = false` keeps rtc there; its one test that lists the real networks is `#[ignore]`.

## 10. Memory

Private working set over all processes, in MB. Bold rows are the limits a release must keep.

| State | Part | MB | Total | Basis |
|---|---|---|---|---|
| Tray only | shell | 1.5 | 1.5 | measured, SPIKE |
| | runtime, HTTP, TLS | 0.8 | 2.3 | measured alone, includes process base |
| | state, settings, log, embedded pages when read | 0.7 | 3.0 | estimate |
| | discovery, mDNS cache, idle AirPlay and Cast code | 1.0 | 4.0 | estimate |
| | **limit** | | **8** | Electron: 210 |
| After the panel was open | shell keeps 1.5, thumbnails dropped | 1.5 | 5.5 | measured, SPIKE |
| Tray, after a session ended | what drivers, streams and sound libraries keep | 5 to 10 | 8.5 to 13.7 | measured 60 s after the end (WP25); it settles there and does not grow over 14 sessions. What is kept is not known |
| | **limit** | | **16** | was a guess of 12 before it was measured |
| Panel open | WebView2 | 54 | 59 | 55 to 59 with the shell, measured |
| | 40 thumbnails of 15 KB | 0.6 | 60 | estimate |
| | **limit** | | **75** | Electron: 227 |
| Panel open while sending 1080p60 | both | 54 + 142 | 196 | sum of two rows; to be measured in WP25 |
| Sound to an AirPlay speaker | tray, WASAPI, ALAC, 1024 packets | 5 | 9 | estimate |
| | from a file: reader | 3 to 7 | 16 | measured for sound only. A test process that opened hundreds of readers levelled off at 14 to 26 MB (WP16); whether 25 holds for a long run is to be measured in WP25 |
| | **limit** | | **25** | |
| File as a live picture, 1080p H.264 | decoder in codec | 78 | | measured, WP16; plus video and the output of the rows below. Limit to be set in WP25 |
| 1080p60 to a browser | video and WebRTC | 127 to 142 | 142 | measured, SPIKE; plus 100 to 150 shared graphics memory |
| | services | 2.5 | 145 | from above |
| | **limit** | | **155** | |
| HLS at 8 Mbit/s | AAC encoder | up to 18 | 163 | measured as 20 for a whole process, partly shared with video |
| | 12 segments of 2 s | 24 | 187 | computed |
| | **limit** | | **195** | |
| Live HTTP at 8 Mbit/s | kept group of pictures, per stream | 1, at most 32 | 164 | computed for 1 s; the cap of 5.1 is for receivers without key frames every second. To be measured in WP25 |

Thumbnails are freed when nobody watches. Closing a pipeline returns its memory when video lets go of the warm encoder: measured 128 MB right after a stop, 47 MB after 13 s, 9.5 MB after 45 s (WP17). Intel's driver leaks 3 to 4 handles per encoder opened, and after a bitrate change every step of the ladder or of the size opens a new one (a stall of 0.15 to 0.3 s each). app's `tests/memory.rs` measures each state. WP25, release build, in MB: tray 3.5, panel open 55.8, panel and 1080p60 to a browser 179.9, tray and 1080p60 to a browser 126.1, AirPlay mirroring 122, HLS 151.8, live HTTP 132.6, sound to a speaker 6.1 and a file to it 10.2, a file as a live picture 189 to 220 (no limit set yet).

Open from WP25: a session with pictures leaves about five handles (video or the display driver); one with sound left two until rtc gave its thread priority back.

## 11. Port plan

### 11.1 Rules

- **WP0 is done.** What it made: every crate with its final dependencies, the contract and core with tests, all fakes. Everything after it runs in parallel.
- `rust/Cargo.toml`, `Cargo.lock` and this document belong to the coordinator. An agent edits only its own crate folder, plus the peers named for it. In its own `Cargo.toml` it may add features of the `windows` crate; who needs another crate asks. Contract changes go through the coordinator, who informs the others.
- Cargo 1.100 warns about dependencies that are declared but not used (`cargo::unused_dependencies`), and misses some, so every removal is checked by building without it. After wave C the coordinator removed every one outside app that cargo's lint or a search of `src` and `tests` found unused, each confirmed by a build without it: `bytes`, `futures-util`, `http` and `percent-encoding` in airplay; `futures-util` and `thiserror` in browser; `serde` in cast; `farscreen-core` and `farscreen-model` in crypto; `bytes` in discovery (found by the review of this clean-up: cargo's lint missed it, and a search for the bare word is fooled by `.bytes()`); `percent-encoding` in dlna; `percent-encoding`, `serde` and `thiserror` in media; `socket2` in net; `percent-encoding`, `thiserror` and `windows-core` in platform; `bytes` and `parking_lot` in raop; `farscreen-net` and `thiserror` in server; `thiserror` and `tokio-util` in sessions; `thiserror` and `tracing` in streams; `http` and `url` in update. Moved to `[dev-dependencies]` because only tests use them: `aws-lc-rs` in airplay, `futures-util` in cast, `bytes` in dlna, `aws-lc-rs` and `socket2` in raop, `socket2` in server (whose second `tokio-tungstenite` line went). `windows-core` stays in codec and rtc: `#[implement]` expands to `::windows_core`, and they do not build without it. Not checked: which `windows` features of platform are unused (its review named candidates; only a build without each can tell). A crate that needs one of these again asks for it.
- **Waiting for the coordinator**: `farscreen-browser` as a dev-dependency of server, for the driver-level case "over a real WebSocket" (WP4); the rate and channels of AAC in the contract (5.1); optionally `FakeHub::receiver_from(hello, remote)`, which browser's tests now emulate with a wrapper. From wave C: `net::resolve` made public, so cast's `Channel::open` (now on tokio's blocking pool, against 2.1), raop (a private copy) and discovery's `resolve_host` use one resolver; `windows` with `Win32_Foundation`, `Win32_Security`, `Win32_System_JobObjects` and `Win32_System_Threading` for media, replacing the hand-declared block of `tools/job.rs`; `MediaTime::now()` (QPC) or another shared clock reading in core, so mirroring maps capture times exactly instead of learning the offset (WP12); `str0m` as a dev-dependency of engine for a test with a connected WebRTC viewer (WP19); a stop handle on `FileDecoder`, for example `fn stopper(&self) -> Arc<dyn Fn() + Send + Sync>`, so that a hung ffmpeg read can be ended (WP15); optionally `num-bigint` as a dev-dependency of airplay (replaces `tests/mock/bignum.rs`) and a `can_stream` per TXT record in `FakeRaop`. Done after wave C: the decoder contract (5.2), `video::Pipeline::capture_failure` (WP19), and the doc lines on `AacFrame.captured` and `WebClient::incoming`.
- One `CARGO_TARGET_DIR` per agent, outside this long path. The coordinator seeds it with a copy of a built one, since aws-lc-sys and opusic-sys compile C code.
- Done means for every package: its TypeScript test cases are ported or listed as not ported with the reason; `cargo fmt -p`, `clippy -D warnings` and tests pass; no `unwrap` outside tests; a public item has a one-line comment; the report says what was not checked.
- **H** marks packages that compile much or need the GPU. At most four of them run at a time.

### 11.2 Packages

"Tests" names the files under `test/` whose cases the package ports.

| WP | Content | Edits | Needs | Tests | Accepted when |
|---|---|---|---|---|---|
| 0 | Skeleton, contract, core structs, fakes. **Done** | `rust/Cargo.*`, new crate folders, this file | model | `core/*`, shutdown case of `shell/helpers` | workspace builds; every trait used through its fake in a test |
| 1 | net. **Done**; open: the platform verifier against a self-signed certificate (`#[ignore]`: Windows may fetch root lists), IPv6, the timer on a CI VM | `net` | 0 | `server/network` | client against a local server with limits, redirects and self-signed TLS; timer error below 1 ms at 8 ms; address scoring cases |
| 2 | crypto and fairplay. **Done**; open: SRP is not constant time (num-bigint); only the client side of SRP exists, so an airplay mock receiver needs server helpers; raop must refuse a digest challenge without a quoted realm | `crypto`, `fairplay` | 0 | `airplay/{vectors,fairplay}` | all vectors byte for byte; licence files; fairplay builds alone |
| 3 | store. **Done**; open: a rename refused by a virus scanner; whether the account-bound fixture `tests/data/electron45/Local State` and its throwaway `key.hex` belong in the public repository | `store` | 0 | `shell/store` | fixtures written by Electron 45 read and written back; broken files; a value set to `None` is gone from the file; lock file held; no real data folder touched |
| 4 | server: HTTP, pages, files, hub. **Done**; open: the driver-level "over a real WebSocket" (dev-dependency, 11.1), answers with an empty body and no length not compared with Node, no socket test at 400 connections. From the review (which fixed the hub's limits for bursts of upgrades, stalled live clients (4.2), `Upgrade` without `Connection: upgrade`, and a page that does not read its goodbye): `every_head_matches_node` failed once in about 12 runs under load (its 300 ms quiet read); an HTTP/1.0 upgrade gets a 101 and then a closed connection; the accept loop retries at once on a lasting accept error; disposing a published in-memory resource does not cut a transfer under way; WebSocket keys are checked by length only and version 8 is refused; an overflowing `bytes=N-` gives a live stream where Node gave 416; `stop` can take 1.7 s (4.1) | `server` without `remote`, `pairing` | 0, 1 | `server/{http,hub}`; those of the protections in 4.1 are **mandatory** | live answer alone, after a pipelined answer above 1 MB, and to a slow reader; range matrix; limits of 4.1; throughput of one large file against today's |
| 5 | server: remote, pairing. **Done**; open: the real `JsonStore` with DPAPI, a real engine's preview versions, a real phone; `sources.watching` is app's (3.3) and the engine's `ready` handler has no counterpart (3.4); `push_state` compares with `PartialEq`, so a NaN in the state would push on every invalidation. Departures: at most 500 input commands running per phone, labels and names path-scrubbed too, keys over 200 bytes refused before hashing, issued keys whose hash is not 43 base64url characters dropped on load. As in the TypeScript, addresses inside free text still reach phones; only paths are scrubbed there (whitespace as JavaScript's `\s`, fixed in review). State and invalidation: 3.3 | `server/src/{remote,pairing}*` | 0; 4 for the last test | `server/remote` (protections mandatory), `remote/server` | the remote service ignores the pongs the hub passes on (4.1); lock-outs with paused time; "a pairing key kept in plain text by older versions is sealed and removed"; a renewed preview reaches the phone; phones never see a path, a host or `meta`, also not in the answer to a command |
| 6 | discovery. **Done**; open: listening on every address never run (on purpose); no tests for reopening after a network change, the 60 s background pass and the re-fetch of descriptions; name lookup on the blocking pool (2.1) | `discovery` | 0, 1 | `discovery/*` | packets on loopback sockets only; every change of "scanning" invalidates the state |
| 7 | cast. **Done**; open: no real Chromecast or Google TV, HLS playback not run; WebM not ported (5.1); host names in `Channel::open` are looked up on tokio's blocking pool until `net::resolve` (11.1); a platform CLOSE or EOF during `open` says "did not answer in time" where the TypeScript said the connection was lost. Departure: a late answer to a stopped LOAD still gets a STOP after the hard LOAD limit. Peer: `cast/tests/support/mock_device.rs` | `cast`, `peers/cast.ts` | 0, 1 | `cast/cast` | peer plays fMP4 and a file from `FileServer`; ping loss; sender kicked out |
| 8 | dlna. **Done**; open: real TVs, live LAN SSDP and unicast M-SEARCH, whether renderers accept the header spelled `Soapaction`. Kept as departures until a real TV needs otherwise: absolute control URLs on a foreign host are refused (the TypeScript moved them onto the description's address), and a `<!DOCTYPE` in a 200 body is refused (the TypeScript skipped it; the parser expands no entities either way). Peer: `dlna/tests/peer` | `dlna`, `peers/dlna.ts` | 0, 1 | `dlna/dlna` | peer plays TS and MP4 from `FileServer`; SOAP faults; description from another host refused |
| 9 | browser. **Done**; open: "over a real WebSocket" (WP24, WP25); `src/web` imports `PROBES` from `formats.ts` and needs its own copy, kept equal to `farscreen_browser::probes()`, once `src/main` goes | `browser` | 0 | `server/browser-driver` | all cases with the fake hub |
| 10 | raop. **Done**; open: real receivers (AirPort Express, shairport-sync), IPv6 and DNS names on a real network, the firewall when UDP binds to the RTSP connection's local address; host names go through a private copy of net's resolver (11.1). The 60 s run passed against the TypeScript receiver through Codex's node adapter `raop/tests/peer.mts` (to be moved to `rust/peers`) and against the Rust mock `raop/tests/mock` (read in the reports; the coordinator ran only the crate's normal tests). The pacer has its own thread, so the TypeScript case "stalled event loop" is a stall seam on that thread | `raop`, `peers/raop.ts` | 0, 1, 2 | `raop/raop` | peer reports no broken rule in 60 s; burst after a 300 ms stall; password; flush |
| 11 | airplay: pairing, control, playback. **Done**; open: no real Apple TV or AirPlay device and no node peer (the peer is `airplay/tests/mock`); the connection state is an `Rc<RefCell>` (accepted, 2.3); in play-queue mode a lost connection during `queue_item` ends the connection, not only the load; a `close()` dropped while mirroring ends leaves the connection marked closing; `legacy_stop_while_play_is_unanswered_stops_the_item_the_receiver_then_starts` failed once in about 13 runs (timing). The review fixed quadratic plist and XML entity decoding, wire writes without a deadline and an overflowing `<date>` | `airplay` without `mirror`, `peers/airplay.ts` | 0, 1, 2 | `airplay/driver` | peer variants legacy, atv, tv; wrong PIN; digest auth |
| 12 **H** | airplay: mirroring. **Done**; open: the async PTP clock wait, cancelling `open` half way, real receivers, the real path from engine to the writers (tests feed made-up pictures and sound); the acceptance test needs ffmpeg and ffprobe and is `#[ignore]`; `parseAvcc` is not ported (the contract hands over Annex B); the read loops of the picture socket and the sound control socket are not capped. Departures: WSAEMSGSIZE on the timing port is ignored, retransmissions are answered only to the receiver's address, `PcmBlock.captured` is not read (sound is timed on arrival, as in `audio.ts`), and the clock learns the offset from capture time to `Instant` until core has `MediaTime::now()` (11.1). Peer: `airplay/tests/mirror_mock` | `airplay/src/mirror`, `peers/mirror.ts` | 2, 10, 11 | `airplay/mirror` | mirror-mock writes a playable H.264 file and the right PCM; after a refusal `live_formats` stops offering mirroring |
| 13 | streams. **Done**; open: AAC rate (5.1); fMP4 has no goldens (the TypeScript has no fMP4 writer) and is checked by parsing back and by ffmpeg | `streams` | 0 | `streams/*` | golden boxes and packets; output of each format opens in ffprobe; slow client dropped; playlist waits; `mime` follows a picture that goes |
| 14 | media: parsers, queue, subtitles. **Done**; open: real media files, a `media.queue` written by Electron, the restore of 5000 paths. Paths that are not UTF-8 are now refused | `media` without `convert*`, `tools`, `prepare` | 0 | `media/{probe,subtitles-queue}`, queue part of `media/library` | all cases |
| 15 | media: ffmpeg, conversion, prepare, decoding for engine (5.2). **Done**; open: a decoder read cannot be stopped (11.1); the 10 s limit for the first picture is not measured against slow exact seeks (4K HEVC in software); `-map 0:v:0` may pick an attached cover picture; untested: HLS with TS segments, HLS encoder fallback, HLS 503 with `Retry-After`, odd segment names, Range and HEAD on a real server (checked through `FakeHttp.published()`); the real-ffmpeg tests other than the killed-parent one pass without ffmpeg; files added before the first `refresh_tools` are probed without ffprobe. Case 8 departs on purpose: engine gets `Recapture` with `FileInput.ffmpeg`, no conversion on loopback | `media/src/{convert*,tools,prepare}`, and the three seams in `media/src/library.rs` (5.3) | 14 | the rest of `media/*`, including cases 3 to 14 of `media/library` | children end with us |
| 16 **H** | codec. **Done**; open: Windows without the Store extensions | `codec` | 0 | none | the files of 5.2 decode to the right length and end in time; AAC opens in ffprobe; JPEG size |
| 17 **H** | video: frame source and snapshots (120 Hz, suspend and warm encoder were done before). **Done**; open: real device removal, real standby, NVIDIA, several monitors, HDR, Windows 10 | `video` | none | none | a fed NV12 picture arrives; no CPU use after suspend |
| 18 **H** | rtc: `PcmSource`, `LocalMute`. **Done**; open: the real `SetMute` was never called, a person must try it once. Sound delay of the sender measured at 36 ms over 10 min; the earlier 460 ms was not reproduced | `rtc` | none | none | a file tone through Opus, at amplitude 0.001; mute logic with a **fake** device: marker before the mute, crash, device gone |
| 19 **H** | engine. **Done**; Codex's review fixed 21 defects and judged it not ready, because Windows Graphics Capture answered "access denied" in its sandbox and 7 hardware tests failed there. Afterwards all 14 hardware tests (`--ignored`), including the 60 s run, 20 restarts, `Packets` sharing and two WebRTC outputs pausing alone, passed on the development laptop (one 2400x1600 screen, 2026-12-21). Open: no WebRTC viewer ever connects (signal round trips, link states, bandwidth, key-frame requests, backlog; needs `str0m` as a dev-dependency, 11.1); "one capture" for two WebRTC outputs rests on video's internal sharing, which exposes no count; `update` is run only for a new file on `Pcm` (not source switches, `VideoParams`, audio changes); previews of a screen nobody captures stay empty; rtc's feedback jobs and downstream command queue are unbounded; the memory test compares medians with 20 MB of slack and would miss about 1 MB per restart; handle counts across restarts are not checked; non-square pixels of files are not corrected; `VideoParams.motion` is unused. A refused capture is told apart from a source that is gone by video's `Pipeline::capture_failure`, with the old guess from the list of sources as fallback. Files that need ffmpeg play through core's `DecoderFactory` (5.2), tested with the fake decoder only | `engine` | 16, 17, 18 | `engine/{capture-logic,capture-player,display-map}`, what still applies of `engine/client` | each output runs 60 s; two WebRTC viewers have one capture and two encoders, and pausing one leaves the other running; two equal `Packets` share an encoder; **dropping 20 pipelines, some while they start, never holds the core thread more than 5 ms**; a hung window costs one thumbnail and nothing else; a late start after `stop_all` is closed; 20 restarts do not grow memory; own windows not listed |
| 20 | sessions. **Done**; open: what the fakes cannot show (PIN cancel, disposal of a recapture, flush counts); `FakeMedia` does not wrap around under `RepeatMode::All` | `sessions` | 0 | `sessions/*` | all cases with paused time, and new ones: the source changes while a PIN is asked for; volume during a 30 s `prepare`; a pause is not lost by a new source; a viewer that joins a finished shared stream hears of its end; `live_formats` without mirroring falls back to HLS |
| 21 | platform. **Done**; open: nothing that changes the PC ran for real (`SendInput`, file dialog, UAC, power requests, `Run` key, the real driver pipe and scripts); input sent in the moment a broken input thread ends is lost (a button held when it panics is now released, review of wave B); unused `windows` features not checked (11.1) | `platform` | 0 | `platform/*`, "switching the virtual display runs inside the hold" | driver pipe against a fake pipe; nothing that changes the PC is run |
| 22 | update. **Done**; open: the real GitHub feed and its redirect, NSIS reading its own exe under our read-only handle, the fallback when a job refuses `CREATE_BREAKAWAY_FROM_JOB`, the system proxy, reserved device names as installer names; a panic in the check task would leave the status at Checking or Downloading; the start counter of 7.2 is app's. Departures: `finish_quit -> bool` and `close()` (3.3), the highest allowed version wins (not the feed's order), at most the 10 newest releases are tried, installers over 1 GiB are refused, and the hash on quit has a budget of its own (2.7) | `update` | 0, 1 | `shell/updater` | a feed fixture for **every row of the channel table** in 7.1, a missing `latest.yml`, wrong hash, size, host and lower version refused; arguments compared, installer never started |
| 23 **H** | shell: balloon (hotkeys and power notices were done before). **Done**; open: bringing the panel to the front after a queued tray or balloon click is untested; `ToastFeed` and `showNotifications` are app's; `ShellEvent::PanelVisible` comes only on a change | `shell` | none | placement, tray menu and tooltip cases of `shell/helpers` | balloon with a test icon; **a click on it opens the panel** |
| 24 **H** | app | `app` | all; starts with fakes after 0 and 4 | the rest of `shell/helpers` | `--headless --stdio`: start, command, shutdown within limits; **no `start` after Suspend until Resume**; end-session with a slow core; `WM_CLOSE` from outside still runs the shutdown; crash count of 7.2; `unhandled()` is empty |
| 25 **H** | End to end. **Done**; open: real receivers, discovery, the handles of section 10 | `app/tests`, `peers` | 24 | none | each peer plays a screen test window and a file; mirroring refused, then HLS; memory table |
| 26 | Release | `scripts/release-rust.mjs`, `rust/installer`, `.github/workflows`, `THIRD_PARTY_NOTICES.md` | 24 | none | dry run gives three files; hash in `latest.yml` right; DLL check; checks of 7.3 |
| 27 | Update test | none | 26 | none | alpha.2 to Rust on another PC or VM: settings, pairings, login item, firewall rule, no Electron files; needs the user |

`rust/peers` holds the node peers of WP25 (airplay with mirroring, browser, cast, dlna, raop) and the test window, viewer and memory meter as a small workspace of its own; its README says how to run them.

### 11.3 Order

| Wave | Light | Heavy |
|---|---|---|
| A (done) | 0, and a commit of the earlier work of video, rtc, shell and model | none |
| B (done) | 1, 2, 3, 4, 6, 9, 13, 14, 20, 21 | 16, 17, 18, 23 |
| C (done) | 5, 7, 8, 10, 11, 15, 22 | 12, 19; 24 begun with fakes |
| D | 26 | 24 |
| E | 27 | 25 |

Critical path now: 24, 25. Package 12 moved from D into C. Packages 4 and 5 share a crate, as do 11 and 12, and 14 and 15: their module files exist, and the first package of the pair owns `lib.rs` (for 15 see its Edits column).

## 12. Third-party crates

Versions were looked up in the registry. Every licence is compatible with GPL-3.0-or-later; Apache-2.0 is so only with version 3. New crates are marked +.

| Crate | Version | Licence | For |
|---|---|---|---|
| tokio | 1.54.2 | MIT | runtime. Features `rt net io-util sync time fs process macros`, and `test-util` through core's `testing`. `rt-multi-thread` is on in the workspace only for spike-e2e and an example of rtc; nothing starts such a runtime |
| + tokio-util, hyper, hyper-util, http-body, http-body-util | 0.7.20, 1.13.1, 0.1.22, 1.1.0, 0.1.5 | MIT | cancellation token, HTTP |
| http, tokio-tungstenite | 1.6.0, 0.30.0 | MIT or Apache-2.0, MIT | contract; WebSocket without TLS features |
| + rustls | 0.23.49 | Apache-2.0, ISC or MIT | TLS. 0.24 exists only as a development version |
| + tokio-rustls, rustls-platform-verifier | 0.26.6, 0.7.1 | MIT or Apache-2.0 | TLS, Windows certificates |
| aws-lc-rs, aws-lc-sys | 1.20.0, 0.48.0 | ISC, Apache-2.0, MIT, BSD-3 | crypto provider |
| + aes-gcm, + md-5, num-bigint | 0.11.1, 0.11.0, 0.4.8 | MIT or Apache-2.0 | 16-byte IV, digest auth, SRP |
| socket2 | 0.6.7 | MIT or Apache-2.0 | multicast |
| str0m, opus, opusic-sys | 0.26.0, 0.4.0, 0.7.9 | MIT or Apache-2.0, the last BSD-3 | WebRTC, Opus |
| windows, windows-core | 0.101.0; shell 0.62.2, as webview2-com wants | MIT or Apache-2.0 | Windows |
| webview2-com | 0.39.1 | MIT | shell only |
| serde, serde_json, thiserror | 1.0.230, 1.0.157, 2.0.21 | MIT or Apache-2.0 | JSON, errors |
| tracing, bytes | 0.1.45, 1.12.2 | MIT | log, buffers. tracing-subscriber 0.3.24 only for examples and tests |
| futures-util, parking_lot, crossbeam-channel | 0.3.34, 0.12.5, 0.5.17 | MIT or Apache-2.0 | streams, media threads |
| + getrandom | 0.4.4 | MIT or Apache-2.0 | ids and codes |
| + base64, percent-encoding, url, httpdate, semver | 0.23.1, 2.3.2, 2.5.9, 1.0.4, 1.0.28 | MIT or Apache-2.0 | text forms, file dates, versions |
| + winresource (build) | 0.1.34 | MIT | icon, version, manifest |

- Not used: symphonia (5.2), image and jpeg-encoder (WIC does it; the latter adds the IJG licence), quick-xml, YAML and plist crates (our small parsers exist and accept exactly what devices send), async-trait, arc-swap, reqwest, axum, ring, webpki-roots.
- WP26 adds the licence texts of all linked crates and of `WebView2Loader.dll` to `THIRD_PARTY_NOTICES.md`, and checks `cargo metadata` against a list of allowed licences. The lock file before WP0 held permissive licences only (read from `cargo metadata`); the 80 crates that WP0 added to it are permissive too (MIT, Apache-2.0, ISC, Unicode-3.0, CDLA-Permissive-2.0). Two of those are in the lock file for other systems only and not linked on Windows: `ring` and `webpki-root-certs`. `WebView2Loader.dll` is not covered by any of this: section 14.
- The notices of the Rust standard library come from the toolchain itself (`rust/installer/std-notices.mjs`, no network). Which crates are in it is read from its compiled `.rmeta` files for our target, their texts from `share/doc/rust/COPYRIGHT-library.html`, and from `COPYRIGHT.html` where the former has none: it leaves out the backtrace crates (addr2line, adler2, miniz_oxide, object). For three crates of Rust 1.100.1 (addr2line, memchr, miniz_oxide) neither file has the exact version, so the notices give the texts of the nearest older one and say so. `notices --check` compares all of this and refuses any other Rust version than `RUST_VERSION` in `notices.mjs`: a new toolchain means changing both and generating again.

## 13. Not verified

- The update from alpha.2 itself and the new installer. `release.yml` publishes a tag as a full release; whether alpha.2 went out that way or by hand is not known (`package.json` says `release`, the last local build says `prerelease`). Look at the release on GitHub before the first Rust one.
- How many entries `releases.atom` has.
- Any real receiver or real network: every wave B test stayed on 127.0.0.1 or fakes. Cast TLS with rustls ran against nothing yet; the mock uses a P-256 certificate.
- Windows without the Store extensions (5.2, item 2).
- A file through engine and the real ffmpeg together: engine is tested with `FakeDecoders`, media's decoder with the real ffmpeg but without engine. Conversions without ffmpeg are not planned.
- Any real receiver for the drivers of wave C: cast, dlna, raop, airplay and mirroring ran only against peers in their own `tests` folders on 127.0.0.1. The node peers under `rust/peers` (WP25) run against the whole program, also only on 127.0.0.1.
- Whether a DLNA TV or Cast device minds the new server in any other way than the encoding of 4.2.
- The estimates in section 10, and whether the 127 to 142 MB of the spike contain things the app will not have.
- The rules of 2.6, 3.2 and 7.2 are designed and covered by acceptance tests, not yet by running code. Of them, core has: refusing commands, refusing starts (in the fake engine), queue limits, writers taken once. The session task of 2.5 runs in sessions, against fakes with paused time.
- Header names in title case from net's client (4.3) and the DLNA headers on the wire against real TVs. Phone commands with numbers beyond a double get no answer (documented in model's `json.rs`).
- Windows on ARM and Windows 10.

## 14. Open questions for the user

1. **Where can the update from alpha.2 be tested?** Answered: on GitHub's machine, by `rust/installer/tests/upgrade.ps1` before every release, with alpha.3. Before that: this PC has Windows Home, without Sandbox, and does other work. Recommendation: a spare PC or a VM, before any Rust release is published, because a bad one reaches every alpha.2 user by itself.
2. **Opt-in builds first?** Recommendation: yes, as `v0.1.0-rust.N`, which alpha.2 ignores, and `0.2.0-alpha.1` only after WP27.
3. **Which real receivers can you try?** Recommendation: at least one Apple TV, one Chromecast and one DLNA TV for WP25. The simulators cannot replace them.
4. **WebView2 missing on old Windows 10 or LTSC?** Recommendation: do not bundle it. The tray works without it, and opening the panel shows a message with Microsoft's download link.
5. **May `WebView2Loader.dll` be shipped?** Answered: yes. The WebView2 SDK (1.0.3800.47, the version of the file) is under a BSD-style licence that allows it with its text, which is now in `THIRD_PARTY_NOTICES.md`. Before that: it is a Microsoft binary beside a GPL program, and `webview2-com-sys` carries no licence text for it (looked). Microsoft's terms were not read for this document. Ways: read them, and if they allow redistribution, list the file in `THIRD_PARTY_NOTICES.md` and either treat it as part of the system's WebView2 or add an additional permission to our licence, which only the holders of the copyright can give; or find the installed runtime without the loader, at the price of our own code. A static library exists in the same crate (`WebView2LoaderStatic.lib`), but that changes nothing about the licence. Recommendation: read the terms first, decide before the first public Rust release.
6. **Should public alphas stay "Latest" on GitHub?** Recommendation: yes as long as there is no stable version, because the README links there. Opt-in builds never are.
