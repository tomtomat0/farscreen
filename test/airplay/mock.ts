/**
 * In-process mock AirPlay receivers for tests:
 *  - 'legacy': Kodi / Apple TV 3 style (plain HTTP /play, /scrub, /rate, /stop, /playback-info,
 *    /photo, /reverse events), optional Digest password and legacy device verification.
 *  - 'atv':    AirPlay 2 Apple TV style (HAP pair-setup with PIN or transient 3939, pair-verify,
 *    encrypted RTSP: SETUP/event channel/RECORD/feedback, /play, /playback-info).
 *  - 'tv':     AirPlay 2 third-party TV (no /play: play-queue /command over a type-130 stream).
 * The receiver side of SRP and of every signature is computed here, not by the client code.
 */
import { createCipheriv, createDecipheriv, createHash, randomBytes } from 'node:crypto'
import { createServer } from 'node:net'
import type { Server, Socket } from 'node:net'
import { HapCipher, edPublicKey, edSign, edVerify, hkdf, minBytes, modPow, namedNonce, open, padBytes, seal, toBig, x25519, xPublicKey } from '../../src/main/receivers/airplay/crypto.ts'
import { N2048, N3072 } from '../../src/main/receivers/airplay/crypto.ts'
import { decodeBplist, encodeBplist, parsePlist, parseTextParameters } from '../../src/main/receivers/airplay/plist.ts'
import type { PlistValue } from '../../src/main/receivers/airplay/plist.ts'
import { TLV, tlvDecode, tlvEncode } from '../../src/main/receivers/airplay/tlv8.ts'

export interface MockOptions {
  variant: 'legacy' | 'atv' | 'tv'
  /** Legacy: Digest password. AirPlay 2: password used as the SRP code. */
  password?: string
  /** Legacy device verification code. */
  legacyPin?: string
  /** HAP pairing code shown "on screen". */
  pin?: string
  /** Accept transient pairing (X-Apple-HKP: 4). */
  transient?: boolean
  /** Answer /play with 500 this many times first. */
  fail500?: number
  /** /playback-info polls that report "not ready" after /play. */
  loadingPolls?: number
  deviceId?: string
  /** Never answer /play (a receiver that hangs). */
  hangPlay?: boolean
  /** Legacy: accept /play at once but send the answer this much later. */
  playDelayMs?: number
}

interface Req {
  method: string
  path: string
  protocol: string
  headers: Record<string, string>
  body: Buffer
}

interface Srp {
  N: bigint
  g: bigint
  alg: 'sha1' | 'sha512'
  I: string
  salt: Buffer
  b: bigint
  B: bigint
  v: bigint
  legacy: boolean
  K?: Buffer
}

const H = (alg: string, ...parts: Buffer[]): Buffer => {
  const h = createHash(alg)
  for (const p of parts) h.update(p)
  return h.digest()
}
const md5 = (s: string): string => createHash('md5').update(s).digest('hex')

function srpStart(legacy: boolean, I: string, P: string): Srp {
  const N = legacy ? N2048 : N3072
  const g = legacy ? 2n : 5n
  const alg = legacy ? 'sha1' : 'sha512'
  const len = minBytes(N).length
  const salt = randomBytes(16)
  const x = toBig(H(alg, salt, H(alg, Buffer.from(`${I}:${P}`))))
  const v = modPow(g, x, N)
  const k = toBig(H(alg, minBytes(N), padBytes(g, len)))
  let b: bigint
  let B: bigint
  do {
    b = toBig(randomBytes(32))
    B = (k * v + modPow(g, b, N)) % N
  } while (padBytes(B, len)[0] === 0)
  return { N, g, alg, I, salt, b, B, v, legacy }
}

