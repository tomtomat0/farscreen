/**
 * The UDP half of a RAOP session: a real-time pacer that sends one 352-frame packet every
 * 7.98 ms from a jitter buffer (silence on underrun, dropping on overflow), sync packets once a
 * second, answers to timing requests and retransmissions from a backlog.
 */
import { createSocket } from 'node:dgram'
import type { Socket as UdpSocket } from 'node:dgram'
import type { Logger } from '../../core/types.ts'
import {
  Backlog, FRAMES_PER_PACKET, PACKET_MS, PCM_BYTES_PER_PACKET, SessionClock, alacVerbatimFrame, audioHeader,
  l16Payload, parseResendRequest, resendPacket, syncPacket, timingReply,
} from './packets.ts'

/** At most this many packets per timer tick when catching up (128 ms of audio). */
const MAX_BURST = 16
/** Further behind than this (0.5 s: system sleep, a blocked event loop): restart the timeline. */
const RESYNC_LAG_PACKETS = 63

/**
 * FIFO of whole 352-frame packets between the capture clock and the send clock.
 * Starts (and restarts after an underrun) only once `target` packets are queued; above
 * `high` packets the oldest are dropped back to `target`, which absorbs clock drift and bursts.
 */
export class JitterBuffer {
  private queue: Buffer[] = []
  private head = 0
  private carry: Buffer | null = null
  private priming = true
  underruns = 0
  dropped = 0
  readonly target: number
  readonly high: number

  constructor(target = 5, high = 32) {
    this.target = target
    this.high = Math.max(high, target + 1)
  }

  get length(): number {
    return this.queue.length - this.head
  }

  push(pcm: Buffer): void {
    let data = pcm
    if (this.carry) {
      data = Buffer.concat([this.carry, pcm])
      this.carry = null
    }
    let off = 0
    for (; off + PCM_BYTES_PER_PACKET <= data.length; off += PCM_BYTES_PER_PACKET) {
      // Copy: the caller may reuse its buffer.
      this.queue.push(Buffer.from(data.subarray(off, off + PCM_BYTES_PER_PACKET)))
    }
    if (off < data.length) this.carry = Buffer.from(data.subarray(off))
    if (this.length > this.high) {
      const drop = this.length - this.target
      this.head += drop
      this.dropped += drop
    }
    this.compact()
  }

  /** Next packet of PCM, or null to send silence. */
  read(): Buffer | null {
    if (this.priming) {
      if (this.length < this.target) return null
      this.priming = false
    }
    if (this.length === 0) {
      this.underruns++
      this.priming = true
      return null
    }
    const b = this.queue[this.head]!
    this.queue[this.head++] = undefined as unknown as Buffer
    this.compact()
    return b
  }

  clear(): void {
    this.queue = []
    this.head = 0
    this.carry = null
    this.priming = true
  }

  private compact(): void {
    if (this.head > 64 && this.head * 2 > this.queue.length) {
      this.queue = this.queue.slice(this.head)
      this.head = 0
    }
  }
}

export interface StreamerOptions {
  log: Logger
  /** Receiver address (as the TCP socket sees it) and its ports from SETUP. */
  remoteAddress: string
  audioPort: number
  controlPort: number
  codec: 'alac' | 'l16'
  encrypt: ((payload: Buffer) => Buffer) | null
  syncLatency: number
  syncEveryPackets: number
  seqStart: number
  rtpStart: number
  ssrc: number
  /** Called when the pacer fell too far behind; the owner should FLUSH and resume. */
  onLag: () => void
  /** Jitter buffer start level and high-water mark, in 352-frame packets. */
  jitterTarget?: number
  jitterHigh?: number
}

export interface StreamPosition {
  index: number
  seq: number
  ts: number
}

export interface StreamStats {
  sent: number
  resent: number
  underruns: number
  dropped: number
}

const silentPcm = Buffer.alloc(PCM_BYTES_PER_PACKET)
const silentAlac = alacVerbatimFrame(silentPcm)

/** The three UDP sockets of a session. The control and timing ports go into SETUP. */
export class RaopSockets {
  readonly audio: UdpSocket
  readonly control: UdpSocket
  readonly timing: UdpSocket
  private closed = false

  private constructor(ipv6: boolean, log: Logger) {
    const type = ipv6 ? 'udp6' : 'udp4'
    this.audio = createSocket(type)
    this.control = createSocket(type)
    this.timing = createSocket(type)
    for (const s of [this.audio, this.control, this.timing]) {
      // Windows reports ICMP port-unreachable as ECONNRESET on the next receive: never fatal.
      s.on('error', err => log.debug(`udp: ${(err as NodeJS.ErrnoException).code ?? err.message}`))
    }
  }

  static async bind(ipv6: boolean, log: Logger, address?: string): Promise<RaopSockets> {
    const s = new RaopSockets(ipv6, log)
    try {
      await Promise.all([s.audio, s.control, s.timing].map(sock => new Promise<void>((resolve, reject) => {
        const onError = (err: Error): void => reject(err)
        sock.once('error', onError)
        sock.bind({ port: 0, address, exclusive: true }, () => {
          sock.removeListener('error', onError)
          resolve()
        })
      })))
    } catch (err) {
      s.close()
      throw err
    }
    return s
  }

  get controlPort(): number {
    return this.control.address().port
  }

