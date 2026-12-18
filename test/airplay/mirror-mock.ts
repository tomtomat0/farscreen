/**
 * Mock AirPlay screen mirroring receiver, for tests and the end-to-end run in Electron.
 *
 * It does what a receiver does with the sender's stream, independently of the sender code:
 * completes the FairPlay SAP handshake with the receiver half of the port (FairPlayReceiver) and
 * unwraps the stream key from the ekey, answers the SETUP sequence (control-first, or media-first
 * when told to refuse the control-only SETUP), runs the event channel and the NTP timing probe,
 * accepts the mirroring data connection, derives the picture keys itself (SHA-512 for AES-CTR,
 * HKDF for ChaCha20-Poly1305), decrypts and parses every packet (128-byte header, avcC, NAL
 * lengths) and records heartbeats, /feedback and TEARDOWN. The sound stream (type 96) is received
 * the same way: RTP packets decrypted (AES-128-CBC with the FairPlay key and eiv, or ChaCha20-Poly1305
 * with the descriptor's shk), ALAC decoded back to PCM, sync packets recorded.
 *
 * Standalone (end-to-end run):
 *   node test/airplay/mirror-mock.ts --host 127.0.0.1 --port 7000 --out <file.h264> [--pcm <file>] [--refuse <status>]
 * writes the received pictures as an Annex-B stream (and the decoded sound as raw s16le 44.1 kHz
 * stereo) and prints one JSON line per second.
 */
import { createDecipheriv, createHash, hkdfSync } from 'node:crypto'
import { createSocket } from 'node:dgram'
import type { Socket as UdpSocket } from 'node:dgram'
import { createWriteStream } from 'node:fs'
import type { WriteStream } from 'node:fs'
import { createServer } from 'node:net'
import type { Server, Socket } from 'node:net'
import { HapCipher, hkdf, open as chachaOpen } from '../../src/main/receivers/airplay/crypto.ts'
import { FairPlayReceiver } from '../../src/main/receivers/airplay/mirror/fairplay/fpsap.ts'
import { decodeBplist, dictOf, encodeBplist, num } from '../../src/main/receivers/airplay/plist.ts'
import type { PlistValue } from '../../src/main/receivers/airplay/plist.ts'

export interface MirrorMockOptions {
  host?: string
  port?: number
  /** Pairing secret: control and event channels are HAP-encrypted with it (CoreUtils receiver). */
  secret?: Buffer
  /** Advertise FairPlay SAP (feature bit 14) and answer /fp-setup. */
  fairPlay?: boolean
  /** Refuse the control-only SETUP with this status (media-first receivers). */
  refuseControlSetup?: number
  /** Answer SETUP with a PTP clock (timingPeerInfo.ClockID and timing headers). */
  ptp?: boolean
  display?: { widthPixels: number; heightPixels: number; maxFPS: number }
  /** supportedFormats.screenStream in /info (sound formats for mirroring). */
  screenFormats?: number
  /** Write received pictures here (Annex-B). */
  out?: string
}

export interface ReceivedAudio {
  seq: number
  rtp: number
  /** Decoded s16le stereo. */
  pcm: Buffer
  at: number
}

export interface ReceivedSync {
  first: boolean
  type: number
  playhead: number
  /** NTP: compact NTP time (1900 epoch); PTP: nanoseconds. */
  networkTime: bigint
  rtpNow: number
  timeline: bigint
  at: number
}

export interface ReceivedPicture {
  key: boolean
  timestamp: bigint
  timeline: bigint
  /** NAL unit types in the picture. */
  nalTypes: number[]
  bytes: number
  /** Local time the picture was decrypted. */
  at: number
}

const FEATURES_PLAIN = 0x5a7ffef7n // video (0), photo, HLS (4), screen mirroring (7), FairPlay (14), no AirPlay 2 bits
const FEATURES_COREUTILS = 0x1c340405fca00n | (1n << 38n) | (1n << 48n) | (1n << 7n) | (1n << 14n) | 1n