/** Returns M2 when the client's proof is right, else null. */
function srpFinish(s: Srp, Abuf: Buffer, M1: Buffer): Buffer | null {
  const len = minBytes(s.N).length
  const A = toBig(Abuf)
  const u = toBig(H(s.alg, padBytes(A, len), padBytes(s.B, len)))
  const S = minBytes(modPow((A * modPow(s.v, u, s.N)) % s.N, s.b, s.N))
  const K = s.legacy ? Buffer.concat([H(s.alg, S, Buffer.from([0, 0, 0, 0])), H(s.alg, S, Buffer.from([0, 0, 0, 1]))]) : H(s.alg, S)
  const hx = Buffer.from(H(s.alg, minBytes(s.N)).map((v, i) => v ^ H(s.alg, minBytes(s.g))[i]!))
  const expect = H(s.alg, hx, H(s.alg, Buffer.from(s.I)), s.salt, minBytes(A), minBytes(s.B), K)
  if (!expect.equals(M1)) return null
  s.K = K
  return H(s.alg, minBytes(A), M1, K)
}

class Conn {
  readonly socket: Socket
  cipher: HapCipher | null = null
  buf: Buffer = Buffer.alloc(0)
  verified = false
  srp: Srp | null = null
  hkp = ''
  verify: { ePriv: Buffer; ePub: Buffer; clientEPub: Buffer; shared: Buffer } | null = null
  legacyVerify: { authPub: Buffer; shared: Buffer; atvPub: Buffer; verifyPub: Buffer } | null = null
  reverse = false
  constructor(socket: Socket) {
    this.socket = socket
  }
  write(data: Buffer): void {
    if (!this.socket.destroyed) this.socket.write(this.cipher ? this.cipher.encrypt(data) : data)
  }
}

function serialize(first: string, headers: Record<string, string | number>, body: Buffer): Buffer {
  const all = { ...headers, 'Content-Length': body.length }
  return Buffer.concat([Buffer.from([first, ...Object.entries(all).map(([k, v]) => `${k}: ${v}`), '', ''].join('\r\n'), 'latin1'), body])
}

/** Pulls complete messages out of a buffer (requests and responses). */
function* messages(conn: Conn): Generator<{ first: string; headers: Record<string, string>; body: Buffer }> {
  for (;;) {
    const end = conn.buf.indexOf('\r\n\r\n')
    if (end < 0) return
    const lines = conn.buf.toString('latin1', 0, end).split('\r\n')
    const headers: Record<string, string> = {}
    for (const l of lines.slice(1)) {
      const at = l.indexOf(':')
      if (at > 0) headers[l.slice(0, at).trim().toLowerCase()] = l.slice(at + 1).trim()
    }
    const len = Number(headers['content-length'] ?? 0)
    if (conn.buf.length < end + 4 + len) return
    const body = Buffer.from(conn.buf.subarray(end + 4, end + 4 + len))
    conn.buf = conn.buf.subarray(end + 4 + len)
    yield { first: lines[0]!, headers, body }
  }
}

export interface Media {
  duration: number
  position: number
  rate: number
}

export class MockReceiver {
  readonly o: MockOptions
  readonly host = '127.0.0.1'
  port = 0
  /** `METHOD path` of every request, in order (after decryption). */
  readonly log: string[] = []
  readonly plays: Array<Record<string, unknown>> = []
  readonly photos: Buffer[] = []
  readonly commands: Array<Record<string, PlistValue>> = []
  readonly setups: Array<Record<string, PlistValue>> = []
  pinShown = 0
  phase: 'idle' | 'loading' | 'playing' = 'idle'
  media: Media | null = null
  volume: number | null = null
  /** Respond to /playback-info as if nothing were loaded (test can force "stopped on the device"). */
  readonly serverLtsk = randomBytes(32)
  readonly serverId = Buffer.from('11:22:33:44:55:66', 'ascii')
  readonly paired = new Map<string, Buffer>()
  legacyPaired: Buffer | null = null
  private server: Server
  private eventServer: Server | null = null
  private eventConns = new Set<Conn>()
  private conns = new Set<Conn>()
  private loadingLeft = 0
  private fail500: number
  private nonce = 'n' + randomBytes(6).toString('hex')
  private secretFor = new Map<Conn, Buffer>()
  private cseq = 0
  private endAfterPoll = false

