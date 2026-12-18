/**
 * RAOP (AirPlay 1 audio) client: streams 44.1 kHz stereo PCM as ALAC verbatim frames (or L16)
 * over RTP/UDP, clear or with the et=1 RSA/AES scheme, with digest passwords.
 *
 * Session semantics for callers:
 *  - open() starts the audio clock at once; silence is sent until PCM arrives and whenever the
 *    input runs dry, so the receiver keeps the session.
 *  - sink.write() takes s16le stereo in any multiple of whole frames; sink.flush() drops
 *    everything queued here and at the receiver (RTSP FLUSH) and continues.
 *  - sink.close() and session.close() are the same idempotent teardown (TEARDOWN, sockets).
 *  - onClosed() fires only when the receiver ends the session or the connection drops, never
 *    for our own close().
 */
import type { CreateRaopClient, RaopClient } from '../../core/wiring.ts'
import { canStream } from './plan.ts'
import { DEFAULT_INTERNALS, openRaopSession } from './session.ts'
import type { RaopInternals } from './session.ts'

export function createRaopClientWith(internals: RaopInternals): RaopClient {
  return {
    canStream,
    open: (target, options) => {
      const log = internals.log.child(target.name || target.host)
      return openRaopSession(target, options, { ...internals, log })
    },
  }
}

export const createRaopClient: CreateRaopClient = deps =>
  createRaopClientWith({ ...DEFAULT_INTERNALS, log: deps.log.child('raop') })
