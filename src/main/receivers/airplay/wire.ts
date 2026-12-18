/**
 * One AirPlay TCP connection. It carries HTTP/1.1 and RTSP/1.0 messages alike (Node's http
 * module cannot), optionally inside the HAP encrypted framing, and can also answer requests the
 * receiver sends on it (reverse event channel, AirPlay 2 event channel). Requests are strictly
 * one at a time; a request that times out takes the connection down, since the stream would no
 * longer line up.
 */
import { createHash } from 'node:crypto'
import { Socket } from 'node:net'
import { FarscreenError } from '../../../shared/model.ts'
import { HapCipher } from './crypto.ts'

export interface WireMessage {
  protocol: string
  headers: Record<string, string>
  body: Buffer
}

export interface WireResponse extends WireMessage {
  status: number
  reason: string
}

export interface WireRequest extends WireMessage {
  method: string
  uri: string
}

export interface WireReply {
  status?: number
  headers?: Record<string, string>
  body?: Buffer
}

export interface RequestOptions {
  protocol?: 'HTTP/1.1' | 'RTSP/1.0'
  headers?: Record<string, string | number>
  body?: Buffer
  timeoutMs?: number
  /** Do not answer a 401 with Digest credentials (pairing requests). */
  noDigest?: boolean
}

const MAX_HEAD = 64 * 1024
const MAX_BODY = 8 * 1024 * 1024
const DEFAULT_TIMEOUT_MS = 10_000

const md5 = (s: string): string => createHash('md5').update(s, 'utf8').digest('hex')

/** `Digest realm="AirPlay", nonce="…"` → fields. */
export function parseChallenge(header: string): Record<string, string> | null {
  if (!/^\s*digest\s/i.test(header)) return null
  const out: Record<string, string> = {}
  const re = /(\w+)\s*=\s*(?:"([^"]*)"|([^\s,]+))/g
  for (let m = re.exec(header); m; m = re.exec(header)) out[m[1]!.toLowerCase()] = m[2] ?? m[3] ?? ''
  return out.nonce ? out : null
}

/** RFC 2617 Digest without qop, as AirPlay receivers expect it. */
export function digestHeader(o: { username: string; realm: string; nonce: string; method: string; uri: string; password: string }): string {
  const ha1 = md5(`${o.username}:${o.realm}:${o.password}`)
  const ha2 = md5(`${o.method}:${o.uri}`)
  const response = md5(`${ha1}:${o.nonce}:${ha2}`)
  return `Digest username="${o.username}", realm="${o.realm}", nonce="${o.nonce}", uri="${o.uri}", response="${response}"`
}

export class Wire {
  readonly socket: Socket
  readonly name: string
  /** Password for HTTP Digest challenges; undefined = report 'auth-required'. */
  password: string | undefined
  /** Digest user name (AirPlay video: "AirPlay"). */
  digestUser = 'AirPlay'
  /** Headers added to every RTSP request (CSeq is added automatically). */
  rtspHeaders: Record<string, string> = {}
  /** Answers requests the far end sends on this connection. */
  onRequest: ((request: WireRequest) => WireReply | void) | null = null

  private cipher: HapCipher | null = null
  private buffer: Buffer = Buffer.alloc(0)
  private pending: { resolve: (r: WireResponse) => void; reject: (e: Error) => void } | null = null
  private queue: Promise<unknown> = Promise.resolve()
  private cseq = 0
  private challenge: Record<string, string> | null = null
  private closeReason: string | null = null
  private closeListeners: Array<(reason: string) => void> = []

  private constructor(socket: Socket, name: string) {
    this.socket = socket
    this.name = name
    socket.setNoDelay(true)
    socket.setKeepAlive(true, 15_000)
    socket.on('data', (data: Buffer) => this.onData(data))
    socket.on('error', err => this.close(`socket error: ${err.message}`))
    socket.on('close', () => this.close('connection closed by the receiver'))
  }

  /** Opens a TCP connection. Rejects with FarscreenError('unreachable'). */
  static connect(host: string, port: number, name: string, timeoutMs = 5000, signal?: AbortSignal): Promise<Wire> {
    return new Promise((resolve, reject) => {
      if (signal?.aborted) return reject(new FarscreenError('cancelled', 'Cancelled.'))
      const socket = new Socket()
      let done = false
      const finish = (err: Error | null): void => {
        if (done) return
        done = true
        clearTimeout(timer)
        signal?.removeEventListener('abort', onAbort)
        socket.removeListener('error', onError)
        if (err) {
          socket.destroy()
          reject(err)
        } else resolve(new Wire(socket, name))
      }
      const onError = (err: NodeJS.ErrnoException): void =>
        finish(Object.assign(new FarscreenError('unreachable', `${name} could not be reached.`, { cause: err }), { errno: err.code }))
      const onAbort = (): void => finish(new FarscreenError('cancelled', 'Cancelled.'))
      const timer = setTimeout(() => finish(new FarscreenError('unreachable', `${name} did not answer.`)), timeoutMs)
      signal?.addEventListener('abort', onAbort, { once: true })
      socket.once('error', onError)
      socket.connect({ host, port }, () => finish(null))
    })
  }

