/**
 * WebSocket of the phone remote: greeting, keep-alive, reconnect with backoff, and requests that
 * get an answer (or a timeout). DOM-free: the socket constructor and timers are passed in, so the
 * same code runs in the page and under `node --test` against a fake computer.
 *
 * Rules taken from the server (src/main/server/remote.ts and hub.ts):
 *  - 'denied' is final: the server follows it with 'bye' and closes. No automatic retry.
 *  - 'bye' with BYE_RELOAD means this page is out of date; any other 'bye' means try again later.
 *  - the server pings every few seconds, so a silent socket is a dead one.
 */
import type { Command, CommandResult } from '../../shared/commands.ts'
import type { RemoteToServer, ServerToRemote } from '../../shared/web.ts'
import { BYE_RELOAD, BYE_SHUTDOWN } from '../receiver/bye.ts'
import type { InputCommand, Timers } from './gestures.ts'

export interface SocketLike {
  readonly readyState: number
  readonly bufferedAmount: number
  send(data: string): void
  close(code?: number): void
  onopen: ((event: unknown) => void) | null
  onmessage: ((event: { data: unknown }) => void) | null
  onclose: ((event: unknown) => void) | null
  onerror: ((event: unknown) => void) | null
}

export type SocketFactory = (url: string) => SocketLike

export interface LinkHandlers {
  /** Greeting for a fresh socket, or null when there is nothing to pair with (the socket is closed). */
  hello(): Extract<RemoteToServer, { t: 'hello' }> | null
  /** welcome, state, preview. */
  message(message: ServerToRemote): void
  /** The computer refused this phone. The link stays stopped until connect() is called. */
  denied(reason: string): void
  /** The connection ended or could not be made; another try follows in `retryInMs`. */
  down(reason: string | null, retryInMs: number): void
  /** The computer runs a newer version of this page. The link stays stopped. */
  reload(): void
  /** An input command (pointer, keys) failed. */
  inputFailed(error: string): void
}

export interface LinkOptions {
  url: string
  socket: SocketFactory
  timers?: Timers
  random?: () => number
  firstDelayMs?: number
  maxDelayMs?: number
  connectTimeoutMs?: number
  /** Longest silence before the socket is considered dead (the server pings every 6 s). */
  silenceMs?: number
  commandTimeoutMs?: number
  /** Unsent bytes above which pointer motion waits. */
  congestedBytes?: number
}

const OPEN = 1
const MAX_INPUT_IDS = 400

export const LOST = 'The connection to the computer was lost.'
export const NOT_CONNECTED = 'Not connected to the computer.'
export const NO_ANSWER = 'The computer did not answer in time.'

interface Pending {
  resolve(result: CommandResult): void
  timer: unknown
}

export class RemoteLink {
  private readonly handlers: LinkHandlers
  private readonly url: string
  private readonly factory: SocketFactory
  private readonly timers: Timers
  private readonly random: () => number
  private readonly firstDelay: number
  private readonly maxDelay: number
  private readonly connectTimeout: number
  private readonly silence: number
  private readonly commandTimeout: number
  private readonly congestedBytes: number
  private ws: SocketLike | null = null
  private welcomed = false
  private delay: number
  private retryTimer: unknown = null
  private watchdog: unknown = null
  private nextId = 1
  private readonly pending = new Map<number, Pending>()
  private readonly inputIds = new Set<number>()
  private previews: string[] = []
  private stopped = true
  private disposed = false

  constructor(handlers: LinkHandlers, options: LinkOptions) {
    this.handlers = handlers
    this.url = options.url
    this.factory = options.socket
    this.timers = options.timers ?? { set: (fn, ms) => setTimeout(fn, ms), clear: h => clearTimeout(h as ReturnType<typeof setTimeout>) }
    this.random = options.random ?? Math.random
    this.firstDelay = options.firstDelayMs ?? 800
    this.maxDelay = options.maxDelayMs ?? 15_000
    this.connectTimeout = options.connectTimeoutMs ?? 8000
    this.silence = options.silenceMs ?? 25_000
    this.commandTimeout = options.commandTimeoutMs ?? 30_000
    this.congestedBytes = options.congestedBytes ?? 16 * 1024
    this.delay = this.firstDelay
  }