  constructor(options: MockOptions) {
    this.o = options
    this.fail500 = options.fail500 ?? 0
    this.server = createServer(socket => this.accept(socket))
  }

  get deviceId(): string {
    return this.o.deviceId ?? 'AA:BB:CC:00:11:22'
  }

  /** TXT record as the device would advertise it. */
  txt(): Record<string, string> {
    if (this.o.variant === 'legacy') {
      return {
        deviceid: this.deviceId, features: '0x20F7', model: 'Xbmc,1', srcvers: '101.28',
        ...(this.o.password ? { pw: '1' } : {}), ...(this.o.legacyPin ? { flags: '0x200' } : {}),
      }
    }
    if (this.o.variant === 'atv') {
      return {
        deviceid: this.deviceId, features: '0x4A7FDFD5,0x3C155FDE', model: 'AppleTV6,2', srcvers: '770.8.1',
        flags: this.o.password ? '0x80' : this.o.transient ? '0x4' : '0x244',
      }
    }
    // A TV with video v2 only (bit 49), AirPlay 2 (38) and transient-capable bit 48, plus photos.
    return { deviceid: this.deviceId, features: '0x40000002,0x20040', model: 'OLED42C2', srcvers: '377.40.00', flags: '0x200' }
  }

  start(): Promise<void> {
    return new Promise(r => this.server.listen(0, this.host, () => {
      this.port = (this.server.address() as { port: number }).port
      r()
    }))
  }

  async close(): Promise<void> {
    for (const c of [...this.conns, ...this.eventConns]) c.socket.destroy()
    await new Promise(r => this.server.close(r))
    if (this.eventServer) await new Promise(r => this.eventServer!.close(r))
  }

  /** Drops every client connection (device went away). */
  dropAll(): void {
    for (const c of [...this.conns, ...this.eventConns]) c.socket.destroy()
  }

  get openConnections(): number {
    return [...this.conns].filter(c => !c.socket.destroyed).length
  }

  private accept(socket: Socket): void {
    const conn = new Conn(socket)
    this.conns.add(conn)
    socket.on('close', () => this.conns.delete(conn))
    socket.on('error', () => undefined)
    socket.on('data', (data: Buffer) => {
      try {
        conn.buf = Buffer.concat([conn.buf, conn.cipher ? conn.cipher.decrypt(data) : data])
      } catch {
        socket.destroy()
        return
      }
      for (const m of messages(conn)) {
        const req = /^(\S+) (\S+) (\S+)$/.exec(m.first)
        if (!req || /^\d/.test(req[2]!)) continue // a response to something we sent
        this.handle(conn, { method: req[1]!, path: req[2]!, protocol: req[3]!, headers: m.headers, body: m.body })
      }
    })
  }

  private reply(conn: Conn, req: Req, status: number, body: Buffer = Buffer.alloc(0), headers: Record<string, string | number> = {}): void {
    const h: Record<string, string | number> = { ...headers }
    if (req.headers.cseq !== undefined) h.CSeq = req.headers.cseq
    conn.write(serialize(`${req.protocol} ${status} ${status === 200 ? 'OK' : 'X'}`, h, body))
  }

  private plist(conn: Conn, req: Req, value: PlistValue, xml = false): void {
    if (xml) {
      const v = value as Record<string, unknown>
      const items = Object.entries(v).map(([k, x]) =>
        `<key>${k}</key>${typeof x === 'number' ? (Number.isInteger(x) ? `<integer>${x}</integer>` : `<real>${x}</real>`) : typeof x === 'boolean' ? `<${x}/>` : `<string>${String(x)}</string>`}`)
      this.reply(conn, req, 200, Buffer.from(`<?xml version="1.0"?><plist version="1.0"><dict>${items.join('')}</dict></plist>`), { 'Content-Type': 'text/x-apple-plist+xml' })
      return
    }
    this.reply(conn, req, 200, encodeBplist(value), { 'Content-Type': 'application/x-apple-binary-plist' })
  }