function serialize(first: string, headers: Record<string, string | number>, body: Buffer): Buffer {
  const all: Record<string, string | number> = { ...headers }
  if (body.length) all['Content-Length'] = body.length
  const head = [first, ...Object.entries(all).map(([k, v]) => `${k}: ${v}`), '', ''].join('\r\n')
  return Buffer.concat([Buffer.from(head, 'latin1'), body])
}

interface Message {
  first: string
  headers: Record<string, string>
  body: Buffer
}

/** Splits a byte stream into RTSP/HTTP messages. */
class Parser {
  private buf = Buffer.alloc(0)
  push(data: Buffer): Message[] {
    this.buf = Buffer.concat([this.buf, data])
    const out: Message[] = []
    for (;;) {
      const end = this.buf.indexOf('\r\n\r\n')
      if (end < 0) return out
      const lines = this.buf.toString('latin1', 0, end).split('\r\n')
      const headers: Record<string, string> = {}
      for (const l of lines.slice(1)) {
        const at = l.indexOf(':')
        if (at > 0) headers[l.slice(0, at).trim().toLowerCase()] = l.slice(at + 1).trim()
      }
      const len = Number(headers['content-length'] ?? 0)
      if (this.buf.length < end + 4 + len) return out
      out.push({ first: lines[0]!, headers, body: Buffer.from(this.buf.subarray(end + 4, end + 4 + len)) })
      this.buf = this.buf.subarray(end + 4 + len)
    }
  }
}

function plist(body: Buffer): { [key: string]: PlistValue } {
  return dictOf(decodeBplist(body)) ?? {}
}

export class MirrorMock {
  readonly o: MirrorMockOptions
  features: bigint
  readonly requests: Array<{ method: string; uri: string; headers: Record<string, string>; body: Buffer }> = []
  readonly setups: Array<{ uri: string; body: { [key: string]: PlistValue } }> = []
  readonly pictures: ReceivedPicture[] = []
  readonly codecs: Array<{ sps: Buffer; pps: Buffer; width: number; height: number; trailer: Buffer }> = []
  readonly errors: string[] = []
  heartbeats = 0
  feedbacks = 0
  teardowns = 0
  /** Replies of the sender to our NTP timing request. */
  readonly timingReplies: Buffer[] = []
  clockId = 0x1122334455667788n
  /** Raw stream key the FairPlay ekey carried. */
  fairPlayKey: Buffer | null = null
  eiv: Buffer | null = null
  readonly audio: ReceivedAudio[] = []
  readonly syncs: ReceivedSync[] = []
  /** Answers to our retransmission requests (original datagrams), and "gone" answers. */
  readonly resent: Buffer[] = []
  readonly resendGone: number[] = []
  audioSetup: { [key: string]: PlistValue } | null = null
  private audioData: UdpSocket | null = null
  private audioControl: UdpSocket | null = null
  private senderControl: { address: string; port: number } | null = null
  private server: Server | null = null
  private dataServer: Server | null = null
  private eventServer: Server | null = null
  private timing: UdpSocket | null = null
  private sockets = new Set<Socket>()
  private eventSocket: { socket: Socket; cipher: HapCipher | null } | null = null
  private fp = new FairPlayReceiver()
  private videoStream: { id: bigint; shk: Buffer | null; shiv: Buffer | null } | null = null
  private file: WriteStream | null = null
  port = 0

  constructor(o: MirrorMockOptions = {}) {
    this.o = o
    this.features = o.secret ? FEATURES_COREUTILS : FEATURES_PLAIN
    if (o.fairPlay === false) this.features &= ~(1n << 14n)
    if (o.out) this.file = createWriteStream(o.out)
  }

  get host(): string {
    return this.o.host ?? '127.0.0.1'
  }

