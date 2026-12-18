/** WebSocket to the computer that keeps itself connected. */
import type { ReceiverToServer, ServerToReceiver } from '../../shared/web.ts'

const FIRST_DELAY_MS = 800
const MAX_DELAY_MS = 12_000
const CONNECT_TIMEOUT_MS = 8000
/** The server pings every few seconds; longer silence means the connection is dead. */
const SILENCE_MS = 25_000

export interface LinkHandlers {
  hello(): ReceiverToServer
  message(message: ServerToReceiver): void
  /** The connection ended or could not be made; a retry is scheduled. */
  down(): void
}

export class Link {
  private readonly handlers: LinkHandlers
  private ws: WebSocket | null = null
  private delay = FIRST_DELAY_MS
  private retry = 0
  private watchdog = 0

  constructor(handlers: LinkHandlers) {
    this.handlers = handlers
    window.addEventListener('online', () => this.hurry())
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') this.hurry()
    })
    // Closing at once lets the computer notice a reload immediately.
    window.addEventListener('pagehide', () => this.drop())
    window.addEventListener('pageshow', e => {
      if (e.persisted) this.hurry()
    })
  }

  connect(): void {
    window.clearTimeout(this.retry)
    this.retry = 0
    this.drop()
    let ws: WebSocket
    try {
      ws = new WebSocket(`ws://${location.host}/ws`)
    } catch {
      return this.lost(null)
    }
    this.ws = ws
    this.watch(CONNECT_TIMEOUT_MS)
    ws.onopen = () => {
      if (this.ws !== ws) return
      this.watch(SILENCE_MS)
      this.send(this.handlers.hello())
    }
    ws.onmessage = event => {
      if (this.ws !== ws) return
      this.watch(SILENCE_MS)
      let message: ServerToReceiver
      try {
        message = JSON.parse(String(event.data)) as ServerToReceiver
      } catch {
        return
      }
      if (message.t === 'ping') return this.send({ t: 'pong' })
      if (message.t === 'welcome') this.delay = FIRST_DELAY_MS
      this.handlers.message(message)
    }
    ws.onclose = () => this.lost(ws)
    ws.onerror = () => undefined // 'close' follows
  }

  send(message: ReceiverToServer): void {
    if (this.ws && this.ws.readyState === 1) this.ws.send(JSON.stringify(message))
  }

  /** Waits at least this long before the next attempt. */
  backOff(ms: number): void {
    this.delay = Math.max(this.delay, ms)
  }

  /** Try now instead of waiting for the timer. */
  hurry(): void {
    if (this.retry) {
      this.delay = FIRST_DELAY_MS
      this.connect()
    } else if (!this.ws) {
      this.connect()
    }
  }

  private lost(ws: WebSocket | null): void {
    if (ws && this.ws !== ws) return
    this.drop()
    const wait = this.delay * (0.8 + Math.random() * 0.4)
    this.delay = Math.min(MAX_DELAY_MS, this.delay * 1.7)
    window.clearTimeout(this.retry)
    this.retry = window.setTimeout(() => this.connect(), wait)
    this.handlers.down()
  }

  private drop(): void {
    window.clearTimeout(this.watchdog)
    const ws = this.ws
    this.ws = null
    if (!ws) return
    ws.onopen = ws.onmessage = ws.onclose = null
    try {
      ws.close()
    } catch {
      // never opened
    }
  }

  private watch(ms: number): void {
    window.clearTimeout(this.watchdog)
    this.watchdog = window.setTimeout(() => this.lost(this.ws), ms)
  }
}