  /** Welcomed by the computer on the current socket. */
  get online(): boolean {
    return this.welcomed && this.ws !== null && this.ws.readyState === OPEN
  }

  /** True while the link tries to stay connected (not stopped, denied or disposed). */
  get running(): boolean {
    return !this.stopped
  }

  /** Connects now (again), replacing any socket and pending retry. */
  connect(): void {
    if (this.disposed) return
    this.stopped = false
    this.clearRetry()
    this.drop(LOST)
    let ws: SocketLike
    try {
      ws = this.factory(this.url)
    } catch {
      this.lost(null, null)
      return
    }
    this.ws = ws
    this.watch(this.connectTimeout)
    ws.onopen = () => {
      if (this.ws !== ws) return
      const hello = this.handlers.hello()
      if (!hello) {
        this.stop()
        return
      }
      this.watch(this.silence)
      this.write(hello)
    }
    ws.onmessage = event => {
      if (this.ws !== ws) return
      this.watch(this.silence)
      this.receive(ws, event.data)
    }
    ws.onclose = () => this.lost(ws, null)
    ws.onerror = () => undefined // 'close' follows
  }

  /** Try now instead of waiting for the backoff timer (page shown again, network back). */
  hurry(): void {
    if (this.stopped || this.disposed) return
    if (this.retryTimer !== null) {
      this.delay = this.firstDelay
      this.connect()
    }
  }

  /** Disconnects and stays disconnected until connect(). */
  stop(): void {
    this.stopped = true
    this.clearRetry()
    this.drop(NOT_CONNECTED)
  }

  dispose(): void {
    if (this.disposed) return
    this.stop()
    this.disposed = true
  }

  /** Sends a command and resolves with the computer's answer; never rejects. */
  run(command: Command): Promise<CommandResult> {
    if (!this.online) return Promise.resolve({ ok: false, error: NOT_CONNECTED, errorCode: 'closed' })
    const id = this.nextId++
    return new Promise(resolve => {
      const timer = this.timers.set(() => {
        if (this.pending.delete(id)) resolve({ ok: false, error: NO_ANSWER, errorCode: 'unreachable' })
      }, this.commandTimeout)
      this.pending.set(id, { resolve, timer })
      this.write({ t: 'command', id, command })
    })
  }

  /** Fire-and-forget input; only failures are reported (through handlers.inputFailed). */
  input(command: InputCommand): boolean {
    if (!this.online) return false
    const isMotion = command.type === 'input.pointerMove' || command.type === 'input.scroll'
    if (isMotion && this.congested()) return false
    const id = this.nextId++
    this.inputIds.add(id)
    if (this.inputIds.size > MAX_INPUT_IDS) {
      const oldest = this.inputIds.values().next().value
      if (oldest !== undefined) this.inputIds.delete(oldest)
    }
    this.write({ t: 'command', id, command })
    return true
  }

  /** Sources to receive live previews of; sent again after every welcome. */
  setPreviews(sourceIds: string[]): void {
    const next = sourceIds.slice(0, 12)
    if (next.join('\n') === this.previews.join('\n')) return
    this.previews = next
    if (this.online) this.write({ t: 'previews', sourceIds: next })
  }

  congested(): boolean {
    return this.ws !== null && this.ws.bufferedAmount > this.congestedBytes
  }

  // ---- internals ------------------------------------------------------------------------------