  get closed(): boolean {
    return this.closeReason !== null
  }

  get localAddress(): string {
    return (this.socket.localAddress ?? '127.0.0.1').replace(/^::ffff:/, '')
  }

  get remoteAddress(): string {
    return (this.socket.remoteAddress ?? '').replace(/^::ffff:/, '')
  }

  onClose(listener: (reason: string) => void): () => void {
    if (this.closeReason !== null) {
      const reason = this.closeReason
      queueMicrotask(() => listener(reason))
      return () => undefined
    }
    this.closeListeners.push(listener)
    return () => {
      this.closeListeners = this.closeListeners.filter(l => l !== listener)
    }
  }

  /** Switches to the HAP framing. Call between two messages. */
  enableEncryption(outKey: Buffer, inKey: Buffer): void {
    this.cipher = new HapCipher(outKey, inKey)
    if (this.buffer.length) {
      // Bytes that arrived after the last plaintext message are already ciphertext.
      const raw = this.buffer
      this.buffer = Buffer.alloc(0)
      this.onData(raw)
    }
  }

  get encrypted(): boolean {
    return this.cipher !== null
  }

  /** Idempotent. */
  close(reason = 'closed'): void {
    if (this.closeReason !== null) return
    this.closeReason = reason
    this.socket.destroy()
    const p = this.pending
    this.pending = null
    p?.reject(new FarscreenError('closed', `The connection to ${this.name} was closed.`))
    for (const l of this.closeListeners.splice(0)) {
      try {
        l(reason)
      } catch {
        // listeners must not break teardown
      }
    }
  }

  /** Sends a request and resolves with the response (any status). Queued behind earlier ones. */
  request(method: string, uri: string, options: RequestOptions = {}): Promise<WireResponse> {
    const run = this.queue.then(() => this.exchange(method, uri, options))
    this.queue = run.catch(() => undefined)
    return run
  }

  private async exchange(method: string, uri: string, options: RequestOptions): Promise<WireResponse> {
    let response = await this.once(method, uri, options, this.authorization(method, uri, options))
    if (response.status === 401 && !options.noDigest) {
      const challenge = parseChallenge(response.headers['www-authenticate'] ?? '')
      if (!challenge) return response
      if (this.password === undefined) throw new FarscreenError('auth-required', `${this.name} asks for a password.`)
      const retried = this.challenge !== null && this.challenge.nonce === challenge.nonce
      this.challenge = challenge
      if (retried) throw new FarscreenError('auth-failed', `${this.name} did not accept the password.`)
      response = await this.once(method, uri, options, this.authorization(method, uri, options))
      if (response.status === 401) throw new FarscreenError('auth-failed', `${this.name} did not accept the password.`)
    }
    return response
  }

  private authorization(method: string, uri: string, options: RequestOptions): string | undefined {
    if (!this.challenge || this.password === undefined || options.noDigest) return undefined
    return digestHeader({
      username: this.digestUser, realm: this.challenge.realm ?? 'AirPlay', nonce: this.challenge.nonce!, method, uri,
      password: this.password,
    })
  }

