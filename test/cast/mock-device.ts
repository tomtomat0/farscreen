/**
 * A mock Google Cast device for tests: TLS on a random port, CASTV2 framing, the platform
 * (receiver-0) and a Default Media Receiver that really fetches the URLs it is told to load.
 * Behaviour follows the research spec (cast.md section 10) and what pychromecast/VLC expect.
 */
import { createServer as createTlsServer } from 'node:tls'
import type { Server, TLSSocket } from 'node:tls'
import { get as httpGet } from 'node:http'
import type { AddressInfo } from 'node:net'
import { randomUUID } from 'node:crypto'
import { NS, decodeMessage, encodeMessage, frame } from '../../src/main/receivers/cast/codec.ts'
import type { CastMessage } from '../../src/main/receivers/cast/codec.ts'

/** Test-only self-signed certificate (P-256, CN=farscreen-test-cast). Never used outside tests. */
const TEST_CERT = `-----BEGIN CERTIFICATE-----
MIIBkzCCATmgAwIBAgIUdUkf97/ax7lBYC3WTQWg9YSYLBswCgYIKoZIzj0EAwIw
HjEcMBoGA1UEAwwTZmFyc2NyZWVuLXRlc3QtY2FzdDAgFw0yNjEyMTcyMjQ3NTNa
GA8yMTI2MTEyMzIyNDc1M1owHjEcMBoGA1UEAwwTZmFyc2NyZWVuLXRlc3QtY2Fz
dDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABOdGjLGcGKO/dOeOZyFgow+yEClC
YNhm1ZJ/8SPC0CRT+awP9DEDCgSZAUr1aDjU5iS2pj/PpKEXRO65X1G5UqWjUzBR
MB0GA1UdDgQWBBTC3QVrd1rBWmYlvKmY6GwZycjT6TAfBgNVHSMEGDAWgBTC3QVr
d1rBWmYlvKmY6GwZycjT6TAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0gA
MEUCIQC/yRK4MR+vxxUY5QfutUWDMdUedvOJJyNEwn1x8AhPDQIgCOBNAIoOCjSX
kPBAdD6ThDUf+NJbxjbdy+wz8kWLiIo=
-----END CERTIFICATE-----
`
const TEST_KEY = `-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgDKHdlWpFL68cgOrb
r7Ha3BE/pJrSZe3KNX6n7Hu/SVGhRANCAATnRoyxnBijv3TnjmchYKMPshApQmDY
ZtWSf/EjwtAkU/msD/QxAwoEmQFK9Wg41OYktqY/z6ShF0TuuV9RuVKl
-----END PRIVATE KEY-----
`

type Json = Record<string, any>

export interface MockOptions {
  /** Delay before LAUNCH completes. */
  launchDelayMs?: number
  /** Delay between the BUFFERING broadcast and the LOAD reply. */
  loadReplyDelayMs?: number
  /** Do not broadcast anything before the LOAD reply (tests the optimistic accept). */
  quietLoad?: boolean
  /** Start with the Default Media Receiver already running (another sender launched it). */
  appRunning?: boolean
  /** Send our own PINGs at this interval (0 = never). */
  pingMs?: number
  volumeControl?: 'attenuation' | 'fixed'
}

interface Peer {
  socket: TLSSocket
  connected: Set<string>
}

export interface Received {
  ns: string
  dest: string
  source: string
  payload: Json
}

export interface Fetch {
  url: string
  status: number
  headers: Record<string, string | string[] | undefined>
  bytes: number
}

const DMR = 'CC1AD845'

export class MockCastDevice {
  readonly server: Server
  port = 0
  readonly received: Received[] = []
  readonly fetched: Fetch[] = []
  readonly protocolErrors: string[] = []
  app: { appId: string; sessionId: string; transportId: string } | null = null
  volume = { level: 0.4, muted: false }
  media: Json | null = null
  nextMediaSessionId = 1
  /** Hooks */
  answerPings = true
  silent = false
  failNextLoad = false
  private peers = new Set<Peer>()
  private timers = new Set<ReturnType<typeof setTimeout>>()
  private readonly opts: MockOptions

  constructor(opts: MockOptions = {}) {
    this.opts = opts
    if (opts.appRunning) this.app = { appId: DMR, sessionId: randomUUID(), transportId: randomUUID() }
    this.server = createTlsServer({ key: TEST_KEY, cert: TEST_CERT }, socket => this.accept(socket))
  }

  async start(): Promise<this> {
    await new Promise<void>(r => this.server.listen(0, '127.0.0.1', r))
    this.port = (this.server.address() as AddressInfo).port
    return this
  }