  async start(): Promise<void> {
    this.server = createServer(s => this.onControl(s))
    await new Promise<void>(r => this.server!.listen(this.o.port ?? 0, this.host, r))
    this.port = (this.server.address() as { port: number }).port
  }

  async stop(): Promise<void> {
    for (const s of this.sockets) s.destroy()
    this.timing?.close()
    this.audioData?.close()
    this.audioControl?.close()
    this.file?.end()
    await Promise.all([this.server, this.dataServer, this.eventServer].map(s => s ? new Promise(r => s.close(r)) : null))
  }

  /** Ends mirroring from the receiver side (closes the data connection cleanly). */
  endMirroring(): void {
    for (const s of this.sockets) if ((s as Socket & { role?: string }).role === 'data') s.end()
  }

  /** Breaks the data connection (network failure). */
  breakData(): void {
    for (const s of this.sockets) if ((s as Socket & { role?: string }).role === 'data') s.resetAndDestroy()
  }

  /** Announces a new PTP time line on the event channel. */
  announceTimeline(clockId: bigint): void {
    const e = this.eventSocket
    if (!e) return
    const body = encodeBplist({ type: 'updateTimingPeerInfo', value: { ClockID: clockId } })
    const msg = serialize('POST /command RTSP/1.0', { CSeq: 1, 'Content-Type': 'application/x-apple-binary-plist' }, body)
    e.socket.write(e.cipher ? e.cipher.encrypt(msg) : msg)
  }

  private track(s: Socket, role: string): void {
    ;(s as Socket & { role?: string }).role = role
    this.sockets.add(s)
    s.on('close', () => this.sockets.delete(s))
    s.on('error', () => undefined)
  }

  // ---- control connection ---------------------------------------------------------------------

  private onControl(s: Socket): void {
    this.track(s, 'control')
    const parser = new Parser()
    const secret = this.o.secret
    const cipher = secret
      ? new HapCipher(hkdf(secret, 'Control-Salt', 'Control-Read-Encryption-Key'), hkdf(secret, 'Control-Salt', 'Control-Write-Encryption-Key'))
      : null
    s.on('data', (d: Buffer) => {
      let plain: Buffer
      try {
        plain = cipher ? cipher.decrypt(d) : d
      } catch {
        this.errors.push('control decryption failed')
        s.destroy()
        return
      }
      for (const m of parser.push(plain)) {
        void this.answer(m).then(({ status, headers, body }) => {
          const [, , protocol] = m.first.split(' ')
          const h: Record<string, string | number> = { ...headers }
          if (m.headers.cseq !== undefined) h.CSeq = m.headers.cseq
          h.Server = 'AirTunes/770.8.1'
          const out = serialize(`${protocol ?? 'RTSP/1.0'} ${status} ${status === 200 ? 'OK' : 'Error'}`, h, body)
          if (!s.destroyed) s.write(cipher ? cipher.encrypt(out) : out)
        }).catch(err => this.errors.push(String(err)))
      }
    })
  }

  private clockHeaders(): Record<string, string> {
    if (!this.o.ptp) return {}
    // Milliseconds on the receiver's PTP time line (boot-relative): a fixed offset from our clock.
    return { 'X-Apple-RequestReceivedTimestamp': String(Math.floor(performance.now()) + 1_000_000), 'X-Apple-ProcessingTime': '1' }
  }

  private info(): { [key: string]: PlistValue } {
    return {
      deviceID: 'AA:BB:CC:00:11:22', features: this.features, model: this.o.secret ? 'AppleTV11,1' : 'AppleTV3,2',
      name: 'Mock Mirror', sourceVersion: '770.8.1', statusFlags: 4,
      displays: [{ ...(this.o.display ?? { widthPixels: 1920, heightPixels: 1080, maxFPS: 60 }), uuid: 'mock-display' }],
      ...(this.o.screenFormats === undefined ? {} : { supportedFormats: { screenStream: this.o.screenFormats } }),
    }
  }

