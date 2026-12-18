/**
 * RTSP/1.0 client for one RAOP control connection. Requests are strictly serialised (one in
 * flight), every request has a timeout, and a timeout or a broken connection is fatal: the
 * connection is torn down and every waiter is rejected.
 */
import { randomBytes } from 'node:crypto'
import { connect, isIPv6 } from 'node:net'
import type { Socket } from 'node:net'
import { FarscreenError } from '../../../shared/model.ts'
import { digestResponse } from './packets.ts'

export const USER_AGENT = 'iTunes/7.6.2 (Windows; N;)'
const MAX_HEADER_BYTES = 16 * 1024
const MAX_BODY_BYTES = 64 * 1024

export interface RtspResponse {
  code: number
  /** Header names lower-cased. */
  headers: Record<string, string>
  body: Buffer
}

export interface RtspRequest {
  /** Defaults to the session URI. */
  uri?: string
  headers?: Record<string, string>
  contentType?: string
  body?: Buffer | string
  /** Overrides the client's request timeout. */
  timeoutMs?: number
}

export interface RtspOptions {
  /** Device name for user-facing messages. */
  name: string
  password?: string
  digestUppercase: boolean
  requestTimeoutMs: number
}

const stripMapped = (a: string | undefined): string => (a ?? '').replace(/^::ffff:/i, '')

/** Opens the TCP connection. Rejects with FarscreenError('unreachable'). */
export function connectRtsp(host: string, port: number, timeoutMs: number, name: string): Promise<Socket> {
  return new Promise((resolve, reject) => {
    const sock = connect({ host, port })
    const fail = (err?: Error): void => {
      clearTimeout(timer)
      sock.removeAllListeners('connect')
      sock.destroy()
      const code = (err as NodeJS.ErrnoException | undefined)?.code
      const why = code === 'ECONNREFUSED' ? ' It refused the connection.' : err ? '' : ' It did not answer in time.'
      reject(new FarscreenError('unreachable', `Could not reach ${name}.${why}`, { cause: err }))
    }
    const timer = setTimeout(() => fail(), timeoutMs)
    sock.once('error', fail)
    sock.once('connect', () => {
      clearTimeout(timer)
      sock.removeListener('error', fail)
      sock.setNoDelay(true)
      resolve(sock)
    })
  })
}

interface Pending {
  cseq: number
  resolve: (r: RtspResponse) => void
  reject: (e: Error) => void
  timer: ReturnType<typeof setTimeout>
}

export class RtspClient {
  readonly sessionId = String(randomBytes(4).readUInt32BE(0))
  readonly clientInstance = randomBytes(8).toString('hex').toUpperCase()
  readonly activeRemote = String(randomBytes(4).readUInt32BE(0))
  readonly localAddress: string
  readonly remoteAddress: string
  readonly uri: string
  /** Opaque Session token from SETUP, echoed on every later request. */
  session: string | null = null

  private readonly sock: Socket
  private readonly opts: RtspOptions
  private cseq = 0
  private buf: Buffer = Buffer.alloc(0)
  private pending: Pending | null = null
  private chain: Promise<unknown> = Promise.resolve()
  private digest: { realm: string; nonce: string } | null = null
  private dead: Error | null = null
  private closedByUs = false
  private lostListeners: Array<(reason: string, byPeer: boolean) => void> = []

  constructor(sock: Socket, opts: RtspOptions) {
    this.sock = sock
    this.opts = opts
    this.localAddress = stripMapped(sock.localAddress)
    this.remoteAddress = stripMapped(sock.remoteAddress)
    const host = isIPv6(this.localAddress) ? `[${this.localAddress}]` : this.localAddress
    this.uri = `rtsp://${host}/${this.sessionId}`
    sock.on('data', (d: Buffer | string) => this.onData(typeof d === 'string' ? Buffer.from(d, 'latin1') : d))
    sock.on('error', err => this.fail(new FarscreenError('closed', `The connection to ${opts.name} broke.`, { cause: err })))
    // A plain close (no error before it) is the receiver ending the session; errors and time-outs are the network.
    sock.on('close', () => this.fail(new FarscreenError('closed', `${opts.name} closed the connection.`), true))
  }

  get open(): boolean {
    return this.dead === null
  }

  /**
   * Called once when the connection is lost for any reason other than close(). `byPeer`: the
   * receiver closed it cleanly (not a socket error, time-out or garbled answer).
   */
  onLost(listener: (reason: string, byPeer: boolean) => void): void {
    this.lostListeners.push(listener)
  }

  /** Queue a request. Resolves with any status except 401 (handled with digest auth). */
  request(method: string, req: RtspRequest = {}): Promise<RtspResponse> {
    const run = this.chain.then(() => this.exec(method, req))
    this.chain = run.catch(() => undefined)
    return run
  }

  close(): void {
    if (this.dead) return
    this.closedByUs = true
    this.fail(new FarscreenError('cancelled', 'The session was closed.'))
  }

