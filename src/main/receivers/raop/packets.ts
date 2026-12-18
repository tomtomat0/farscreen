/**
 * RAOP (AirPlay 1 audio) wire formats: ALAC verbatim frames, RTP audio/sync/timing/resend
 * packets, NTP time, volume and digest strings. Pure functions, no I/O.
 */
import { createHash } from 'node:crypto'

export const SAMPLE_RATE = 44100
export const FRAMES_PER_PACKET = 352
/** 352 frames of s16 stereo. */
export const PCM_BYTES_PER_PACKET = FRAMES_PER_PACKET * 4
export const PACKET_MS = (FRAMES_PER_PACKET * 1000) / SAMPLE_RATE
export const NTP_UNIX_OFFSET = 2208988800
/** Fixed latency receivers add on top of the sync-packet latency (shairport-sync, Apple devices). */
export const RECEIVER_LATENCY_FRAMES = 11025

export const PT_AUDIO = 0x60
export const PT_TIMING_REQ = 0x52
export const PT_TIMING_RSP = 0x53
export const PT_SYNC = 0x54
export const PT_RESEND_REQ = 0x55
export const PT_RESEND_RSP = 0x56

/** Monotonic wall clock for one session: immune to wall-clock jumps. */
export class SessionClock {
  private readonly wall0 = Date.now()
  private readonly perf0 = performance.now()

  /** Wall-clock milliseconds for a performance.now() value. */
  wallAt(perfMs: number): number {
    return this.wall0 + (perfMs - this.perf0)
  }

  nowMs(): number {
    return this.wallAt(performance.now())
  }
}

/** [seconds since 1900, 32-bit fraction] of a Unix-epoch millisecond time. */
export function ntpTime(ms: number): [number, number] {
  const s = Math.floor(ms / 1000)
  return [(s + NTP_UNIX_OFFSET) >>> 0, Math.floor(((ms - s * 1000) / 1000) * 4294967296) >>> 0]
}

/**
 * ALAC "escape" (uncompressed) frame of a stereo 16-bit channel pair element. `pcm` is s16le
 * interleaved L,R with exactly frames * 4 bytes. Without the explicit size the frame is 1412 bytes
 * for 352 frames (what owntone sends), with it 1416 bytes (libraop).
 */
export function alacVerbatimFrame(pcm: Uint8Array, frames = FRAMES_PER_PACKET, explicitSize = false): Buffer {
  const n = frames * 4
  if (pcm.length < n) throw new RangeError('Not enough PCM for one ALAC frame.')
  const hdr = explicitSize ? 7 : 3
  const out = Buffer.alloc(hdr + n + 1)
  out[0] = 0x20
  out[1] = 0x00
  if (explicitSize) {
    out[2] = 0x12
    out[3] = (frames >>> 23) & 0xff
    out[4] = (frames >>> 15) & 0xff
    out[5] = (frames >>> 7) & 0xff
    out[6] = (frames << 1) & 0xfe
  } else {
    out[2] = 0x02
  }
  let o = hdr - 1
  for (let i = 0; i < n; i += 2) {
    const lo = pcm[i]!
    const hi = pcm[i + 1]!
    out[o] = out[o]! | (hi >>> 7)
    out[o + 1] = ((hi << 1) & 0xff) | (lo >>> 7)
    out[o + 2] = (lo << 1) & 0xff
    o += 2
  }
  out[o] = out[o]! | 0x01
  out[o + 1] = 0xc0
  return out
}

/** s16le interleaved -> s16be (L16 payload). */
export function l16Payload(pcm: Uint8Array): Buffer {
  return Buffer.from(pcm).swap16()
}

export function audioHeader(marker: boolean, seq: number, ts: number, ssrc: number): Buffer {
  const h = Buffer.alloc(12)
  h[0] = 0x80
  h[1] = marker ? 0x80 | PT_AUDIO : PT_AUDIO
  h.writeUInt16BE(seq & 0xffff, 2)
  h.writeUInt32BE(ts >>> 0, 4)
  h.writeUInt32BE(ssrc >>> 0, 8)
  return h
}