  private once(method: string, uri: string, options: RequestOptions, authorization: string | undefined): Promise<WireResponse> {
    if (this.closeReason !== null) return Promise.reject(new FarscreenError('closed', `The connection to ${this.name} was closed.`))
    const protocol = options.protocol ?? 'HTTP/1.1'
    const rtsp = protocol.startsWith('RTSP')
    const body = options.body ?? Buffer.alloc(0)
    const headers: Record<string, string | number> = {}
    if (rtsp) {
      headers.CSeq = this.cseq++
      Object.assign(headers, this.rtspHeaders)
    }
    Object.assign(headers, options.headers ?? {})
    if (authorization) headers.Authorization = authorization
    // Legacy receivers want Content-Length: 0 on body-less HTTP requests; RTSP peers do not.
    if (body.length > 0 || (!rtsp && (method === 'POST' || method === 'PUT'))) headers['Content-Length'] = body.length
    const head = [`${method} ${uri} ${protocol}`, ...Object.entries(headers).map(([k, v]) => `${k}: ${v}`), '', ''].join('\r\n')
    const expectCseq = rtsp ? String(headers.CSeq) : null
    return new Promise<WireResponse>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending = null
        reject(new FarscreenError('unreachable', `${this.name} did not answer in time.`))
        this.close('request timed out')
      }, options.timeoutMs ?? DEFAULT_TIMEOUT_MS)
      timer.unref?.()
      this.pending = {
        resolve: r => {
          clearTimeout(timer)
          if (expectCseq !== null && r.headers.cseq !== undefined && r.headers.cseq !== expectCseq) {
            reject(new FarscreenError('rejected', `${this.name} answered out of order.`))
            this.close('CSeq mismatch')
            return
          }
          resolve(r)
        },
        reject: e => {
          clearTimeout(timer)
          reject(e)
        },
      }
      this.send(Buffer.concat([Buffer.from(head, 'latin1'), body]))
    })
  }

  private send(data: Buffer): void {
    if (this.closeReason !== null) return
    this.socket.write(this.cipher ? this.cipher.encrypt(data) : data)
  }

  private onData(data: Buffer): void {
    if (this.closeReason !== null) return
    let plain: Buffer
    try {
      plain = this.cipher ? this.cipher.decrypt(data) : data
    } catch {
      this.close('decryption failed')
      return
    }
    this.buffer = this.buffer.length ? Buffer.concat([this.buffer, plain]) : plain
    try {
      while (this.closeReason === null && this.parseOne()) {
        // keep parsing
      }
    } catch (err) {
      this.close(err instanceof Error ? err.message : 'protocol error')
    }
  }

  /** Parses one complete message from the buffer; false when more bytes are needed. */
  private parseOne(): boolean {
    const end = this.buffer.indexOf('\r\n\r\n')
    if (end < 0) {
      if (this.buffer.length > MAX_HEAD) throw new Error('header too large')
      return false
    }
    if (end > MAX_HEAD) throw new Error('header too large')
    const lines = this.buffer.toString('latin1', 0, end).split('\r\n')
    const headers: Record<string, string> = {}
    for (const line of lines.slice(1)) {
      const at = line.indexOf(':')
      if (at <= 0) continue
      headers[line.slice(0, at).trim().toLowerCase()] = line.slice(at + 1).trim()
    }
    if (/chunked/i.test(headers['transfer-encoding'] ?? '')) throw new Error('chunked encoding is not supported')
    const lengthText = headers['content-length'] ?? '0'
    if (!/^\d{1,10}$/.test(lengthText)) throw new Error('bad Content-Length')
    const length = Number(lengthText)
    if (length > MAX_BODY) throw new Error('body too large')
    if (this.buffer.length < end + 4 + length) return false
    const body = Buffer.from(this.buffer.subarray(end + 4, end + 4 + length))
    this.buffer = this.buffer.subarray(end + 4 + length)

    const first = lines[0]!
    const res = /^((?:HTTP|RTSP)\/\d\.\d) (\d{3})(?: (.*))?$/.exec(first)
    if (res) {
      const status = Number(res[2])
      if (status === 100) return true
      const p = this.pending
      if (!p) throw new Error('unexpected response')
      this.pending = null
      p.resolve({ protocol: res[1]!, status, reason: res[3] ?? '', headers, body })
      return true
    }
    const req = /^([A-Z_-]{1,32}) (\S{1,2048}) ((?:HTTP|RTSP)\/\d\.\d)$/.exec(first)
    if (!req) throw new Error('malformed message')
    this.answer({ method: req[1]!, uri: req[2]!, protocol: req[3]!, headers, body })
    return true
  }

  private answer(request: WireRequest): void {
    let reply: WireReply | void = undefined
    try {
      reply = this.onRequest?.(request)
    } catch {
      reply = { status: 500 }
    }
    const status = reply?.status ?? 200
    const body = reply?.body ?? Buffer.alloc(0)
    const headers: Record<string, string> = { 'Content-Length': String(body.length), ...(reply?.headers ?? {}) }
    if (request.protocol.startsWith('RTSP')) {
      headers['Audio-Latency'] ??= '0'
      headers.Server = request.headers.server ?? 'AirTunes/550.10'
    }
    if (request.headers.cseq !== undefined) headers.CSeq = request.headers.cseq
    const reason = status === 200 ? 'OK' : status === 404 ? 'Not Found' : 'Error'
    const head = [`${request.protocol} ${status} ${reason}`, ...Object.entries(headers).map(([k, v]) => `${k}: ${v}`), '', ''].join('\r\n')
    this.send(Buffer.concat([Buffer.from(head, 'latin1'), body]))
  }
}