  private async exec(method: string, req: RtspRequest): Promise<RtspResponse> {
    const uri = req.uri ?? this.uri
    const body = typeof req.body === 'string' ? Buffer.from(req.body, 'utf8') : req.body
    let r = await this.sendOnce(method, uri, req, body)
    if (r.code !== 401) return r
    const name = this.opts.name
    if (this.opts.password === undefined || this.opts.password === '') {
      throw new FarscreenError('auth-required', `${name} asks for a password.`)
    }
    const a = r.headers['www-authenticate'] ?? ''
    const realm = /realm="([^"]*)"/i.exec(a)?.[1]
    const nonce = /nonce="([^"]*)"/i.exec(a)?.[1]
    if (!/^\s*digest\b/i.test(a) || realm === undefined || nonce === undefined) {
      throw new FarscreenError('auth-failed', `${name} did not accept the password.`)
    }
    if (this.digest && this.digest.nonce === nonce && this.digest.realm === realm) {
      // Same challenge again although we answered it: the password is wrong.
      throw new FarscreenError('auth-failed', `The password for ${name} is not correct.`)
    }
    this.digest = { realm, nonce }
    r = await this.sendOnce(method, uri, req, body)
    if (r.code === 401) throw new FarscreenError('auth-failed', `The password for ${name} is not correct.`)
    return r
  }

  private sendOnce(method: string, uri: string, req: RtspRequest, body: Buffer | undefined): Promise<RtspResponse> {
    if (this.dead) return Promise.reject(this.dead)
    const cseq = ++this.cseq
    let s =
      `${method} ${uri} RTSP/1.0\r\nCSeq: ${cseq}\r\nUser-Agent: ${USER_AGENT}\r\n` +
      `Client-Instance: ${this.clientInstance}\r\nDACP-ID: ${this.clientInstance}\r\nActive-Remote: ${this.activeRemote}\r\n`
    if (this.session !== null) s += `Session: ${this.session}\r\n`
    if (this.digest && this.opts.password) {
      const { realm, nonce } = this.digest
      const response = digestResponse({
        username: 'iTunes', realm, nonce, method, uri, password: this.opts.password, upper: this.opts.digestUppercase,
      })
      s += `Authorization: Digest username="iTunes", realm="${realm}", nonce="${nonce}", uri="${uri}", response="${response}"\r\n`
    }
    for (const [k, v] of Object.entries(req.headers ?? {})) {
      if (/[\r\n]/.test(k + v)) return Promise.reject(new FarscreenError('internal', 'Invalid RTSP header.'))
      s += `${k}: ${v}\r\n`
    }
    if (body) s += `Content-Type: ${req.contentType ?? 'application/octet-stream'}\r\nContent-Length: ${body.length}\r\n`
    const head = Buffer.from(s + '\r\n', 'utf8')
    return new Promise<RtspResponse>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.fail(new FarscreenError('unreachable', `${this.opts.name} stopped answering.`))
      }, req.timeoutMs ?? this.opts.requestTimeoutMs)
      this.pending = { cseq, resolve, reject, timer }
      this.sock.write(body ? Buffer.concat([head, body]) : head)
    })
  }

  private onData(d: Buffer): void {
    if (this.dead) return
    this.buf = this.buf.length === 0 ? d : Buffer.concat([this.buf, d])
    for (;;) {
      const end = this.buf.indexOf('\r\n\r\n')
      if (end < 0) {
        if (this.buf.length > MAX_HEADER_BYTES) this.protocolError()
        return
      }
      if (end > MAX_HEADER_BYTES) return this.protocolError()
      const lines = this.buf.subarray(0, end).toString('latin1').split('\r\n')
      const m = /^RTSP\/1\.0 (\d{3})(?: .*)?$/.exec(lines[0]!)
      if (!m) return this.protocolError()
      const headers: Record<string, string> = {}
      for (const line of lines.slice(1)) {
        const i = line.indexOf(':')
        if (i > 0) headers[line.slice(0, i).trim().toLowerCase()] = line.slice(i + 1).trim()
      }
      const lenText = headers['content-length'] ?? '0'
      const len = /^\d{1,9}$/.test(lenText) ? Number(lenText) : -1
      if (len < 0 || len > MAX_BODY_BYTES) return this.protocolError()
      if (this.buf.length < end + 4 + len) return
      const body = Buffer.from(this.buf.subarray(end + 4, end + 4 + len))
      this.buf = this.buf.subarray(end + 4 + len)
      const p = this.pending
      const cseq = headers.cseq
      // Unsolicited or stale answers (wrong CSeq) are ignored.
      if (!p || (cseq !== undefined && Number(cseq) !== p.cseq)) continue
      clearTimeout(p.timer)
      this.pending = null
      p.resolve({ code: Number(m[1]), headers, body })
    }
  }

  private protocolError(): void {
    this.fail(new FarscreenError('rejected', `${this.opts.name} sent an answer Farscreen does not understand.`))
  }

  private fail(err: FarscreenError, byPeer = false): void {
    if (this.dead) return
    this.dead = err
    const p = this.pending
    this.pending = null
    if (p) {
      clearTimeout(p.timer)
      p.reject(err)
    }
    this.sock.destroy()
    this.buf = Buffer.alloc(0)
    if (this.closedByUs) return
    for (const l of this.lostListeners.splice(0)) {
      try {
        l(err.message, byPeer)
      } catch {
        // listeners must not break teardown
      }
    }
  }
}
