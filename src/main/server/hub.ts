/** WebSocket endpoint: handshake checks, limits, keep-alive and dispatch of validated messages. */
import type { IncomingMessage } from 'node:http'
import type { Duplex } from 'node:stream'
import { WebSocketServer } from 'ws'
import type { RawData, WebSocket } from 'ws'
import { randomId } from '../core/ids.ts'
import type { Logger, Unsubscribe, WebClient, WebHub } from '../core/types.ts'
import { WEB_PROTOCOL_VERSION } from '../../shared/web.ts'
import type { ClientToServer, ServerToClient } from '../../shared/web.ts'
import { BYE_RELOAD, BYE_SHUTDOWN } from '../../web/receiver/bye.ts'
import { isAllowedOrigin, normalizeAddress } from './origin.ts'
import { NOT_ALLOWED, parseHello, parseReceiverMessage, parseRemoteMessage } from './validate.ts'
import type { Parsed, Role } from './validate.ts'

export interface HubLimits {
  /** A client that does not say hello in time is dropped. */
  helloMs: number
  pingMs: number
  maxMissedPings: number
  /** Largest accepted frame (an SDP offer is at most a few tens of kB). */
  maxPayload: number
  maxClients: number
  maxPerAddress: number
  /** Sustained and burst message rate of one client. */
  messagesPerSec: number
  messageBurst: number
  /** Unsent data at which a stalled client is dropped. */
  maxBufferedBytes: number
  maxInvalid: number
}

export const DEFAULT_LIMITS: HubLimits = {
  helloMs: 10_000,
  pingMs: 6000,
  maxMissedPings: 3,
  maxPayload: 256 * 1024,
  maxClients: 64,
  maxPerAddress: 16,
  messagesPerSec: 250,
  messageBurst: 500,
  maxBufferedBytes: 4 * 1024 * 1024,
  maxInvalid: 20,
}

/** Time a peer gets to finish the closing handshake. */
const CLOSE_GRACE_MS = 1500

type ReceiverHandler = Parameters<WebHub['onReceiver']>[0]
type RemoteHandler = Parameters<WebHub['onRemote']>[0]

class HubClient implements WebClient<ClientToServer, ServerToClient> {
  readonly id = randomId(9)
  readonly remoteAddress: string
  readonly userAgent: string
  role: Role | null = null
  missedPings = 0
  invalid = 0
  private tokens: number
  private refilledAt = Date.now()
  private readonly ws: WebSocket
  private readonly log: Logger
  private readonly limits: HubLimits
  private readonly messageListeners = new Set<(message: ClientToServer) => void>()
  private readonly closeListeners = new Set<() => void>()
  private ended = false

  constructor(ws: WebSocket, req: IncomingMessage, log: Logger, limits: HubLimits) {
    this.ws = ws
    this.log = log
    this.limits = limits
    this.tokens = limits.messageBurst
    this.remoteAddress = normalizeAddress(req.socket.remoteAddress)
    this.userAgent = String(req.headers['user-agent'] ?? '').slice(0, 400)
  }

  get open(): boolean {
    return !this.ended && this.ws.readyState === this.ws.OPEN
  }

  send(message: ServerToClient): void {
    if (!this.open) return
    if (this.ws.bufferedAmount > this.limits.maxBufferedBytes) {
      this.log.info(`dropping stalled client ${this.remoteAddress}`)
      this.terminate()
      return
    }
    this.ws.send(JSON.stringify(message), () => undefined) // errors surface as 'close'
  }

  onMessage(listener: (message: ClientToServer) => void): Unsubscribe {
    this.messageListeners.add(listener)
    return () => this.messageListeners.delete(listener)
  }

  onClose(listener: () => void): Unsubscribe {
    this.closeListeners.add(listener)
    return () => this.closeListeners.delete(listener)
  }

  close(reason: string): void {
    if (this.ended) return
    this.send({ t: 'bye', reason })
    this.ws.close(1000)
    const timer = setTimeout(() => this.ws.terminate(), CLOSE_GRACE_MS)
    timer.unref()
    this.ws.once('close', () => clearTimeout(timer))
    this.finish()
  }

  terminate(): void {
    this.ws.terminate()
    this.finish()
  }

  deliver(message: ClientToServer): void {
    for (const listener of [...this.messageListeners]) {
      if (this.ended) return
      try {
        listener(message)
      } catch (err) {
        this.log.error('message handler failed', err)
      }
    }
  }

  /** Token bucket; false when the client sends faster than any sane page would. */
  admit(): boolean {
    const now = Date.now()
    const refill = ((now - this.refilledAt) / 1000) * this.limits.messagesPerSec
    this.tokens = Math.min(this.limits.messageBurst, this.tokens + refill)
    this.refilledAt = now
    if (this.tokens < 1) return false
    this.tokens -= 1
    return true
  }

  /** Runs the close listeners exactly once, whoever ended the connection. */
  finish(): void {
    if (this.ended) return
    this.ended = true
    const listeners = [...this.closeListeners]
    this.closeListeners.clear()
    this.messageListeners.clear()
    for (const listener of listeners) {
      try {
        listener()
      } catch (err) {
        this.log.error('close handler failed', err)
      }
    }
  }
}

export class SocketHub implements WebHub {
  private readonly log: Logger
  private readonly limits: HubLimits
  private readonly wss: WebSocketServer
  private readonly clients = new Set<HubClient>()
  private receiverHandler: ReceiverHandler | null = null
  private remoteHandler: RemoteHandler | null = null
  private pingTimer: ReturnType<typeof setInterval> | null = null
  private accepting = false