  async stop(): Promise<void> {
    for (const t of this.timers) clearTimeout(t)
    this.dropAll()
    await new Promise(r => this.server.close(r))
  }

  dropAll(): void {
    for (const p of this.peers) p.socket.destroy()
    this.peers.clear()
  }

  types(ns?: string): string[] {
    return this.received.filter(r => !ns || r.ns === ns).map(r => String(r.payload.type))
  }

  private later(ms: number, fn: () => void): void {
    const t = setTimeout(() => {
      this.timers.delete(t)
      fn()
    }, ms)
    this.timers.add(t)
  }

  private accept(socket: TLSSocket): void {
    const peer: Peer = { socket, connected: new Set() }
    this.peers.add(peer)
    socket.on('error', () => undefined)
    socket.on('close', () => this.peers.delete(peer))
    let buf = Buffer.alloc(0)
    socket.on('data', (chunk: Buffer) => {
      buf = Buffer.concat([buf, chunk])
      try {
        while (buf.length >= 4) {
          const len = buf.readUInt32BE(0)
          if (len === 0 || len > 65536) throw new Error(`bad length ${len}`)
          if (buf.length < 4 + len) break
          const body = buf.subarray(4, 4 + len)
          buf = buf.subarray(4 + len)
          // proto2 strictness: required fields 1 and 5 must be on the wire even though they are 0.
          if (body[0] !== 0x08 || body[1] !== 0x00) this.protocolErrors.push('field 1 missing')
          const m = decodeMessage(body)
          const tag5 = body.indexOf(Buffer.from(m.payloadBinary ? [0x28, 0x01, 0x3a] : [0x28, 0x00, 0x32]))
          if (tag5 < 0) this.protocolErrors.push('field 5 missing')
          this.onMessage(peer, m)
        }
      } catch (err) {
        this.protocolErrors.push(String(err))
        socket.destroy()
      }
    })
    if (this.opts.pingMs) {
      const t = setInterval(() => {
        if (socket.destroyed) clearInterval(t)
        else if (!this.silent) this.send(peer, 'receiver-0', 'sender-0', NS.heartbeat, { type: 'PING' })
      }, this.opts.pingMs)
      socket.on('close', () => clearInterval(t))
    }
  }

  private send(peer: Peer, source: string, dest: string, ns: string, payload: Json): void {
    if (peer.socket.destroyed) return
    peer.socket.write(frame(encodeMessage({ sourceId: source, destinationId: dest, namespace: ns, payloadUtf8: JSON.stringify(payload) })))
  }

  /** Sends one frame split into small slices, to exercise reassembly. */
  private sendSplit(peer: Peer, source: string, dest: string, ns: string, payload: Json): void {
    const bytes = frame(encodeMessage({ sourceId: source, destinationId: dest, namespace: ns, payloadUtf8: JSON.stringify(payload) }))
    for (let i = 0; i < bytes.length; i += 7) peer.socket.write(bytes.subarray(i, i + 7))
  }

  receiverStatus(): Json {
    const status: Json = {
      volume: { controlType: this.opts.volumeControl ?? 'attenuation', level: this.volume.level, muted: this.volume.muted, stepInterval: 0.05 },
      isActiveInput: true,
      isStandBy: false,
    }
    status.applications = this.app
      ? [{
          appId: this.app.appId, displayName: 'Default Media Receiver', isIdleScreen: false, launchedFromCloud: false,
          namespaces: [{ name: NS.media }], sessionId: this.app.sessionId, statusText: 'Default Media Receiver',
          transportId: this.app.transportId, universalAppId: this.app.appId,
        }]
      : [{ appId: 'E8C28D3C', displayName: 'Backdrop', isIdleScreen: true, sessionId: 'idle', transportId: 'idle', namespaces: [] }]
    return status
  }

  broadcastReceiver(): void {
    for (const p of this.peers) {
      if (p.connected.has('receiver-0')) this.send(p, 'receiver-0', '*', NS.receiver, { type: 'RECEIVER_STATUS', requestId: 0, status: this.receiverStatus() })
    }
  }

  mediaEntries(): Json[] {
    return this.media ? [{ ...this.media }] : []
  }

  broadcastMedia(entries = this.mediaEntries()): void {
    const app = this.app
    if (!app) return
    for (const p of this.peers) {
      if (p.connected.has(app.transportId)) this.send(p, app.transportId, '*', NS.media, { type: 'MEDIA_STATUS', requestId: 0, status: entries })
    }
  }

  // ---- test hooks: things that happen on the device ----------------------------------------------