  private async answer(m: Message): Promise<{ status: number; headers?: Record<string, string>; body: Buffer }> {
    const [method = '', uri = ''] = m.first.split(' ')
    this.requests.push({ method, uri, headers: m.headers, body: m.body })
    const ok = (body: { [key: string]: PlistValue } | Buffer = Buffer.alloc(0), headers: Record<string, string> = {}) => ({
      status: 200,
      headers: Buffer.isBuffer(body) ? headers : { 'Content-Type': 'application/x-apple-binary-plist', ...headers },
      body: Buffer.isBuffer(body) ? body : encodeBplist(body),
    })
    if (method === 'GET' && (uri === '/info' || uri === '/server-info')) return ok(this.info())
    if (method === 'POST' && uri === '/fp-setup') {
      if (this.o.fairPlay === false) return { status: 404, body: Buffer.alloc(0) }
      if (m.body.length === 16) this.fp = new FairPlayReceiver() // m1: a new exchange
      return ok(Buffer.from(this.fp.exchange(m.body)), { 'Content-Type': 'application/octet-stream' })
    }
    if (method === 'POST' && uri === '/feedback') {
      this.feedbacks++
      return ok(Buffer.alloc(0), this.clockHeaders())
    }
    if (method === 'RECORD') return ok(Buffer.alloc(0), { 'Audio-Latency': '0' })
    if (method === 'TEARDOWN') {
      this.teardowns++
      return ok()
    }
    if (method !== 'SETUP') return { status: 404, body: Buffer.alloc(0) }
    const body = plist(m.body)
    this.setups.push({ uri, body })
    const streams = Array.isArray(body.streams) ? body.streams.map(s => dictOf(s) ?? {}) : null
    const root = body.sessionUUID !== undefined
    if (!streams && this.o.refuseControlSetup) return { status: this.o.refuseControlSetup, body: Buffer.alloc(0) }
    const reply: { [key: string]: PlistValue } = {}
    if (root) {
      if (Buffer.isBuffer(body.eiv)) this.eiv = body.eiv
      if (Buffer.isBuffer(body.ekey)) {
        try {
          this.fairPlayKey = Buffer.from(this.fp.unwrapKey(body.ekey))
        } catch (err) {
          this.errors.push(`ekey: ${String(err)}`)
          return { status: 400, body: Buffer.alloc(0) }
        }
      }
      reply.eventPort = await this.openEvents()
      if (body.timingProtocol === 'NTP' && typeof num(body.timingPort) === 'number') this.probeTiming(num(body.timingPort)!)
      if (body.timingProtocol === 'PTP' && this.o.ptp) reply.timingPeerInfo = { ClockID: this.clockId, Addresses: ['127.0.0.1'] }
      if (!streams) reply.info = this.info()
    }
    if (streams) {
      const out: PlistValue[] = []
      for (const s of streams) {
        if (num(s.type) === 96) {
          this.audioSetup = s
          const ports = await this.openAudio()
          const reply96: { [key: string]: PlistValue } = { type: 96, dataPort: ports.data, controlPort: ports.control }
          if (s.streamConnections !== undefined) {
            reply96.streamConnections = {
              streamConnectionTypeRTP: { streamConnectionKeyPort: ports.data },
              streamConnectionTypeRTCP: { streamConnectionKeyPort: ports.control },
            }
          }
          out.push(reply96)
        }
        if (num(s.type) === 110) {
          const id = typeof s.streamConnectionID === 'bigint' ? s.streamConnectionID : BigInt(num(s.streamConnectionID) ?? 0)
          this.videoStream = { id, shk: Buffer.isBuffer(s.shk) ? s.shk : null, shiv: Buffer.isBuffer(s.shiv) ? s.shiv : null }
          out.push({ type: 110, dataPort: await this.openData() })
        }
      }
      reply.streams = out
    }
    return ok(reply, this.clockHeaders())
  }