  private handle(conn: Conn, req: Req): void {
    const path = req.path.split('?')[0]!
    const query = new URLSearchParams(req.path.split('?')[1] ?? '')
    this.log.push(`${req.method} ${req.path}`)
    if (this.o.variant === 'legacy') this.legacy(conn, req, path, query)
    else this.ap2(conn, req, path, query)
  }

  // ---- legacy ---------------------------------------------------------------------------------

  private digestOk(req: Req): boolean {
    const auth = req.headers.authorization ?? ''
    const f: Record<string, string> = {}
    for (const m of auth.matchAll(/(\w+)="([^"]*)"/g)) f[m[1]!] = m[2]!
    if (f.nonce !== this.nonce) return false
    const ha1 = md5(`${f.username}:AirPlay:${this.o.password}`)
    return f.response === md5(`${ha1}:${this.nonce}:${md5(`${req.method}:${f.uri}`)}`)
  }

  private legacy(conn: Conn, req: Req, path: string, query: URLSearchParams): void {
    if (this.o.password && !this.digestOk(req)) {
      this.reply(conn, req, 401, Buffer.alloc(0), { 'WWW-Authenticate': `Digest realm="AirPlay", nonce="${this.nonce}"` })
      return
    }
    if (this.o.legacyPin && !conn.verified && !path.startsWith('/pair-')) {
      this.reply(conn, req, 403)
      return
    }
    switch (`${req.method} ${path}`) {
      case 'GET /server-info':
        return this.plist(conn, req, { deviceid: this.deviceId, features: 0x20f7, model: 'Xbmc,1', protovers: '1.0', srcvers: '101.28' }, true)
      case 'POST /pair-pin-start':
        this.pinShown++
        return this.reply(conn, req, 200)
      case 'POST /pair-setup-pin':
        return this.legacySetup(conn, req)
      case 'POST /pair-verify':
        return this.legacyVerify(conn, req)
      case 'POST /reverse':
        conn.reverse = true
        return this.reply(conn, req, 101, Buffer.alloc(0), { Upgrade: 'PTTH/1.0', Connection: 'Upgrade' })
      case 'POST /play': {
        if (this.o.hangPlay) return
        if (this.fail500 > 0) {
          this.fail500--
          return this.reply(conn, req, 500)
        }
        const body = /text\/parameters/.test(req.headers['content-type'] ?? '')
          ? parseTextParameters(req.body.toString())
          : (decodeBplist(req.body) as Record<string, unknown>)
        this.plays.push({ ...body, userAgent: req.headers['user-agent'], sessionId: req.headers['x-apple-session-id'] })
        this.beginLoading()
        if (this.o.playDelayMs) {
          setTimeout(() => this.reply(conn, req, 200), this.o.playDelayMs)
          return
        }
        return this.reply(conn, req, 200)
      }
      case 'GET /playback-info':
        return this.plist(conn, req, this.playbackInfo(), true)
      case 'POST /rate':
        if (this.media) this.media.rate = Number(query.get('value'))
        return this.reply(conn, req, 200)
      case 'POST /scrub':
        if (this.media) this.media.position = Number(query.get('position'))
        return this.reply(conn, req, 200)
      case 'GET /scrub':
        return this.reply(conn, req, 200, Buffer.from(`duration: ${this.media?.duration ?? 0}\nposition: ${this.media?.position ?? 0}\n`))
      case 'POST /stop':
        this.phase = 'idle'
        this.media = null
        this.reply(conn, req, 200)
        this.event('stopped')
        return
      case 'PUT /photo':
        this.photos.push(req.body)
        return this.reply(conn, req, 200)
      case 'POST /volume':
        this.volume = Number(query.get('volume'))
        return this.reply(conn, req, 200)
      default:
        return this.reply(conn, req, 404)
    }
  }

