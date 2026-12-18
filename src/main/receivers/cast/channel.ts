/**
 * One TLS connection to a Cast device: framing, heartbeat, virtual connections and request/reply
 * correlation. Knows nothing about apps or media; CastConnection builds on it.
 */
import { connect as tlsConnect } from 'node:tls'
import type { TLSSocket } from 'node:tls'
import { Emitter } from '../../core/emitter.ts'
import type { Logger } from '../../core/types.ts'
import { FarscreenError, errorMessage } from '../../../shared/model.ts'
import { CastProtocolError, FrameReader, NS, encodeMessage, frame } from './codec.ts'
import type { CastMessage } from './codec.ts'

export const SENDER_ID = 'sender-0'
export const PLATFORM_ID = 'receiver-0'

/** A JSON payload as received; every field is untrusted. */
export type Json = Record<string, unknown>

export interface ChannelTimings {
  /** TLS connect + handshake. */
  connectMs: number
  /** PING interval while connected. */
  pingMs: number
  /** Declare the device dead after this long without any frame. */
  deadMs: number
}

export const CHANNEL_TIMINGS: ChannelTimings = { connectMs: 10000, pingMs: 5000, deadMs: 15000 }

export interface ChannelEvents {
  [key: string]: unknown[]
  /** Every JSON message addressed to us (after request correlation). */
  message: [namespace: string, sourceId: string, payload: Json]
  /** The socket is gone. Emitted once. */
  closed: [reason: string]
}

interface Pending {
  resolve(reply: Json): void
  reject(err: Error): void
  timer: ReturnType<typeof setTimeout>
}

/** What our CONNECT says about us (the form pychromecast has used against every device family). */
function connectBody(): Json {
  const platform = process.platform === 'win32' ? 3 : process.platform === 'darwin' ? 4 : 6
  return {
    type: 'CONNECT',
    origin: {},
    userAgent: 'Farscreen',
    senderInfo: { sdkType: 2, version: '1.0.0', browserVersion: '1.0.0', platform, connectionType: 1 },
  }
}

export class CastChannel extends Emitter<ChannelEvents> {
  private readonly socket: TLSSocket
  private readonly log: Logger
  private readonly timings: ChannelTimings
  private readonly pending = new Map<number, Pending>()
  private readonly connected = new Set<string>()
  private nextId = 1
  private lastSeen = Date.now()
  private pingTimer: ReturnType<typeof setInterval> | null = null
  private closedReason: string | null = null

  private constructor(socket: TLSSocket, log: Logger, timings: ChannelTimings) {
    super()
    this.socket = socket
    this.log = log
    this.timings = timings
  }

  /** Opens the TLS connection. Device certificates are self-signed, so they are not verified. */
  static open(host: string, port: number, log: Logger, options: { timings?: Partial<ChannelTimings>; signal?: AbortSignal } = {}): Promise<CastChannel> {
    const timings = { ...CHANNEL_TIMINGS, ...options.timings }
    const { signal } = options
    return new Promise((resolve, reject) => {
      if (signal?.aborted) {
        reject(new FarscreenError('cancelled', 'The connection attempt was cancelled.'))
        return
      }
      const socket = tlsConnect({ host, port, rejectUnauthorized: false })
      let settled = false
      const fail = (err: Error): void => {
        if (settled) return
        settled = true
        cleanup()
        socket.destroy()
        reject(err)
      }
      const onError = (err: Error): void =>
        fail(new FarscreenError('unreachable', 'The Cast device could not be reached.', { cause: err }))
      const onClose = (): void => fail(new FarscreenError('unreachable', 'The Cast device closed the connection.'))
      const onAbort = (): void => fail(new FarscreenError('cancelled', 'The connection attempt was cancelled.'))
      const timer = setTimeout(() => fail(new FarscreenError('unreachable', 'The Cast device did not answer in time.')), timings.connectMs)
      const cleanup = (): void => {
        clearTimeout(timer)
        socket.off('error', onError)
        socket.off('close', onClose)
        signal?.removeEventListener('abort', onAbort)
      }
      socket.once('error', onError)
      socket.once('close', onClose)
      signal?.addEventListener('abort', onAbort, { once: true })
      socket.once('secureConnect', () => {
        if (settled) return
        settled = true
        cleanup()
        const channel = new CastChannel(socket, log, timings)
        channel.start()
        resolve(channel)
      })
    })
  }

  get open(): boolean {
    return this.closedReason === null
  }

  /** Local address of the socket: the interface that reaches the device. */
  get localAddress(): string | null {
    return this.socket.localAddress ?? null
  }