  /** NTP: ask the sender's timing port once, like receivers do during SETUP. */
  private probeTiming(port: number): void {
    if (this.timing) return
    const socket = createSocket('udp4')
    this.timing = socket
    socket.on('message', msg => this.timingReplies.push(msg))
    socket.bind(0, this.host, () => {
      const request = Buffer.alloc(32)
      request[0] = 0x80
      request[1] = 0xd2
      request.writeUInt16BE(7, 2)
      request.writeUInt32BE(0x12345678, 24)
      socket.send(request, port, this.host)
    })
  }

  private async openEvents(): Promise<number> {
    if (this.eventServer) return (this.eventServer.address() as { port: number }).port
    const secret = this.o.secret
    this.eventServer = createServer(s => {
      this.track(s, 'event')
      const cipher = secret
        ? new HapCipher(hkdf(secret, 'Events-Salt', 'Events-Write-Encryption-Key'), hkdf(secret, 'Events-Salt', 'Events-Read-Encryption-Key'))
        : null
      this.eventSocket = { socket: s, cipher }
      s.on('data', () => undefined)
    })
    await new Promise<void>(r => this.eventServer!.listen(0, this.host, r))
    return (this.eventServer.address() as { port: number }).port
  }

  // ---- sound ----------------------------------------------------------------------------------

  private async openAudio(): Promise<{ data: number; control: number }> {
    const bind = (onMessage: (msg: Buffer, from: { address: string; port: number }) => void): Promise<UdpSocket> =>
      new Promise(resolve => {
        const socket = createSocket('udp4')
        socket.on('message', onMessage)
        socket.bind(0, this.host, () => resolve(socket))
      })
    this.audioData ??= await bind(msg => {
      try {
        this.audioPacket(msg)
      } catch (err) {
        this.errors.push(`audio: ${String(err)}`)
      }
    })
    this.audioControl ??= await bind((msg, from) => this.controlPacket(msg, from))
    return { data: this.audioData.address().port, control: this.audioControl.address().port }
  }

  private audioPayload(packet: Buffer): Buffer {
    const header = packet.subarray(0, 12)
    const body = packet.subarray(12)
    const shk = this.audioSetup?.shk
    if (Buffer.isBuffer(shk) && shk.length === 32) {
      // ChaCha20-Poly1305: nonce = 4 zero bytes + the packet's last 8 bytes, AAD = timestamp + SSRC.
      const nonce = Buffer.concat([Buffer.alloc(4), body.subarray(body.length - 8)])
      return chachaOpen(shk, nonce, body.subarray(0, body.length - 8), header.subarray(4, 12))
    }
    if (this.fairPlayKey && this.eiv) {
      const whole = body.length - (body.length % 16)
      const d = createDecipheriv('aes-128-cbc', this.fairPlayKey, this.eiv).setAutoPadding(false)
      return Buffer.concat([d.update(body.subarray(0, whole)), d.final(), body.subarray(whole)])
    }
    return Buffer.from(body)
  }

  private audioPacket(packet: Buffer): void {
    if (packet.length < 12 || packet[0] !== 0x80 || (packet[1]! & 0x7f) !== 0x60) throw new Error(`unexpected audio packet ${packet.subarray(0, 2).toString('hex')}`)
    if (packet.readUInt32BE(8) !== 0) this.errors.push('audio SSRC is not 0')
    const pcm = decodeAlac(this.audioPayload(packet))
    this.audio.push({ seq: packet.readUInt16BE(2), rtp: packet.readUInt32BE(4), pcm, at: Date.now() })
  }

