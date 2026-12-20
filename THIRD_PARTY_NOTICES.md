# Third-party notices

Farscreen is licensed under the GNU General Public License, version 3 or (at your option) any
later version (GPL-3.0-or-later). The full license text is in `LICENSE`.

Farscreen includes code ported from the following projects. Each ported file names its source in
an attribution header.

## doubletake

- Source: https://github.com/omarroth/doubletake
- License: GNU Lesser General Public License v3.0 or later (LGPL-3.0-or-later); earlier releases
  (v0.3.2 and before) were GPL-3.0-or-later. LGPL-3.0 section 2 lets the code be conveyed under
  the GPL, which is how Farscreen includes it.
- What was ported: the FairPlay SAP implementation used for AirPlay screen mirroring (modified
  MD5 compression, SAP hash, FairPlay message cipher and its round keys, the white-box exchange
  tables, the m1..m4 exchange, the `ekey` key wrap and the receiver side used by the tests), and
  the AirPlay 2 mirroring session layout (SETUP sequence, stream descriptors, 128-byte mirroring
  frame headers, stream key derivation for AES-CTR and ChaCha20-Poly1305, NTP/PTP time stamping).
- Ported files:
  - `src/main/receivers/airplay/mirror/fairplay/tables.ts` (from `internal/airplay/fpsap_tables.go`)
  - `src/main/receivers/airplay/mirror/fairplay/primitives.ts` (from `fairplay_md5.go`,
    `fairplay_sap.go`, `fairplay_message.go`)
  - `src/main/receivers/airplay/mirror/fairplay/fpsap.ts` (from `fpsap.go`, `fairplay_crypto.go`,
    `fairplay.go`, `receiver_fairplay.go`)
  - `src/main/receivers/airplay/mirror/session.ts`, `stream.ts`, `clock.ts` (protocol layout
    rewritten from `mirror.go`, `client.go`, `compatibility.go`, `fairplay.go`, `event_channel.go`)
  - `src/main/receivers/airplay/mirror/audio.ts` (mirroring sound: RTP packet layout, AES-CBC and
    ChaCha20-Poly1305 packet protection, sync packets and retransmissions, from `audio.go` and
    `mirror.go`)
  - The mock receiver `test/airplay/mirror-mock.ts` follows the same layout from the receiver side
  - Test vectors in `test/airplay/fairplay.test.ts` (from the `*_test.go` files)
  - The Rust version in `rust/crates/fairplay` (`tables.rs`, `md5.rs`, `sap_hash.rs`, `message.rs`,
    `exchange.rs`, `session.rs`, `tests.rs`), ported from the TypeScript files above. It is a
    separate library under LGPL-3.0-or-later; its `NOTICE` file maps each file to its Go original

doubletake credits the open-source playfair project (https://github.com/FDH2/UxPlay, `lib/playfair`,
GPL-3.0) as the reference implementation that several of its FairPlay test vectors were checked
against. No playfair code is included in Farscreen.

## open-airplay

- Source: https://github.com/parsakhaz/open-airplay
- License: GPL-3.0
- Used as documentation only (its notes on a Windows mirroring sender confirmed on an Apple TV);
  no code was copied.

## Libraries included in the app

These are permissively licensed and compatible with the GPL. Their notices follow.

- **Electron** (MIT) is the app's runtime. Its own `LICENSE` and Chromium's `LICENSES.chromium.html`
  are installed next to `Farscreen.exe`.
- **electron-updater** and its dependencies (MIT, ISC, BlueOak-1.0.0, Python-2.0) are installed
  unchanged inside the app, each with its own license file.
- **preact** and **ws** are compiled into Farscreen's own scripts:

### preact

```
The MIT License (MIT)

Copyright (c) 2015-present Jason Miller

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### ws

```
Copyright (c) 2011 Einar Otto Stangvik <einaros@gmail.com>
Copyright (c) 2013 Arnout Kazemier and contributors
Copyright (c) 2016 Luigi Pinca and contributors

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

## Not included

ffmpeg and the Virtual Display Driver are separate programs that Farscreen finds and runs if you
install them yourself; they are not part of Farscreen or its installer.