  /** The user pressed "stop"/home on the TV remote: the app exits. */
  stopAppFromRemote(): void {
    const app = this.app
    if (!app) return
    this.app = null
    this.media = null
    for (const p of this.peers) if (p.connected.has(app.transportId)) this.send(p, app.transportId, 'sender-0', NS.connection, { type: 'CLOSE' })
    this.broadcastReceiver()
  }

  /** A second sender loads its own media into the shared player. */
  takeover(url = 'http://elsewhere/other.mp4'): void {
    if (this.media) this.broadcastMedia([{ ...this.media, playerState: 'IDLE', idleReason: 'INTERRUPTED' }])
    this.media = this.newMedia({ contentId: url, contentType: 'video/mp4', streamType: 'BUFFERED' }, 'PLAYING')
    this.broadcastMedia()
  }

  /** A second sender launches a different app. */
  otherApp(): void {
    this.app = { appId: '233637DE', sessionId: randomUUID(), transportId: randomUUID() }
    this.media = null
    this.broadcastReceiver()
  }

  setPlayer(playerState: string, extra: Json = {}): void {
    if (!this.media) return
    this.media = { ...this.media, playerState, ...extra }
    if (playerState !== 'IDLE') delete this.media.idleReason
    this.broadcastMedia()
  }

  private newMedia(media: Json, playerState: string, activeTrackIds: number[] = []): Json {
    return {
      mediaSessionId: this.nextMediaSessionId++, playbackRate: 1, playerState, currentTime: 0, supportedMediaCommands: 12303,
      volume: { level: 1, muted: false }, activeTrackIds, media, repeatMode: 'REPEAT_OFF',
    }
  }

  // ---- protocol ---------------------------------------------------------------------------------

  private onMessage(peer: Peer, m: CastMessage): void {
    if (this.silent) return
    let payload: Json
    try {
      payload = JSON.parse(m.payloadUtf8 ?? '')
    } catch {
      this.protocolErrors.push('bad json')
      return
    }
    if (m.namespace !== NS.heartbeat) this.received.push({ ns: m.namespace, dest: m.destinationId, source: m.sourceId, payload })
    const reply = (ns: string, body: Json): void => this.send(peer, m.destinationId, m.sourceId, ns, { ...body, requestId: payload.requestId })

    if (m.namespace === NS.connection) {
      if (payload.type === 'CONNECT') {
        if (!payload.senderInfo || typeof payload.userAgent !== 'string') this.protocolErrors.push('bare CONNECT')
        peer.connected.add(m.destinationId)
      } else if (payload.type === 'CLOSE') peer.connected.delete(m.destinationId)
      return
    }
    if (m.namespace === NS.heartbeat) {
      if (payload.type === 'PING' && this.answerPings) this.send(peer, m.destinationId, m.sourceId, NS.heartbeat, { type: 'PONG' })
      return
    }
    // Real devices ignore senders that did not CONNECT first.
    if (!peer.connected.has(m.destinationId)) return
    if (m.destinationId === 'receiver-0' && m.namespace === NS.receiver) this.onReceiver(payload, reply)
    else if (this.app && m.destinationId === this.app.transportId && m.namespace === NS.media) this.onMedia(peer, m, payload, reply)
  }

  private onReceiver(p: Json, reply: (ns: string, body: Json) => void): void {
    switch (p.type) {
      case 'GET_STATUS':
        reply(NS.receiver, { type: 'RECEIVER_STATUS', status: this.receiverStatus() })
        break
      case 'LAUNCH':
        if (p.appId !== DMR) {
          reply(NS.receiver, { type: 'LAUNCH_ERROR', reason: 'NOT_FOUND' })
          break
        }
        this.later(this.opts.launchDelayMs ?? 20, () => {
          const id = randomUUID()
          this.app = { appId: DMR, sessionId: id, transportId: id }
          this.media = null
          reply(NS.receiver, { type: 'RECEIVER_STATUS', status: this.receiverStatus() })
          this.broadcastReceiver()
        })
        break
      case 'STOP':
        if (this.app && p.sessionId === this.app.sessionId) {
          const app = this.app
          this.app = null
          this.media = null
          for (const peer of this.peers) if (peer.connected.has(app.transportId)) this.send(peer, app.transportId, 'sender-0', NS.connection, { type: 'CLOSE' })
        }
        reply(NS.receiver, { type: 'RECEIVER_STATUS', status: this.receiverStatus() })
        this.broadcastReceiver()
        break
      case 'SET_VOLUME':
        if (typeof p.volume?.level === 'number') this.volume.level = p.volume.level
        if (typeof p.volume?.muted === 'boolean') this.volume.muted = p.volume.muted
        reply(NS.receiver, { type: 'RECEIVER_STATUS', status: this.receiverStatus() })
        this.broadcastReceiver()
        break
      default:
        reply(NS.receiver, { type: 'INVALID_REQUEST', reason: 'INVALID_COMMAND' })
    }
  }