  constructor(log: Logger, limits: Partial<HubLimits> = {}) {
    this.log = log.child('ws')
    this.limits = { ...DEFAULT_LIMITS, ...limits }
    this.wss = new WebSocketServer({
      noServer: true,
      maxPayload: this.limits.maxPayload,
      perMessageDeflate: false,
      clientTracking: false,
    })
  }

  onReceiver(handler: ReceiverHandler): void {
    this.receiverHandler = handler
  }

  onRemote(handler: RemoteHandler): void {
    this.remoteHandler = handler
  }

  start(): void {
    this.accepting = true
    if (this.pingTimer) return
    this.pingTimer = setInterval(() => this.ping(), this.limits.pingMs)
    this.pingTimer.unref()
  }

  stop(): void {
    this.accepting = false
    if (this.pingTimer) clearInterval(this.pingTimer)
    this.pingTimer = null
    for (const client of [...this.clients]) client.close(BYE_SHUTDOWN)
  }

  /** 'upgrade' event of the HTTP server. */
  handleUpgrade(req: IncomingMessage, socket: Duplex, head: Buffer): void {
    const onError = (): void => {
      socket.destroy()
    }
    socket.on('error', onError)
    const refuse = (status: string): void => {
      socket.end(`HTTP/1.1 ${status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`, () => socket.destroy())
    }
    const address = normalizeAddress(req.socket.remoteAddress)
    if (!this.accepting) return refuse('503 Service Unavailable')
    if ((req.url ?? '').split('?')[0] !== '/ws') return refuse('404 Not Found')
    if (!isAllowedOrigin(req.headers.origin, req.headers.host)) {
      this.log.warn(`refused a connection from ${address}: foreign origin or host name`)
      return refuse('403 Forbidden')
    }
    let same = 0
    for (const c of this.clients) if (c.remoteAddress === address) same++
    if (this.clients.size >= this.limits.maxClients || same >= this.limits.maxPerAddress) {
      this.log.warn(`refused a connection from ${address}: too many connections`)
      return refuse('503 Service Unavailable')
    }
    this.wss.handleUpgrade(req, socket, head, ws => {
      socket.off('error', onError)
      this.accept(ws, req)
    })
  }

  private accept(ws: WebSocket, req: IncomingMessage): void {
    const client = new HubClient(ws, req, this.log, this.limits)
    this.clients.add(client)
    const helloTimer = setTimeout(() => client.close('No greeting received.'), this.limits.helloMs)
    helloTimer.unref()
    client.onClose(() => {
      clearTimeout(helloTimer)
      this.clients.delete(client)
    })
    ws.on('error', err => this.log.debug(`socket error from ${client.remoteAddress}: ${err.message}`))
    ws.on('close', () => client.finish())
    ws.on('message', (data, isBinary) => {
      if (!client.open) return
      if (isBinary) return client.close('Binary messages are not supported.')
      if (!client.admit()) {
        this.log.warn(`client ${client.remoteAddress} exceeded the message rate`)
        return client.close('Too many messages.')
      }
      if (client.role !== null) return this.receive(client, textOf(data))
      clearTimeout(helloTimer)
      this.greet(client, textOf(data))
    })
  }

  private greet(client: HubClient, text: string): void {
    const parsed = parseHello(text)
    if (!parsed.ok) {
      this.log.info(`invalid greeting from ${client.remoteAddress}: ${parsed.reason}`)
      return client.close('The greeting was not understood.')
    }
    const hello = parsed.message
    if (hello.v !== WEB_PROTOCOL_VERSION) return client.close(BYE_RELOAD)
    const handler = hello.role === 'receiver' ? this.receiverHandler : this.remoteHandler
    if (!handler) return client.close('Farscreen is still starting.')
    client.role = hello.role
    try {
      ;(handler as (h: typeof hello, c: unknown) => void)(hello, client)
    } catch (err) {
      this.log.error('connection handler failed', err)
      client.close('Something went wrong.')
    }
  }

  private receive(client: HubClient, text: string): void {
    const parsed: Parsed<ClientToServer> = client.role === 'receiver' ? parseReceiverMessage(text) : parseRemoteMessage(text)
    if (parsed.ok) {
      client.missedPings = 0
      client.deliver(parsed.message)
      return
    }
    this.log.info(`invalid message from ${client.remoteAddress}: ${parsed.reason}`)
    if (++client.invalid > this.limits.maxInvalid) return client.close('Too many invalid messages.')
    if (client.role === 'remote' && parsed.commandId !== undefined) {
      const error =
        parsed.reason === NOT_ALLOWED ? 'This action is not available from a remote.' : 'The request was not understood.'
      client.send({ t: 'result', id: parsed.commandId, result: { ok: false, error, errorCode: 'invalid' } })
    }
  }

  private ping(): void {
    for (const client of [...this.clients]) {
      if (client.role === null) continue // covered by the greeting deadline
      if (client.missedPings >= this.limits.maxMissedPings) {
        this.log.info(`client ${client.remoteAddress} stopped answering`)
        client.terminate()
        continue
      }
      client.missedPings++
      client.send({ t: 'ping' })
    }
  }
}

function textOf(data: RawData): string {
  if (Array.isArray(data)) return Buffer.concat(data).toString('utf8')
  return data instanceof ArrayBuffer ? Buffer.from(data).toString('utf8') : data.toString('utf8')
}
