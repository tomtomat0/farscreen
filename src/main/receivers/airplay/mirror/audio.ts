/**
 * Sound for AirPlay screen mirroring: the real-time audio stream (type 96) of a mirroring session.
 *
 * Protocol knowledge from doubletake (https://github.com/omarroth/doubletake, LGPL-3.0-or-later),
 * audio.go (AudioStream: buildAudioPacketWithClearPrefixLocked, audioChaChaAAD,
 * nextAudioChaChaNonce, sendSyncPacketAt, handleAudioControlPacket, encodeALACVerbatim) and
 * mirror.go (audio SETUP and keys). Rewritten in TypeScript; this file is distributed under
 * GPL-3.0-or-later as part of Farscreen (see THIRD_PARTY_NOTICES.md).
 *
 * Wire format (UDP):
 *  - data, to the receiver's dataPort from a socket of its own: RTP header (0x80, PT 0x60, seq,
 *    timestamp in samples, SSRC 0), payload = one ALAC frame of 352 stereo samples (verbatim, with
 *    the explicit sample count).
 *     - CoreUtils receivers: ChaCha20-Poly1305 with the 32-byte shk of the audio descriptor; nonce
 *       = 4 zero bytes + 64-bit little-endian counter, AAD = RTP timestamp and SSRC (header bytes
 *       4..12); the packet is header + ciphertext + tag + the 8 nonce bytes.
 *     - FairPlay receivers: AES-128-CBC with the FairPlay stream key and eiv, restarted for every
 *       packet; only whole 16-byte blocks are encrypted, the tail stays clear.
 *  - sync, to the receiver's controlPort from the socket declared in SETUP: once before the first
 *    packet (0x90) and every second (0x80). NTP: 0xd4, playhead RTP, NTP time, current RTP (20
 *    bytes). PTP: 0xd7, playhead RTP, nanoseconds on the receiver's time line, playhead RTP, time
 *    line id (28 bytes). Playhead = current RTP - latency: the sample captured "now" sounds
 *    `latency` later, like a picture shows VIDEO_LEAD_MS after its capture.
 *  - retransmissions: the receiver asks on the control socket (0x80 0xd5 id first count); the
 *    answer is 0x80 0xd6 id + the original datagram.
 */
import { createCipheriv } from 'node:crypto'
import type { Socket as UdpSocket } from 'node:dgram'
import type { Logger } from '../../../core/types.ts'
import type { PcmBlockMeta } from '../../../../shared/engine.ts'
import { alacVerbatimFrame } from '../../raop/packets.ts'
import { seal } from '../crypto.ts'
import { compactTimestamp, nowMs } from './clock.ts'
import type { MirrorClock } from './clock.ts'

export const AUDIO_SAMPLE_RATE = 44100
/** Samples per channel in every packet. */
export const AUDIO_SPF = 352
/** SETUP values of 44.1 kHz stereo ALAC. */
export const AUDIO_CT_ALAC = 2
export const AUDIO_FORMAT_ALAC = 0x40000
const PCM_FRAME_BYTES = AUDIO_SPF * 4
const PT_DATA = 0x60
const PT_SYNC_NTP = 0xd4
const PT_SYNC_PTP = 0xd7
const PT_RESEND_REQUEST = 0xd5
const PT_RESEND_RESPONSE = 0xd6
const HISTORY = 512
const SYNC_MS = 1000
/** NTP epoch (1900) to Unix epoch (1970), seconds. */
const NTP_EPOCH = 2208988800n
/** A jump of the capture's sample count beyond this restarts the time line. */
const MAX_GAP_FRAMES = AUDIO_SAMPLE_RATE

export type AudioSecurity = { kind: 'aes'; key: Buffer; iv: Buffer } | { kind: 'chacha'; key: Buffer } | { kind: 'none' }

/** One RTP audio datagram, encrypted as `security` says. `nonce` is the ChaCha counter. */
export function audioPacket(payload: Buffer, seq: number, rtp: number, security: AudioSecurity, nonce: bigint): Buffer {
  const header = Buffer.alloc(12)
  header[0] = 0x80
  header[1] = PT_DATA
  header.writeUInt16BE(seq & 0xffff, 2)
  header.writeUInt32BE(rtp >>> 0, 4)
  header.writeUInt32BE(0, 8)
  if (security.kind === 'chacha') {
    const tail = Buffer.alloc(8)
    tail.writeBigUInt64LE(nonce)
    const sealed = seal(security.key, Buffer.concat([Buffer.alloc(4), tail]), payload, header.subarray(4, 12))
    return Buffer.concat([header, sealed, tail])
  }
  if (security.kind === 'aes') {
    const whole = payload.length - (payload.length % 16)
    if (!whole) return Buffer.concat([header, payload])
    const c = createCipheriv('aes-128-cbc', security.key, security.iv).setAutoPadding(false)
    return Buffer.concat([header, c.update(payload.subarray(0, whole)), c.final(), payload.subarray(whole)])
  }
  return Buffer.concat([header, payload])
}