  private onMedia(peer: Peer, m: CastMessage, p: Json, reply: (ns: string, body: Json) => void): void {
    const statusReply = (): void => reply(NS.media, { type: 'MEDIA_STATUS', status: this.mediaEntries() })
    if (p.type === 'GET_STATUS') {
      statusReply()
      return
    }
    if (p.type === 'LOAD') {
      void this.load(peer, m, p, reply)
      return
    }
    if (!this.media || p.mediaSessionId !== this.media.mediaSessionId) {
      reply(NS.media, { type: 'INVALID_REQUEST', reason: 'INVALID_MEDIA_SESSION_ID' })
      return
    }
    switch (p.type) {
      case 'PLAY':
        this.media.playerState = 'PLAYING'
        break
      case 'PAUSE':
        this.media.playerState = 'PAUSED'
        break
      case 'SEEK':
        this.media.currentTime = p.currentTime
        break
      case 'EDIT_TRACKS_INFO':
        this.media.activeTrackIds = p.activeTrackIds
        break
      case 'STOP':
        this.media = { ...this.media, playerState: 'IDLE', idleReason: 'CANCELLED' }
        statusReply()
        this.media = null
        return
      default:
        reply(NS.media, { type: 'INVALID_REQUEST', reason: 'INVALID_COMMAND' })
        return
    }
    statusReply()
    this.broadcastMedia()
  }

  private async load(peer: Peer, m: CastMessage, p: Json, reply: (ns: string, body: Json) => void): Promise<void> {
    if (!this.app || p.sessionId !== this.app.sessionId || !p.media?.contentId) {
      reply(NS.media, { type: 'INVALID_REQUEST', reason: 'INVALID_PARAMS' })
      return
    }
    const ok = await this.fetch(p.media.contentId, true)
    for (const t of p.media.tracks ?? []) {
      const f = await this.fetchRecord(t.trackContentId, false)
      const vtt = String(f?.headers['content-type'] ?? '').startsWith('text/vtt') && f?.headers['access-control-allow-origin'] === '*'
      if (!vtt) this.protocolErrors.push(`subtitle not usable: ${t.trackContentId}`)
    }
    if (!ok || this.failNextLoad) {
      this.failNextLoad = false
      reply(NS.media, { type: 'LOAD_FAILED', detailedErrorCode: 104 })
      return
    }
    if (this.media) this.broadcastMedia([{ ...this.media, playerState: 'IDLE', idleReason: 'INTERRUPTED' }])
    const created = this.newMedia(p.media, 'BUFFERING', p.activeTrackIds ?? [])
    created.currentTime = p.currentTime ?? 0
    this.media = created
    if (!this.opts.quietLoad) this.broadcastMedia()
    this.later(this.opts.loadReplyDelayMs ?? 10, () => {
      if (this.media !== created) {
        reply(NS.media, { type: 'LOAD_CANCELLED' })
        return
      }
      created.playerState = 'PLAYING'
      // The reply arrives sliced into 7-byte pieces to exercise reassembly.
      this.sendSplit(peer, m.destinationId, m.sourceId, NS.media, { type: 'MEDIA_STATUS', requestId: p.requestId, status: this.mediaEntries() })
    })
  }

  private async fetch(url: string, media: boolean): Promise<boolean> {
    const f = await this.fetchRecord(url, media)
    return f !== null && (f.status === 200 || f.status === 206) && f.bytes > 0
  }

  /** GET like Chromium's media loader (Range: bytes=0-), read a little, then hang up. */
  private fetchRecord(url: string, media: boolean): Promise<Fetch | null> {
    return new Promise(resolve => {
      const req = httpGet(url, { headers: media ? { Range: 'bytes=0-', 'User-Agent': 'Mozilla/5.0 CrKey/1.56.500000' } : {} }, res => {
        let bytes = 0
        const record: Fetch = { url, status: res.statusCode ?? 0, headers: res.headers, bytes: 0 }
        this.fetched.push(record)
        const done = (): void => {
          record.bytes = bytes
          req.destroy()
          resolve(record)
        }
        res.on('data', (c: Buffer) => {
          bytes += c.length
          if (bytes >= 64) done()
        })
        res.on('end', done)
        res.on('error', done)
      })
      req.on('error', () => resolve(null))
      req.setTimeout(3000, () => {
        req.destroy()
        resolve(null)
      })
    })
  }
}