  private legacySetup(conn: Conn, req: Req): void {
    const d = decodeBplist(req.body) as Record<string, PlistValue>
    if (d.method === 'pin') {
      conn.srp = srpStart(true, String(d.user), this.o.legacyPin ?? '')
      return this.plist(conn, req, { pk: padBytes(conn.srp.B, 256), salt: conn.srp.salt })
    }
    if (Buffer.isBuffer(d.pk) && Buffer.isBuffer(d.proof) && conn.srp) {
      const M2 = srpFinish(conn.srp, d.pk, d.proof)
      if (!M2) return this.reply(conn, req, 470)
      return this.plist(conn, req, { proof: M2 })
    }
    if (Buffer.isBuffer(d.epk) && Buffer.isBuffer(d.authTag) && conn.srp?.K) {
      const K = conn.srp.K
      const key = H('sha512', Buffer.from('Pair-Setup-AES-Key'), K).subarray(0, 16)
      const iv = Buffer.from(H('sha512', Buffer.from('Pair-Setup-AES-IV'), K).subarray(0, 16))
      iv[15] = (iv[15]! + 1) & 0xff
      const dec = createDecipheriv('aes-128-gcm', key, iv)
      dec.setAuthTag(d.authTag)
      try {
        this.legacyPaired = Buffer.concat([dec.update(d.epk), dec.final()])
      } catch {
        return this.reply(conn, req, 470)
      }
      return this.plist(conn, req, { epk: randomBytes(32), authTag: randomBytes(16) })
    }
    this.reply(conn, req, 400)
  }

  private legacyVerify(conn: Conn, req: Req): void {
    const b = req.body
    if (b[0] === 1 && b.length === 68) {
      const verifyPub = b.subarray(4, 36)
      const authPub = b.subarray(36, 68)
      const priv = randomBytes(32)
      const atvPub = xPublicKey(priv)
      const shared = x25519(priv, verifyPub)
      conn.legacyVerify = { authPub: Buffer.from(authPub), shared, atvPub, verifyPub: Buffer.from(verifyPub) }
      const key = H('sha512', Buffer.from('Pair-Verify-AES-Key'), shared).subarray(0, 16)
      const iv = H('sha512', Buffer.from('Pair-Verify-AES-IV'), shared).subarray(0, 16)
      const ctr = createCipheriv('aes-128-ctr', key, iv)
      const atvData = ctr.update(edSign(this.serverLtsk, Buffer.concat([atvPub, verifyPub])))
      return this.reply(conn, req, 200, Buffer.concat([atvPub, atvData]), { 'Content-Type': 'application/octet-stream' })
    }
    const v = conn.legacyVerify
    if (b[0] === 0 && b.length === 68 && v) {
      const key = H('sha512', Buffer.from('Pair-Verify-AES-Key'), v.shared).subarray(0, 16)
      const iv = H('sha512', Buffer.from('Pair-Verify-AES-IV'), v.shared).subarray(0, 16)
      const ctr = createDecipheriv('aes-128-ctr', key, iv)
      ctr.update(Buffer.alloc(64))
      const sig = ctr.update(b.subarray(4))
      const known = this.legacyPaired && this.legacyPaired.equals(v.authPub)
      if (known && edVerify(v.authPub, Buffer.concat([v.verifyPub, v.atvPub]), sig)) {
        conn.verified = true
        return this.reply(conn, req, 200)
      }
    }
    this.reply(conn, req, 470)
  }

  // ---- AirPlay 2 -----------------------------------------------------------------------------