export interface SyncFields {
  protocol: 'NTP' | 'PTP'
  first: boolean
  /** RTP time of the sample that sounds at `networkTime`. */
  playhead: number
  /** RTP time of the sample captured at `networkTime` (NTP form only). */
  rtpNow: number
  /** NTP: compact NTP time (1900 epoch). PTP: nanoseconds on the receiver's time line. */
  networkTime: bigint
  timeline: bigint
}

export function syncPacket(f: SyncFields): Buffer {
  const p = Buffer.alloc(f.protocol === 'PTP' ? 28 : 20)
  p[0] = f.first ? 0x90 : 0x80
  p[1] = f.protocol === 'PTP' ? PT_SYNC_PTP : PT_SYNC_NTP
  // Mirroring sessions put 4 here (classic AirPlay audio uses 7).
  p.writeUInt16BE(4, 2)
  p.writeUInt32BE(f.playhead >>> 0, 4)
  p.writeBigUInt64BE(BigInt.asUintN(64, f.networkTime), 8)
  if (f.protocol === 'PTP') {
    p.writeUInt32BE(f.playhead >>> 0, 16)
    p.writeBigUInt64BE(BigInt.asUintN(64, f.timeline), 20)
  } else p.writeUInt32BE(f.rtpNow >>> 0, 16)
  return p
}

export interface MirrorAudioOptions {
  host: string
  dataPort: number
  controlPort: number
  /** The socket whose port went into the SETUP descriptor: sync packets and retransmissions. */
  control: UdpSocket
  /** A socket of its own for the audio data. Owned by the stream. */
  data: UdpSocket
  security: AudioSecurity
  latencySamples: number
  clock: MirrorClock
  log: Logger
}

/**
 * The sender half of the stream. PCM blocks come from a capture pipeline in real time; the sample
 * clock is mapped to local time from their arrival (never later than a block could have been
 * captured), then to the receiver's clock by the session's MirrorClock.
 */
export class MirrorAudio {
  private readonly o: MirrorAudioOptions
  private seq = 1
  /** RTP time of the next packet. */
  private rtp = AUDIO_SPF
  private nonce = 0n
  private readonly history: Array<{ seq: number; packet: Buffer } | undefined> = new Array(HISTORY)
  /** Local time (ms) at which the sample with RTP time `rtp` was captured. */
  private anchor: { ms: number; rtp: number } | null = null
  /** Smallest lateness of a block against the anchor since the last sync (ms). */
  private lateness = Infinity
  private nextIndex: number | null = null
  private timer: ReturnType<typeof setInterval> | null = null
  private running = false
  private closed = false
  sent = 0
  resent = 0

  constructor(o: MirrorAudioOptions) {
    this.o = o
  }

  /** Starts sending (once the first picture went out: the receiver starts audio with video). */
  start(): void {
    if (this.closed || this.running) return
    this.running = true
    this.timer = setInterval(() => this.sync(false), SYNC_MS)
    this.timer.unref?.()
  }

  get started(): boolean {
    return this.running
  }

  /** s16le interleaved stereo at 44.1 kHz, a multiple of 352 sample frames. */
  write(block: Buffer, meta: PcmBlockMeta): void {
    if (this.closed || !this.running || meta.frames <= 0) return
    const now = nowMs()
    const frames = Math.floor(Math.min(meta.frames, block.length / 4) / AUDIO_SPF) * AUDIO_SPF
    if (!frames) return
    // Discontinuity of the capture (pipeline restarted, samples lost): a short gap stays silent
    // on the receiver, anything else starts a new time line.
    if (this.nextIndex !== null && meta.frameIndex !== this.nextIndex) {
      const gap = meta.frameIndex - this.nextIndex
      if (gap > 0 && gap < MAX_GAP_FRAMES) this.rtp = (this.rtp + gap) >>> 0
      else this.anchor = null
    }
    this.nextIndex = meta.frameIndex + meta.frames
    // The first sample of this block was captured no later than this.
    const captured = now - (frames * 1000) / AUDIO_SAMPLE_RATE
    if (!this.anchor) {
      this.anchor = { ms: captured, rtp: this.rtp }
      this.lateness = Infinity
      this.sync(true)
    } else {
      const expected = this.anchor.ms + (((this.rtp - this.anchor.rtp) | 0) * 1000) / AUDIO_SAMPLE_RATE
      const late = captured - expected
      // Earlier than the mapping allows: the mapping was too late (delivery delay at the start).
      if (late < 0) this.anchor.ms += late
      this.lateness = Math.min(this.lateness, Math.max(0, late))
    }
    for (let at = 0; at + PCM_FRAME_BYTES <= frames * 4; at += PCM_FRAME_BYTES) {
      const payload = alacVerbatimFrame(block.subarray(at, at + PCM_FRAME_BYTES), AUDIO_SPF, true)
      this.send(payload)
    }
  }