/**
 * Sync packet: `headTs` (timestamp of the next audio packet) is due at `refMs` (Unix ms) at the
 * sender, and the receiver plays it `syncLatency` frames (+ its own 11025) later.
 */
export function syncPacket(first: boolean, headTs: number, syncLatency: number, refMs: number): Buffer {
  const b = Buffer.alloc(20)
  b[0] = first ? 0x90 : 0x80
  b[1] = 0x80 | PT_SYNC
  b.writeUInt16BE(7, 2)
  b.writeUInt32BE((headTs - syncLatency) >>> 0, 4)
  const [sec, frac] = ntpTime(refMs)
  b.writeUInt32BE(sec, 8)
  b.writeUInt32BE(frac, 12)
  b.writeUInt32BE(headTs >>> 0, 16)
  return b
}

/** Answer to a timing request (0xD2), or null when `req` is not one. */
export function timingReply(req: Buffer, nowMs: number): Buffer | null {
  if (req.length < 32 || (req[1]! & 0x7f) !== PT_TIMING_REQ) return null
  const out = Buffer.alloc(32)
  out[0] = 0x80
  out[1] = 0x80 | PT_TIMING_RSP
  out.writeUInt16BE(7, 2)
  req.copy(out, 8, 24, 32)
  const [sec, frac] = ntpTime(nowMs)
  out.writeUInt32BE(sec, 16)
  out.writeUInt32BE(frac, 20)
  out.writeUInt32BE(sec, 24)
  out.writeUInt32BE(frac, 28)
  return out
}

/** Parsed retransmit request (0xD5), or null. */
export function parseResendRequest(msg: Buffer): { first: number; count: number } | null {
  if (msg.length < 8 || (msg[1]! & 0x7f) !== PT_RESEND_REQ) return null
  return { first: msg.readUInt16BE(4), count: msg.readUInt16BE(6) }
}

/** Wraps an audio datagram, exactly as first sent, as a retransmission (0xD6). */
export function resendPacket(pkt: Buffer): Buffer {
  return Buffer.concat([Buffer.from([0x80, 0x80 | PT_RESEND_RSP, pkt[2]!, pkt[3]!]), pkt])
}

/** Ring of the last sent audio datagrams, indexed by sequence number. */
export class Backlog {
  private readonly slots: Array<{ seq: number; pkt: Buffer } | undefined>
  private readonly mask: number

  /** `size` must be a power of two. */
  constructor(size = 1024) {
    this.slots = new Array(size)
    this.mask = size - 1
  }

  get size(): number {
    return this.slots.length
  }

  put(seq: number, pkt: Buffer): void {
    this.slots[seq & this.mask] = { seq, pkt }
  }

  get(seq: number): Buffer | null {
    const slot = this.slots[seq & this.mask]
    return slot && slot.seq === seq ? slot.pkt : null
  }

  clear(): void {
    this.slots.fill(undefined)
  }
}

/** UI level 0..1 -> RAOP attenuation in dB: -30..0, -144 = mute. */
export function volumeDb(level: number): number {
  if (!Number.isFinite(level) || level <= 0) return -144
  return -30 + 30 * Math.min(1, level)
}

export function volumeBody(level: number): string {
  return `volume: ${volumeDb(level).toFixed(6)}\r\n`
}

function md5(s: string, upper: boolean): string {
  const h = createHash('md5').update(s, 'utf8').digest('hex')
  return upper ? h.toUpperCase() : h
}

/** RFC 2069-style digest as AirPlay receivers expect it (no qop). */
export function digestResponse(o: {
  username: string; realm: string; password: string; nonce: string; method: string; uri: string; upper?: boolean
}): string {
  const up = o.upper === true
  const ha1 = md5(`${o.username}:${o.realm}:${o.password}`, up)
  const ha2 = md5(`${o.method}:${o.uri}`, up)
  return md5(`${ha1}:${o.nonce}:${ha2}`, up)
}