  private ap2(conn: Conn, req: Req, path: string, query: URLSearchParams): void {
    const key = `${req.method} ${path}`
    if (key === 'GET /info') {
      const f = this.txt().features!.split(',')
      return this.plist(conn, req, {
        features: (BigInt(f[1] ?? '0x0') << 32n) | BigInt(f[0]!), statusFlags: Number(this.txt().flags), deviceID: this.deviceId,
        model: this.txt().model!, name: 'Mock TV', pk: edPublicKey(this.serverLtsk),
      })
    }
    if (key === 'POST /pair-pin-start') {
      this.pinShown++
      return this.reply(conn, req, 200)
    }
    if (key === 'POST /pair-setup') return this.hapSetup(conn, req)
    if (key === 'POST /pair-verify') return this.hapVerify(conn, req)
    if (!conn.cipher) return this.reply(conn, req, 470)
    const tv = this.o.variant === 'tv'
    switch (key) {
      case `SETUP ${path}`: {
        const body = decodeBplist(req.body) as Record<string, PlistValue>
        this.setups.push(body)
        if (Array.isArray(body.streams)) return this.plist(conn, req, { streams: [{ streamID: 7, type: 130 }] })
        void this.openEventServer(conn).then(port => this.plist(conn, req, { eventPort: port, timingPort: 0 }))
        return
      }
      case `RECORD ${path}`:
      case 'POST /feedback':
        return this.reply(conn, req, 200)
      case 'POST /play': {
        if (tv) return this.reply(conn, req, 404)
        if (this.fail500 > 0) {
          this.fail500--
          return this.reply(conn, req, 500)
        }
        this.plays.push({ ...(decodeBplist(req.body) as Record<string, unknown>), protocol: req.protocol })
        this.beginLoading()
        return this.reply(conn, req, 200)
      }
      case 'GET /playback-info':
        if (tv) return this.reply(conn, req, 404)
        return this.plist(conn, req, this.playbackInfo())
      case 'PUT /setProperty':
        return tv ? this.reply(conn, req, 501) : this.plist(conn, req, { errorCode: 0 })
      case 'POST /rate':
        if (this.media) this.media.rate = Number(query.get('value'))
        return this.reply(conn, req, 200)
      case 'POST /scrub':
        if (this.media) this.media.position = Number(query.get('position'))
        return this.reply(conn, req, 200)
      case 'PUT /photo':
        this.photos.push(req.body)
        return this.reply(conn, req, 200)
      case 'POST /command': {
        if (req.headers['x-apple-streamid'] !== '7') return this.reply(conn, req, 400)
        const outer = decodeBplist(req.body) as { params?: { data?: Buffer } }
        const inner = outer.params?.data ? (decodeBplist(outer.params.data) as Record<string, PlistValue>) : null
        if (!inner) return this.reply(conn, req, 400)
        this.commands.push(inner)
        this.reply(conn, req, 200)
        if (inner.type === 'insertPlayQueueItem') this.beginLoading()
        if (inner.type === 'setRate') {
          if (this.phase === 'loading') this.media = { duration: 100, position: 0, rate: 1 }
          this.phase = 'playing'
          this.media!.rate = Number(inner.rate)
          this.sendCommand({ type: 'playbackState', name: Number(inner.rate) === 0 ? 'paused' : 'playing', params: { position: this.media!.position, duration: 100 } })
        }
        return
      }
      default:
        return this.reply(conn, req, 404)
    }
  }