  private start(): void {
    this.socket.setNoDelay(true)
    this.socket.setKeepAlive(true, 10000)
    const reader = new FrameReader(m => this.onFrame(m))
    this.socket.on('data', (chunk: Buffer) => {
      if (!this.open) return
      this.lastSeen = Date.now()
      try {
        reader.push(chunk)
      } catch (err) {
        this.close(err instanceof CastProtocolError ? `protocol error: ${err.message}` : errorMessage(err))
      }
    })
    this.socket.on('error', err => this.close(`socket error: ${errorMessage(err)}`))
    this.socket.on('close', () => this.close('socket closed'))
    this.socket.on('end', () => this.close('socket ended'))
    this.connectTo(PLATFORM_ID)
    this.pingTimer = setInterval(() => {
      if (Date.now() - this.lastSeen > this.timings.deadMs) {
        this.close('no heartbeat')
        return
      }
      this.send(PLATFORM_ID, NS.heartbeat, { type: 'PING' })
    }, Math.min(this.timings.pingMs, this.timings.deadMs / 2))
    this.pingTimer.unref?.()
  }

  /** Opens the virtual connection to `destination` (platform or app transport id), once. */
  connectTo(destination: string): void {
    if (this.connected.has(destination)) return
    this.connected.add(destination)
    this.send(destination, NS.connection, connectBody())
  }

  /** Closes a virtual connection (no-op when not open). */
  disconnectFrom(destination: string): void {
    if (!this.connected.delete(destination)) return
    this.send(destination, NS.connection, { type: 'CLOSE' })
  }

  /** Forget a virtual connection the device closed, so a later connectTo() opens it again. */
  forget(destination: string): void {
    this.connected.delete(destination)
  }

  /** Fire-and-forget message. Returns false when the channel is closed. */
  send(destination: string, namespace: string, payload: Json): boolean {
    if (!this.open) return false
    const body = encodeMessage({ sourceId: SENDER_ID, destinationId: destination, namespace, payloadUtf8: JSON.stringify(payload) })
    this.socket.write(frame(body))
    return true
  }

  /**
   * Sends a request with a fresh requestId and resolves with the reply carrying that id, whatever
   * its type (callers interpret error replies). Rejects on timeout or when the channel closes.
   */
  request(destination: string, namespace: string, body: Json, timeoutMs: number, onId?: (requestId: number) => void): Promise<Json> {
    if (!this.open) return Promise.reject(new FarscreenError('closed', 'The connection to the Cast device was lost.'))
    const requestId = this.nextId++
    if (this.nextId > 0x7fffffff) this.nextId = 1
    onId?.(requestId)
    return new Promise<Json>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(requestId)
        reject(new FarscreenError('unreachable', 'The Cast device did not answer in time.'))
      }, timeoutMs)
      this.pending.set(requestId, { resolve, reject, timer })
      try {
        this.send(destination, namespace, { ...body, requestId })
      } catch (err) {
        clearTimeout(timer)
        this.pending.delete(requestId)
        reject(new FarscreenError('invalid', 'The request is too large for the Cast device.', { cause: err }))
      }
    })
  }

  private onFrame(m: CastMessage): void {
    if (m.destinationId !== SENDER_ID && m.destinationId !== '*') return
    if (m.continued) {
      this.log.debug('dropping a chunked message')
      return
    }
    if (m.payloadType !== 0 || m.payloadUtf8 === undefined) return // device auth and other binary payloads
    let payload: unknown
    try {
      payload = JSON.parse(m.payloadUtf8)
    } catch {
      this.log.debug(`unreadable JSON on ${m.namespace}`)
      return
    }
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return
    const json = payload as Json
    if (m.namespace === NS.heartbeat) {
      if (json.type === 'PING') this.send(m.sourceId, NS.heartbeat, { type: 'PONG' })
      return
    }
    if (m.namespace === NS.connection && json.type === 'CLOSE') this.connected.delete(m.sourceId)
    // Spontaneous broadcasts use requestId 0; launch progress arrives keyed by launchRequestId.
    const id = typeof json.requestId === 'number' ? json.requestId : json.launchRequestId
    if (typeof id === 'number' && id > 0 && json.type !== 'LAUNCH_STATUS') {
      const p = this.pending.get(id)
      if (p) {
        this.pending.delete(id)
        clearTimeout(p.timer)
        // Trackers see the status first, then the awaiting code continues.
        this.emit('message', m.namespace, m.sourceId, json)
        p.resolve(json)
        return
      }
    }
    this.emit('message', m.namespace, m.sourceId, json)
  }

  /** Idempotent. Rejects everything pending. */
  close(reason = 'closed'): void {
    if (this.closedReason !== null) return
    this.closedReason = reason
    if (this.pingTimer) clearInterval(this.pingTimer)
    this.pingTimer = null
    for (const [id, p] of this.pending) {
      clearTimeout(p.timer)
      this.pending.delete(id)
      p.reject(new FarscreenError('closed', 'The connection to the Cast device was lost.'))
    }
    // destroy(), not end(): end() can leave the connection half-open on these devices.
    this.socket.destroy()
    this.log.debug(`channel closed: ${reason}`)
    this.emit('closed', reason)
  }
}