  private receive(ws: SocketLike, data: unknown): void {
    if (typeof data !== 'string' || data.length > 4 * 1024 * 1024) return
    let message: ServerToRemote
    try {
      message = JSON.parse(data) as ServerToRemote
    } catch {
      return
    }
    if (!message || typeof message !== 'object' || typeof message.t !== 'string') return
    switch (message.t) {
      case 'ping':
        this.write({ t: 'pong' })
        return
      case 'welcome':
        if (!message.state || typeof message.key !== 'string') return
        this.welcomed = true
        this.delay = this.firstDelay
        this.handlers.message(message)
        if (this.ws === ws && this.previews.length > 0) this.write({ t: 'previews', sourceIds: this.previews })
        return
      case 'state':
        if (!this.welcomed || !message.state) return
        this.handlers.message(message)
        return
      case 'preview':
        if (this.welcomed && typeof message.sourceId === 'string') this.handlers.message(message)
        return
      case 'result':
        this.settle(message.id, message.result)
        return
      case 'denied': {
        const reason = typeof message.reason === 'string' ? message.reason : 'The computer refused this phone.'
        this.stop()
        this.handlers.denied(reason)
        return
      }
      case 'bye': {
        const reason = typeof message.reason === 'string' ? message.reason : null
        if (reason === BYE_RELOAD) {
          this.stop()
          this.handlers.reload()
          return
        }
        // Farscreen is closing: no point in hammering it straight away.
        if (reason === BYE_SHUTDOWN) this.delay = Math.max(this.delay, 3000)
        this.lost(ws, reason)
        return
      }
    }
  }

  private settle(id: unknown, result: unknown): void {
    if (typeof id !== 'number') return
    const answer: CommandResult =
      result && typeof result === 'object' && typeof (result as CommandResult).ok === 'boolean'
        ? (result as CommandResult)
        : { ok: false, error: 'The computer sent an answer this page does not understand.' }
    const pending = this.pending.get(id)
    if (pending) {
      this.pending.delete(id)
      this.timers.clear(pending.timer)
      pending.resolve(answer)
      return
    }
    if (this.inputIds.delete(id) && !answer.ok) this.handlers.inputFailed(answer.error ?? 'The computer could not do that.')
  }

  private write(message: RemoteToServer): void {
    const ws = this.ws
    if (!ws || ws.readyState !== OPEN) return
    try {
      ws.send(JSON.stringify(message))
    } catch {
      // closing: 'close' follows
    }
  }

  private lost(ws: SocketLike | null, reason: string | null): void {
    if (ws && this.ws !== ws) return
    if (this.stopped) return
    this.drop(LOST)
    const wait = Math.round(this.delay * (0.8 + this.random() * 0.4))
    this.delay = Math.min(this.maxDelay, this.delay * 1.7)
    this.clearRetry()
    this.retryTimer = this.timers.set(() => {
      this.retryTimer = null
      this.connect()
    }, wait)
    this.handlers.down(reason, wait)
  }

  /** Closes the socket without callbacks and answers every open request with `error`. */
  private drop(error: string): void {
    this.clearWatchdog()
    this.welcomed = false
    const ws = this.ws
    this.ws = null
    if (ws) {
      ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null
      try {
        ws.close()
      } catch {
        // never opened
      }
    }
    this.inputIds.clear()
    const open = [...this.pending.values()]
    this.pending.clear()
    for (const p of open) {
      this.timers.clear(p.timer)
      p.resolve({ ok: false, error, errorCode: 'closed' })
    }
  }

  private watch(ms: number): void {
    this.clearWatchdog()
    const ws = this.ws
    this.watchdog = this.timers.set(() => {
      this.watchdog = null
      this.lost(ws, null)
    }, ms)
  }

  private clearWatchdog(): void {
    if (this.watchdog !== null) this.timers.clear(this.watchdog)
    this.watchdog = null
  }

  private clearRetry(): void {
    if (this.retryTimer !== null) this.timers.clear(this.retryTimer)
    this.retryTimer = null
  }
}
