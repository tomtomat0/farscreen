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

doubletake credits the open-source playfair project (https://github.com/FDH2/UxPlay, `lib/playfair`,
GPL-3.0) as the reference implementation that several of its FairPlay test vectors were checked
against. No playfair code is included in Farscreen.

## open-airplay

- Source: https://github.com/parsakhaz/open-airplay
- License: GPL-3.0
- Used as documentation only (its notes on a Windows mirroring sender confirmed on an Apple TV);
  no code was copied.