  /** After a pause or a source switch: the next block starts a new time line. */
  flush(): void {
    this.anchor = null
    this.nextIndex = null
  }

  private send(payload: Buffer): void {
    const seq = this.seq & 0xffff
    const packet = audioPacket(payload, seq, this.rtp, this.o.security, this.nonce)
    if (this.o.security.kind === 'chacha') this.nonce++
    this.history[seq % HISTORY] = { seq, packet }
    this.o.data.send(packet, this.o.dataPort, this.o.host)
    this.sent++
    this.seq = (this.seq + 1) & 0xffff
    this.rtp = (this.rtp + AUDIO_SPF) >>> 0
  }

  /** Maps "now" on the sample clock to the receiver's clock. */
  private sync(first: boolean): void {
    const anchor = this.anchor
    if (this.closed || !anchor) return
    let at: number
    let rtpNow: number
    if (first) {
      at = anchor.ms
      rtpNow = anchor.rtp
    } else {
      // Blocks that kept arriving late mean the sound card runs slower than this computer's
      // clock: follow it slowly, at most a millisecond per second.
      if (Number.isFinite(this.lateness) && this.lateness > 2) anchor.ms += Math.min(1, this.lateness)
      this.lateness = Infinity
      at = nowMs()
      rtpNow = (anchor.rtp + Math.round(((at - anchor.ms) * AUDIO_SAMPLE_RATE) / 1000)) >>> 0
    }
    const network = networkTime(this.o.clock, at)
    if (!network) return
    const packet = syncPacket({
      protocol: this.o.clock.protocol, first, playhead: (rtpNow - this.o.latencySamples) >>> 0, rtpNow,
      networkTime: network.time, timeline: network.timeline,
    })
    this.o.control.send(packet, this.o.controlPort, this.o.host)
  }

  /** A datagram on the control socket: answers retransmission requests. */
  onControl(msg: Buffer, from: { address: string; port: number }): void {
    if (this.closed || msg.length !== 8 || msg[0] !== 0x80 || msg[1] !== PT_RESEND_REQUEST) return
    const id = msg.readUInt16BE(2)
    const first = msg.readUInt16BE(4)
    const count = Math.min(msg.readUInt16BE(6), HISTORY + 1)
    for (let i = 0; i < count; i++) {
      const seq = (first + i) & 0xffff
      const kept = this.history[seq % HISTORY]
      const head = Buffer.alloc(4)
      head[0] = 0x80
      head[1] = PT_RESEND_RESPONSE
      head.writeUInt16BE(id, 2)
      if (!kept || kept.seq !== seq) {
        // Gone: tell the receiver to stop asking for it.
        const futile = Buffer.alloc(4)
        futile.writeUInt16BE(seq, 0)
        this.o.control.send(Buffer.concat([head, futile]), from.port, from.address)
        return
      }
      this.o.control.send(Buffer.concat([head, kept.packet]), from.port, from.address)
      this.resent++
    }
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.running = false
    if (this.timer) clearInterval(this.timer)
    this.timer = null
    try {
      this.o.data.close()
    } catch {
      // already closed
    }
  }
}

/** Network time of local time `ms` as the sync packet carries it. */
export function networkTime(clock: MirrorClock, ms: number): { time: bigint; timeline: bigint } | null {
  if (clock.protocol === 'NTP') return { time: compactTimestamp(ms) + (NTP_EPOCH << 32n), timeline: 0n }
  const remote = clock.remoteMs(ms)
  if (remote === null) return null
  return { time: BigInt(Math.round(remote * 1e6)), timeline: clock.timelineId }
}