  private controlPacket(msg: Buffer, from: { address: string; port: number }): void {
    this.senderControl = from
    const type = msg[1]
    if (type === 0xd6) {
      // Retransmission: 0x80 0xd6 id + the original datagram, or 8 bytes when it is gone.
      if (msg.length === 8) this.resendGone.push(msg.readUInt16BE(4))
      else this.resent.push(Buffer.from(msg.subarray(4)))
      return
    }
    if (type !== 0xd4 && type !== 0xd7) {
      this.errors.push(`unknown control packet ${msg.subarray(0, 2).toString('hex')}`)
      return
    }
    const ptp = type === 0xd7
    if (msg.length !== (ptp ? 28 : 20) || (msg[0] !== 0x80 && msg[0] !== 0x90)) {
      this.errors.push('bad sync packet')
      return
    }
    this.syncs.push({
      first: msg[0] === 0x90, type, playhead: msg.readUInt32BE(4), networkTime: msg.readBigUInt64BE(8),
      rtpNow: msg.readUInt32BE(16), timeline: ptp ? msg.readBigUInt64BE(20) : 0n, at: Date.now(),
    })
  }

  /** Asks the sender to send packets again, like a receiver that lost them. */
  requestResend(first: number, count: number): void {
    const to = this.senderControl
    if (!to || !this.audioControl) throw new Error('no sync packet seen yet')
    const msg = Buffer.alloc(8)
    msg[0] = 0x80
    msg[1] = 0xd5
    msg.writeUInt16BE(1, 2)
    msg.writeUInt16BE(first, 4)
    msg.writeUInt16BE(count, 6)
    this.audioControl.send(msg, to.port, to.address)
  }

  /**
   * NTP sessions: local Unix ms at which the sample with RTP time `rtp` sounds, by the latest
   * sync packet (playhead sounds at its network time).
   */
  audioPlayMs(rtp: number): number | null {
    const sync = this.syncs.at(-1)
    if (!sync || sync.type !== 0xd4) return null
    const base = timestampToMs(sync.networkTime) - 2208988800 * 1000
    return base + (((rtp - sync.playhead) | 0) * 1000) / 44100
  }

  // ---- mirroring data ---------------------------------------------------------------------------

  private async openData(): Promise<number> {
    if (this.dataServer) return (this.dataServer.address() as { port: number }).port
    this.dataServer = createServer(s => this.onData(s))
    await new Promise<void>(r => this.dataServer!.listen(0, this.host, r))
    return (this.dataServer.address() as { port: number }).port
  }

  /** The picture decryptor, derived the way receivers do. */
  private decryptor(): (payload: Buffer, header: Buffer) => Buffer {
    const v = this.videoStream!
    const id = BigInt.asUintN(64, v.id).toString(10)
    if (this.o.secret) {
      const key = Buffer.from(hkdfSync('sha512', this.o.secret, Buffer.from(`DataStream-Salt${id}`), Buffer.from('DataStream-Output-Encryption-Key'), 32))
      let counter = 0n
      return (payload, header) => {
        const nonce = Buffer.alloc(12)
        nonce.writeBigUInt64LE(counter++, 4)
        return chachaOpen(key, nonce, payload, header)
      }
    }
    // Plaintext control: the key comes from FairPlay (or shk when there is none).
    const shk = this.fairPlayKey ?? v.shk
    if (!shk) throw new Error('no stream key')
    const h = (label: string): Buffer => createHash('sha512').update(label + id).update(shk).digest().subarray(0, 16)
    const d = createDecipheriv('aes-128-ctr', h('AirPlayStreamKey'), h('AirPlayStreamIV'))
    return payload => d.update(payload)
  }

  private onData(s: Socket): void {
    this.track(s, 'data')
    let buf = Buffer.alloc(0)
    let decrypt: ((payload: Buffer, header: Buffer) => Buffer) | null = null
    s.on('data', (d: Buffer) => {
      buf = Buffer.concat([buf, d])
      while (buf.length >= 128) {
        const header = buf.subarray(0, 128)
        const size = header.readUInt32LE(0)
        if (buf.length < 128 + size) break
        const payload = buf.subarray(128, 128 + size)
        buf = buf.subarray(128 + size)
        try {
          decrypt ??= this.decryptor()
          this.packet(Buffer.from(header), Buffer.from(payload), decrypt)
        } catch (err) {
          this.errors.push(`data: ${String(err)}`)
        }
      }
    })
  }