  private hapSetup(conn: Conn, req: Req): void {
    const tlv = tlvDecode(req.body)
    const state = tlv.get(TLV.state)?.[0]
    const transient = req.headers['x-apple-hkp'] === '4'
    const send = (items: Array<[number, Buffer]>): void =>
      this.reply(conn, req, 200, tlvEncode(items), { 'Content-Type': 'application/octet-stream' })
    if (state === 1) {
      if (transient && !this.o.transient) return this.reply(conn, req, 470)
      conn.hkp = transient ? '4' : '3'
      const code = transient ? '3939' : (this.o.password ?? this.o.pin ?? '')
      conn.srp = srpStart(false, 'Pair-Setup', code)
      return send([[TLV.state, Buffer.from([2])], [TLV.salt, conn.srp.salt], [TLV.publicKey, padBytes(conn.srp.B, 384)]])
    }
    if (state === 3 && conn.srp) {
      const M2 = srpFinish(conn.srp, tlv.get(TLV.publicKey)!, tlv.get(TLV.proof)!)
      if (!M2) return send([[TLV.state, Buffer.from([4])], [TLV.error, Buffer.from([2])]])
      send([[TLV.state, Buffer.from([4])], [TLV.proof, M2]])
      if (conn.hkp === '4') this.encrypt(conn, conn.srp.K!)
      return
    }
    if (state === 5 && conn.srp?.K) {
      const K = conn.srp.K
      const key = hkdf(K, 'Pair-Setup-Encrypt-Salt', 'Pair-Setup-Encrypt-Info')
      const sub = tlvDecode(open(key, namedNonce('PS-Msg05'), tlv.get(TLV.encryptedData)!))
      const id = sub.get(TLV.identifier)!
      const ltpk = sub.get(TLV.publicKey)!
      const deviceX = hkdf(K, 'Pair-Setup-Controller-Sign-Salt', 'Pair-Setup-Controller-Sign-Info')
      if (!edVerify(ltpk, Buffer.concat([deviceX, id, ltpk]), sub.get(TLV.signature)!)) {
        return send([[TLV.state, Buffer.from([6])], [TLV.error, Buffer.from([2])]])
      }
      this.paired.set(id.toString(), ltpk)
      const accX = hkdf(K, 'Pair-Setup-Accessory-Sign-Salt', 'Pair-Setup-Accessory-Sign-Info')
      const serverLtpk = edPublicKey(this.serverLtsk)
      const inner = tlvEncode([
        [TLV.identifier, this.serverId], [TLV.publicKey, serverLtpk],
        [TLV.signature, edSign(this.serverLtsk, Buffer.concat([accX, this.serverId, serverLtpk]))],
      ])
      return send([[TLV.state, Buffer.from([6])], [TLV.encryptedData, seal(key, namedNonce('PS-Msg06'), inner)]])
    }
    this.reply(conn, req, 400)
  }

  private hapVerify(conn: Conn, req: Req): void {
    const tlv = tlvDecode(req.body)
    const state = tlv.get(TLV.state)?.[0]
    const send = (items: Array<[number, Buffer]>): void =>
      this.reply(conn, req, 200, tlvEncode(items), { 'Content-Type': 'application/octet-stream' })
    if (state === 1) {
      const clientEPub = tlv.get(TLV.publicKey)!
      const ePriv = randomBytes(32)
      const ePub = xPublicKey(ePriv)
      const shared = x25519(ePriv, clientEPub)
      conn.verify = { ePriv, ePub, clientEPub, shared }
      const key = hkdf(shared, 'Pair-Verify-Encrypt-Salt', 'Pair-Verify-Encrypt-Info')
      const sig = edSign(this.serverLtsk, Buffer.concat([ePub, this.serverId, clientEPub]))
      const enc = seal(key, namedNonce('PV-Msg02'), tlvEncode([[TLV.identifier, this.serverId], [TLV.signature, sig]]))
      return send([[TLV.state, Buffer.from([2])], [TLV.publicKey, ePub], [TLV.encryptedData, enc]])
    }
    if (state === 3 && conn.verify) {
      const v = conn.verify
      const key = hkdf(v.shared, 'Pair-Verify-Encrypt-Salt', 'Pair-Verify-Encrypt-Info')
      const sub = tlvDecode(open(key, namedNonce('PV-Msg03'), tlv.get(TLV.encryptedData)!))
      const id = sub.get(TLV.identifier)!
      const ltpk = this.paired.get(id.toString())
      if (!ltpk || !edVerify(ltpk, Buffer.concat([v.clientEPub, id, v.ePub]), sub.get(TLV.signature)!)) {
        return send([[TLV.state, Buffer.from([4])], [TLV.error, Buffer.from([2])]])
      }
      send([[TLV.state, Buffer.from([4])]])
      this.encrypt(conn, v.shared)
      return
    }
    this.reply(conn, req, 400)
  }

  /** Server side of the control channel: reads with Control-Write, writes with Control-Read. */
  private encrypt(conn: Conn, secret: Buffer): void {
    conn.cipher = new HapCipher(hkdf(secret, 'Control-Salt', 'Control-Read-Encryption-Key'), hkdf(secret, 'Control-Salt', 'Control-Write-Encryption-Key'))
    this.secretFor.set(conn, secret)
  }

