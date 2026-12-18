/**
 * Screen mirroring clocks: frame timestamps on the receiver's time line.
 *
 * Protocol knowledge from doubletake (https://github.com/omarroth/doubletake, LGPL-3.0-or-later),
 * mirror.go (mediaClock, compactTimestamp, frameTimeAt). Rewritten in TypeScript; this file is
 * distributed under GPL-3.0-or-later as part of Farscreen (see THIRD_PARTY_NOTICES.md).
 *
 * Timestamps are "compact NTP" values: seconds << 32 | fraction.
 *  - NTP sessions: the receiver probes our timing port; we answer with Unix time + the NTP epoch,
 *    and the receiver subtracts that epoch again, so frame timestamps are plain Unix time.
 *  - PTP sessions: the receiver's clock is anchored from the X-Apple-RequestReceivedTimestamp and
 *    X-Apple-ProcessingTime headers of its SETUP and /feedback answers (milliseconds on its PTP
 *    time line), no PTP stack needed. Frames also carry the time line id (the receiver's ClockID).
 */

/** Unix time in milliseconds with sub-millisecond precision. */
export function nowMs(): number {
  return performance.timeOrigin + performance.now()
}

const FRAC = 2 ** 32

/** Milliseconds as a compact NTP value (seconds << 32 | fraction). Negative values clamp to 0. */
export function compactTimestamp(ms: number): bigint {
  if (!(ms > 0)) return 0n
  const sec = Math.floor(ms / 1000)
  const frac = Math.min(FRAC - 1, Math.floor(((ms - sec * 1000) / 1000) * FRAC))
  return (BigInt(sec) << 32n) | BigInt(frac)
}

/** Inverse of compactTimestamp (for tests and diagnostics). */
export function timestampMs(ts: bigint): number {
  return Number(ts >> 32n) * 1000 + (Number(ts & 0xffffffffn) / FRAC) * 1000
}

export class ClockUnavailable extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'ClockUnavailable'
  }
}

/** Receiver time (ms on its PTP time line) from the timing headers of one of its answers. */
export function receiverTimeMs(headers: Record<string, string>): number | null {
  const received = headers['x-apple-requestreceivedtimestamp']
  const processing = headers['x-apple-processingtime']
  if (!received || !/^\d{1,15}$/.test(received) || !processing || !/^\d{1,9}$/.test(processing)) return null
  return Number(received) + Number(processing)
}

export class MirrorClock {
  readonly protocol: 'NTP' | 'PTP'
  /** PTP: receiver time (ms) at local time anchorLocal (ms). */
  private anchorRemote = 0
  private anchorLocal = 0
  private timeline = 0n
  private last = 0n

  constructor(protocol: 'NTP' | 'PTP') {
    this.protocol = protocol
  }

  get ready(): boolean {
    return this.protocol === 'NTP' || (this.timeline !== 0n && this.anchorLocal > 0)
  }

  get timelineId(): bigint {
    return this.timeline
  }

  /** PTP: the receiver's SETUP answer (timingPeerInfo.ClockID plus timing headers). */
  configure(clockId: bigint | null, headers: Record<string, string>, receivedAt: number): void {
    if (this.protocol !== 'PTP') return
    if (clockId !== null && clockId !== 0n) this.timeline = clockId
    this.reanchor(headers, receivedAt, true)
  }

  /** PTP: a newer time line announced on the event channel (updateTimingPeerInfo). */
  setTimeline(clockId: bigint): void {
    if (clockId !== 0n) this.timeline = clockId
  }

  /**
   * PTP: a later answer (POST /feedback) refines the mapping. Never moves the clock backwards:
   * network delay makes a fresh sample look older than the mapping in use.
   */
  reanchor(headers: Record<string, string>, receivedAt: number, initial = false): boolean {
    if (this.protocol !== 'PTP') return false
    const remote = receiverTimeMs(headers)
    if (remote === null) return false
    if (!initial && this.anchorLocal > 0 && receivedAt >= this.anchorLocal) {
      const projected = this.anchorRemote + (receivedAt - this.anchorLocal)
      this.anchorRemote = Math.max(remote, projected)
    } else this.anchorRemote = remote
    this.anchorLocal = receivedAt
    return true
  }

  /** PTP: receiver time (ms on its time line) of local time `localMs`; null until known. */
  remoteMs(localMs: number): number | null {
    if (this.protocol !== 'PTP' || !this.ready) return null
    return this.anchorRemote + (localMs - this.anchorLocal)
  }

  /**
   * Presentation timestamp of a picture captured at `captureMs` (local Unix ms), `leadMs` ahead
   * of it. Strictly increasing: the receiver decodes in timestamp order.
   */
  at(captureMs: number, leadMs: number): { timestamp: bigint; timeline: bigint } {
    let ms: number
    if (this.protocol === 'PTP') {
      if (!this.ready) throw new ClockUnavailable('The receiver clock is not known yet.')
      ms = this.anchorRemote + (captureMs - this.anchorLocal) + leadMs
    } else ms = captureMs + leadMs
    let ts = compactTimestamp(ms)
    if (ts <= this.last) ts = this.last + 1n
    this.last = ts
    return { timestamp: ts, timeline: this.protocol === 'PTP' ? this.timeline : 0n }
  }
}