  private packet(header: Buffer, payload: Buffer, decrypt: (payload: Buffer, header: Buffer) => Buffer): void {
    const type = header[4]
    if (type === 2) {
      if (header[6] !== 0x1e || payload.length) this.errors.push('bad heartbeat')
      this.heartbeats++
      return
    }
    if (type === 1) {
      if (header[6] !== 0x16 || header[7] !== 0x01) this.errors.push('bad codec option')
      const c = parseCodec(payload)
      if (!c) {
        this.errors.push('bad avcC')
        return
      }
      const width = header.readFloatLE(16)
      const height = header.readFloatLE(20)
      if (header.readFloatLE(40) !== width || header.readFloatLE(56) !== width) this.errors.push('codec rects differ')
      this.codecs.push({ ...c, width, height })
      this.file?.write(Buffer.concat([START, c.sps, START, c.pps]))
      return
    }
    if (type !== 0) {
      this.errors.push(`unknown packet type ${type}`)
      return
    }
    const plain = decrypt(payload, header)
    const nalTypes: number[] = []
    const annexB: Buffer[] = []
    let at = 0
    while (at < plain.length) {
      if (at + 4 > plain.length) throw new Error('truncated NAL length')
      const len = plain.readUInt32BE(at)
      at += 4
      if (len === 0 || at + len > plain.length) throw new Error(`bad NAL length ${len}`)
      nalTypes.push(plain[at]! & 0x1f)
      annexB.push(START, plain.subarray(at, at + len))
      at += len
    }
    const key = header[5] === 0x10
    if (key !== nalTypes.includes(5)) this.errors.push(`IDR flag ${key} but NAL types ${nalTypes.join(',')}`)
    this.pictures.push({ key, timestamp: header.readBigUInt64LE(8), timeline: header.readBigUInt64LE(40), nalTypes, bytes: plain.length, at: Date.now() })
    this.file?.write(Buffer.concat(annexB))
  }
}

const START = Buffer.from([0, 0, 0, 1])

/** avcC (one SPS, one PPS) followed by the 4-byte trailer. */
function parseCodec(p: Buffer): { sps: Buffer; pps: Buffer; trailer: Buffer } | null {
  if (p.length < 12 || p[0] !== 1 || p[4] !== 0xff || p[5] !== 0xe1) return null
  const spsLen = p.readUInt16BE(6)
  const sps = p.subarray(8, 8 + spsLen)
  let at = 8 + spsLen
  if (p[at] !== 1) return null
  const ppsLen = p.readUInt16BE(at + 1)
  const pps = p.subarray(at + 3, at + 3 + ppsLen)
  at += 3 + ppsLen
  const trailer = p.subarray(at)
  if (trailer.length !== 4 || trailer[0] !== 2 || (sps[0]! & 0x1f) !== 7 || (pps[0]! & 0x1f) !== 8) return null
  if (p[1] !== sps[1] || p[2] !== sps[2] || p[3] !== sps[3]) return null
  return { sps: Buffer.from(sps), pps: Buffer.from(pps), trailer: Buffer.from(trailer) }
}

/** Decodes a stereo 16-bit ALAC frame of the verbatim kind (what senders of live sound use). */
export function decodeAlac(frame: Buffer): Buffer {
  let bit = 0
  const read = (n: number): number => {
    let v = 0
    for (let i = 0; i < n; i++) {
      const byte = frame[bit >> 3]
      if (byte === undefined) throw new Error('ALAC frame too short')
      v = v * 2 + ((byte >> (7 - (bit & 7))) & 1)
      bit++
    }
    return v
  }
  if (read(3) !== 1) throw new Error('ALAC: not a channel pair element')
  read(4)
  read(12)
  const hasSize = read(1)
  if (read(2) !== 0) throw new Error('ALAC: unexpected extra bytes')
  if (read(1) !== 1) throw new Error('ALAC: compressed frames are not expected')
  const samples = hasSize ? read(32) : 352
  const pcm = Buffer.alloc(samples * 4)
  for (let i = 0; i < samples * 2; i++) {
    const v = read(16)
    pcm.writeUInt16LE(v, i * 2)
  }
  if (read(3) !== 7) throw new Error('ALAC: missing end tag')
  return pcm
}