  private openEventServer(control: Conn): Promise<number> {
    const secret = this.secretFor.get(control)!
    return new Promise(resolve => {
      this.eventServer?.close()
      const server = createServer(socket => {
        const conn = new Conn(socket)
        conn.cipher = new HapCipher(hkdf(secret, 'Events-Salt', 'Events-Write-Encryption-Key'), hkdf(secret, 'Events-Salt', 'Events-Read-Encryption-Key'))
        this.eventConns.add(conn)
        socket.on('error', () => undefined)
        socket.on('close', () => this.eventConns.delete(conn))
        socket.on('data', (d: Buffer) => {
          try {
            conn.buf = Buffer.concat([conn.buf, conn.cipher!.decrypt(d)])
          } catch {
            socket.destroy()
            return
          }
          for (const m of messages(conn)) this.log.push(`event-reply ${m.first}`)
        })
        this.sendCommand({ type: 'updateInfo', value: { name: 'Mock TV' } })
      })
      this.eventServer = server
      server.listen(0, this.host, () => resolve((server.address() as { port: number }).port))
    })
  }

  /** Sends a command to the sender on the AirPlay 2 event channel. */
  sendCommand(command: Record<string, PlistValue>): void {
    const body = encodeBplist({ params: { data: encodeBplist(command) } })
    for (const c of this.eventConns) {
      c.write(serialize('POST /command RTSP/1.0', { CSeq: this.cseq++, 'Content-Type': 'application/x-apple-binary-plist' }, body))
    }
  }

  // ---- shared playback simulation ---------------------------------------------------------------

  private beginLoading(): void {
    this.phase = 'loading'
    this.media = null
    this.loadingLeft = this.o.loadingPolls ?? 1
  }

  private playbackInfo(): Record<string, PlistValue> {
    if (this.phase === 'loading') {
      if (this.loadingLeft-- > 0) return { readyToPlay: false }
      this.phase = 'playing'
      this.media = { duration: 100, position: 0, rate: 1 }
    }
    if (this.phase !== 'playing' || !this.media) return {}
    if (this.endAfterPoll) {
      this.endAfterPoll = false
      const last = { duration: this.media.duration, position: this.media.position, rate: 0, readyToPlay: true }
      setTimeout(() => {
        this.phase = 'idle'
        this.event('stopped')
      }, 5)
      return last
    }
    this.media.position = Math.min(this.media.duration, this.media.position + this.media.rate * 0.5)
    return { duration: this.media.duration, position: this.media.position, rate: this.media.rate, readyToPlay: true, playbackLikelyToKeepUp: true }
  }

  /** Playback finished or was stopped with the TV's remote. */
  endPlayback(atEnd: boolean): void {
    if (this.media && atEnd && this.o.variant !== 'tv') {
      // Report the final position once more, as a real player does before it unloads.
      this.media.position = this.media.duration
      this.media.rate = 0
      this.endAfterPoll = true
      return
    }
    this.phase = 'idle'
    if (this.o.variant === 'tv') {
      this.sendCommand(atEnd ? { type: 'notification', name: 'itemPlayedToEnd' } : { type: 'playbackState', name: 'stopped' })
    } else this.event('stopped')
  }

  /** Legacy reverse-channel event. */
  event(state: string): void {
    const body = Buffer.from(`<?xml version="1.0"?><plist version="1.0"><dict><key>category</key><string>video</string><key>sessionID</key><integer>3</integer><key>state</key><string>${state}</string></dict></plist>`)
    for (const c of this.conns) {
      if (c.reverse) c.write(serialize('POST /event HTTP/1.1', { 'Content-Type': 'text/x-apple-plist+xml', 'X-Apple-Session-ID': 'x' }, body))
    }
  }

  parse(body: Buffer): PlistValue {
    return parsePlist(body)
  }
}