  get timingPort(): number {
    return this.timing.address().port
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    for (const s of [this.audio, this.control, this.timing]) {
      s.removeAllListeners('message')
      try {
        s.close()
      } catch {
        // already closed
      }
    }
  }
}

/** Answers timing requests from `remoteAddress` as soon as created (must be live before SETUP). */
export function answerTiming(sockets: RaopSockets, clock: SessionClock, remoteAddress: () => string): void {
  sockets.timing.on('message', (msg, rinfo) => {
    if (normalize(rinfo.address) !== remoteAddress()) return
    const reply = timingReply(msg, clock.nowMs())
    if (reply) sockets.timing.send(reply, rinfo.port, rinfo.address, noop)
  })
}

const noop = (): void => undefined
const normalize = (a: string): string => a.replace(/^::ffff:/i, '')

export class RaopStreamer {
  readonly fifo: JitterBuffer
  private readonly o: StreamerOptions
  private readonly sockets: RaopSockets
  private readonly clock: SessionClock
  private readonly backlog = new Backlog(1024)
  private t0 = 0
  private index = 0
  private seq: number
  private lastSyncIndex = -Infinity
  private firstAfterStart = true
  private running = false
  private stopped = false
  private timer: ReturnType<typeof setTimeout> | null = null
  private sent = 0
  private resent = 0

  constructor(sockets: RaopSockets, clock: SessionClock, options: StreamerOptions) {
    this.sockets = sockets
    this.clock = clock
    this.o = options
    this.fifo = new JitterBuffer(options.jitterTarget, options.jitterHigh)
    this.seq = options.seqStart & 0xffff
    sockets.control.on('message', (msg, rinfo) => {
      if (normalize(rinfo.address) !== options.remoteAddress) return
      const req = parseResendRequest(msg)
      if (!req) return
      const count = Math.min(req.count, this.backlog.size)
      for (let i = 0; i < count; i++) {
        const pkt = this.backlog.get((req.first + i) & 0xffff)
        if (!pkt) continue
        this.resent++
        sockets.control.send(resendPacket(pkt), options.controlPort, options.remoteAddress, noop)
      }
    })
  }

  get stats(): StreamStats {
    return { sent: this.sent, resent: this.resent, underruns: this.fifo.underruns, dropped: this.fifo.dropped }
  }

  /** Position of the next packet to be sent. */
  position(): StreamPosition {
    return { index: this.index, seq: this.seq, ts: this.tsOf(this.index) }
  }

  /** Starts the clock: packet `index` 0 is due now. */
  start(): void {
    if (this.stopped || this.running) return
    this.t0 = performance.now()
    this.running = true
    this.tick()
  }

  /**
   * Stops sending (before a FLUSH) and returns where sending will continue: the packet due now,
   * so the timeline stays linear. Clears the backlog (the receiver drops everything older).
   */
  suspend(): StreamPosition {
    if (this.running) {
      const due = this.dueIndex()
      if (due > this.index) this.index = due
    }
    this.running = false
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    this.backlog.clear()
    return this.position()
  }

  /** Continues after a FLUSH at the position suspend() returned: marker bit and a 0x90 sync first. */
  resume(): void {
    if (this.stopped || this.running) return
    this.t0 = performance.now() - this.index * PACKET_MS
    this.firstAfterStart = true
    this.lastSyncIndex = -Infinity
    this.running = true
    this.tick()
  }

  stop(): void {
    this.stopped = true
    this.running = false
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    this.backlog.clear()
    this.fifo.clear()
  }

  private tsOf(index: number): number {
    return (this.o.rtpStart + index * FRAMES_PER_PACKET) >>> 0
  }

  private dueIndex(): number {
    return Math.floor((performance.now() - this.t0) / PACKET_MS) + 1
  }

  private tick = (): void => {
    this.timer = null
    if (!this.running) return
    const due = this.dueIndex()
    if (due - this.index > RESYNC_LAG_PACKETS) {
      this.o.log.warn(`fell ${Math.round((due - this.index) * PACKET_MS)} ms behind, restarting the audio timeline`)
      this.suspend()
      this.o.onLag()
      return
    }
    for (let burst = 0; this.index < due && burst < MAX_BURST; burst++) this.sendOne()
    const nextAt = this.t0 + this.index * PACKET_MS
    this.timer = setTimeout(this.tick, Math.max(1, nextAt - performance.now()))
  }

  private sendOne(): void {
    const o = this.o
    const index = this.index
    const ts = this.tsOf(index)
    const first = this.firstAfterStart
    if (first || index - this.lastSyncIndex >= o.syncEveryPackets) {
      const refMs = this.clock.wallAt(this.t0 + index * PACKET_MS)
      this.sockets.control.send(syncPacket(first, ts, o.syncLatency, refMs), o.controlPort, o.remoteAddress, noop)
      this.lastSyncIndex = index
    }
    const pcm = this.fifo.read()
    let payload: Buffer
    if (o.codec === 'alac') payload = pcm ? alacVerbatimFrame(pcm) : silentAlac
    else payload = l16Payload(pcm ?? silentPcm)
    if (o.encrypt) payload = o.encrypt(payload)
    const pkt = Buffer.concat([audioHeader(first, this.seq, ts, o.ssrc), payload])
    this.backlog.put(this.seq, pkt)
    this.sockets.audio.send(pkt, o.audioPort, o.remoteAddress, noop)
    this.sent++
    this.firstAfterStart = false
    this.seq = (this.seq + 1) & 0xffff
    this.index++
  }
}