/** Compact NTP timestamp -> Unix milliseconds (NTP sessions). */
export function timestampToMs(ts: bigint): number {
  return Number(ts >> 32n) * 1000 + (Number(ts & 0xffffffffn) / 2 ** 32) * 1000
}

// ---- standalone ---------------------------------------------------------------------------------

if (import.meta.main) {
  const arg = (name: string): string | undefined => {
    const i = process.argv.indexOf(`--${name}`)
    return i > 0 ? process.argv[i + 1] : undefined
  }
  const refuse = Number(arg('refuse') ?? 0) || undefined
  const mock = new MirrorMock({ host: arg('host') ?? '127.0.0.1', port: Number(arg('port') ?? 7000), out: arg('out'), fairPlay: true, refuseControlSetup: refuse })
  const pcmPath = arg('pcm')
  const pcmFile = pcmPath ? createWriteStream(pcmPath) : null
  let heard = 0
  await mock.start()
  console.log(JSON.stringify({ listening: `${mock.host}:${mock.port}` }))
  let seen = 0
  const soundStats = (): unknown => {
    const fresh = mock.audio.slice(heard)
    heard = mock.audio.length
    if (!fresh.length) return { packets: mock.audio.length, syncs: mock.syncs.length }
    let peak = 0
    let sum = 0
    let n = 0
    for (const a of fresh) {
      pcmFile?.write(a.pcm)
      for (let i = 0; i < a.pcm.length; i += 2) {
        const v = Math.abs(a.pcm.readInt16LE(i))
        peak = Math.max(peak, v)
        sum += v * v
        n++
      }
    }
    // How long before it sounds each packet arrived (playout lead at the receiver).
    const leads = fresh.map(a => (mock.audioPlayMs(a.rtp) ?? NaN) - a.at).filter(Number.isFinite)
    const seqs = fresh.map(a => a.seq)
    const gaps = seqs.filter((q, i) => i > 0 && q !== ((seqs[i - 1]! + 1) & 0xffff)).length
    return {
      packets: mock.audio.length, fresh: fresh.length, syncs: mock.syncs.length, seqGaps: gaps,
      peak, rmsDb: n ? (20 * Math.log10(Math.sqrt(sum / n) / 32768)).toFixed(1) : null,
      leadMs: leads.length ? { min: Math.min(...leads).toFixed(1), max: Math.max(...leads).toFixed(1) } : null,
    }
  }
  setInterval(() => {
    const fresh = mock.pictures.slice(seen)
    seen = mock.pictures.length
    // Capture-to-arrival latency: presentation time minus the sender's lead, against arrival.
    const lags = fresh.map(p => p.at - timestampToMs(p.timestamp))
    console.log(JSON.stringify({
      t: new Date().toISOString(), pictures: mock.pictures.length, fresh: fresh.length, keys: fresh.filter(p => p.key).length,
      codecs: mock.codecs.map(c => `${c.width}x${c.height}`), heartbeats: mock.heartbeats, feedbacks: mock.feedbacks,
      teardowns: mock.teardowns, timingReplies: mock.timingReplies.length, errors: mock.errors.slice(-3),
      arrivalMinusPtsMs: lags.length ? { min: Math.min(...lags).toFixed(1), max: Math.max(...lags).toFixed(1) } : null,
      sound: soundStats(),
    }))
  }, 1000)
  process.on('SIGINT', () => void mock.stop().then(() => process.exit(0)))
}
