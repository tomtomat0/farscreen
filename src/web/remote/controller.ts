/**
 * Everything the remote page knows and does, without the DOM: pairing, connection phase, the
 * latest app state, preview versions, notices dismissed on this phone, toasts, and commands that
 * must not pile up (volume sliders).
 */
import type { Command, CommandResult } from '../../shared/commands.ts'
import type { RemoteState, RemoteToServer, ServerToRemote } from '../../shared/web.ts'
import { WEB_PROTOCOL_VERSION } from '../../shared/web.ts'
import type { InputCommand, Timers } from './gestures.ts'
import { RemoteLink } from './link.ts'
import type { LinkOptions, SocketFactory } from './link.ts'
import { playbackStamp } from './logic.ts'
import { normalizeCode } from './pairing.ts'
import type { KeyStore } from './pairing.ts'

/**
 * pair        nothing to pair with yet, or the computer refused (see `reason`)
 * connecting  first connection of this page is being made
 * online      connected and welcomed
 * offline     was online, the connection dropped, retrying
 * reload      this page is out of date and reloading did not help
 */
export type Phase = 'pair' | 'connecting' | 'online' | 'offline' | 'reload'

export interface Toast {
  id: number
  text: string
}

export interface View {
  phase: Phase
  /** Why the computer refused or said goodbye, plain sentence. */
  reason: string | null
  /** Milliseconds until the next try while connecting or offline. */
  retryInMs: number | null
  /** A code was just submitted and is being checked. */
  checkingCode: boolean
  /** Failed attempts in a row before the first welcome. */
  attempts: number
  state: RemoteState | null
  /** Key for /api/thumb and /api/preview. */
  key: string
  previews: Record<string, number>
  /** This phone's clock when the current playback report arrived. */
  playbackSeenAt: number
  dismissed: string[]
  toasts: Toast[]
}

export interface ControllerEnv {
  url: string
  socket: SocketFactory
  keys: KeyStore
  /** Pairing key from the URL fragment (QR code), used only until a key is issued. */
  hashKey: string | null
  name: string
  timers?: Timers
  now?: () => number
  /** Reloads the page; returns false when that would loop (the controller then shows phase 'reload'). */
  reload?: () => boolean
  link?: Partial<Omit<LinkOptions, 'url' | 'socket' | 'timers'>>
}

const TOAST_MS = 4500
const INPUT_TOAST_GAP_MS = 4000
const MAX_TOASTS = 3

export class RemoteController {
  private readonly env: ControllerEnv
  private readonly timers: Timers
  private readonly now: () => number
  private readonly link: RemoteLink
  private readonly listeners = new Set<(view: View) => void>()
  private view: View
  private hashKey: string | null
  private code: string | null = null
  /** Which key the current hello used. */
  private usedKey: 'stored' | 'hash' | null = null
  /** Stored key that was refused while the QR key is tried instead. */
  private setAside: string | null = null
  private everOnline = false
  private toastId = 0
  private lastInputToast = -Infinity
  private readonly latest = new Map<string, { busy: boolean; next: Command | null }>()
  private wantPreviews: string[] = []
  private visible = true
  private lastPlayback = ''
  /** When the notices were made that were dismissed here. */
  private readonly dismissedAt = new Map<string, number>()
  private disposed = false

  constructor(env: ControllerEnv) {
    this.env = env
    this.timers = env.timers ?? { set: (fn, ms) => setTimeout(fn, ms), clear: h => clearTimeout(h as ReturnType<typeof setTimeout>) }
    this.now = env.now ?? Date.now
    this.hashKey = env.hashKey
    this.view = {
      phase: 'pair',
      reason: null,
      retryInMs: null,
      checkingCode: false,
      attempts: 0,
      state: null,
      key: '',
      previews: {},
      playbackSeenAt: 0,
      dismissed: [],
      toasts: [],
    }
    this.link = new RemoteLink(
      {
        hello: () => this.hello(),
        message: message => this.message(message),
        denied: reason => this.denied(reason),
        down: (reason, retryInMs) => this.down(reason, retryInMs),
        reload: () => this.reloadPage(),
        inputFailed: error => this.inputFailed(error),
      },
      { ...env.link, url: env.url, socket: env.socket, timers: this.timers },
    )
  }

  get current(): View {
    return this.view
  }

  subscribe(listener: (view: View) => void): () => void {
    this.listeners.add(listener)
    return () => this.listeners.delete(listener)
  }

  /** Connects when this phone has a key; otherwise asks for the code. */
  start(): void {
    if (this.disposed) return
    if (this.env.keys.get() || this.hashKey) {
      this.set({ phase: this.everOnline ? 'offline' : 'connecting', reason: null, retryInMs: null })
      this.link.connect()
    } else {
      this.set({ phase: 'pair', reason: null })
    }
  }

  /**
   * A new QR key arrived while the page was open (the address changed only in its fragment, which
   * does not reload the page). Pairs with it unless this phone is connected already.
   */
  pairWithKey(key: string): void {
    if (this.disposed) return
    this.hashKey = key
    if (this.view.phase === 'online') return
    this.set({ phase: this.everOnline ? 'offline' : 'connecting', reason: null, retryInMs: null })
    this.link.connect()
  }

  /** Pairs with a six-digit code. Returns an error sentence when the code cannot be right. */
  submitCode(text: string): string | null {
    const code = normalizeCode(text)
    if (!code) return 'Type the six digits shown on the computer.'
    this.code = code
    this.set({ phase: this.everOnline ? 'offline' : 'connecting', reason: null, checkingCode: true, retryInMs: null })
    this.link.connect()
    return null
  }

  /** "Try again" after a refusal or while waiting for the next attempt. */
  retry(): void {
    if (this.link.running) this.link.connect()
    else this.start()
  }

  /** Reconnects at once if the link is meant to be connected (page back from the background). */
  refresh(): void {
    if (this.link.running) this.link.connect()
  }

  /** Page shown again or network back: try at once. */
  wake(): void {
    this.link.hurry()
  }

  /** The page was hidden or shown; previews pause while nobody looks. */
  setVisible(visible: boolean): void {
    this.visible = visible
    this.applyPreviews()
    if (visible) this.link.hurry()
  }

  setPreviews(sourceIds: string[]): void {
    this.wantPreviews = sourceIds.slice(0, 12)
    this.applyPreviews()
  }

  /** Sends a command; a failure is shown as a toast unless `quiet`. */
  async run(command: Command, quiet = false): Promise<CommandResult> {
    const result = await this.link.run(command)
    if (!result.ok && !quiet) this.toast(result.error ?? 'That did not work.')
    return result
  }

  /**
   * For values that change continuously (volume): at most one request per `slot` in flight; while
   * it runs only the newest value is kept and sent afterwards.
   */
  runLatest(slot: string, command: Command): void {
    let entry = this.latest.get(slot)
    if (!entry) {
      entry = { busy: false, next: null }
      this.latest.set(slot, entry)
    }
    if (entry.busy) {
      entry.next = command
      return
    }
    entry.busy = true
    const go = (c: Command): void => {
      void this.run(c).then(() => {
        const e = this.latest.get(slot)
        if (!e) return
        const next = e.next
        e.next = null
        if (next) go(next)
        else this.latest.delete(slot)
      })
    }
    go(command)
  }

  /** Pointer, scroll, keys and text. Returns false when it was not sent. */
  input(command: InputCommand): boolean {
    return this.link.input(command)
  }

  dismissNotice(id: string): void {
    if (this.view.dismissed.indexOf(id) >= 0) return
    const notice = (this.view.state?.notices ?? []).find(n => n.id === id)
    if (notice) this.dismissedAt.set(id, notice.at)
    this.set({ dismissed: this.view.dismissed.concat(id).slice(-200) })
  }

  toast(text: string): void {
    const id = ++this.toastId
    const toasts = this.view.toasts.filter(t => t.text !== text).concat({ id, text }).slice(-MAX_TOASTS)
    this.set({ toasts })
    this.timers.set(() => this.closeToast(id), TOAST_MS)
  }

  closeToast(id: number): void {
    if (!this.view.toasts.some(t => t.id === id)) return
    this.set({ toasts: this.view.toasts.filter(t => t.id !== id) })
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.link.dispose()
    this.listeners.clear()
  }

  // ---- link events ----------------------------------------------------------------------------

  private hello(): Extract<RemoteToServer, { t: 'hello' }> | null {
    const stored = this.env.keys.get()
    const code = this.code
    // A code is used for one greeting only: codes work once and wrong ones lock the phone out.
    this.code = null
    const key = stored ?? this.hashKey
    this.usedKey = stored ? 'stored' : this.hashKey ? 'hash' : null
    if (!key && !code) return null
    return {
      t: 'hello',
      role: 'remote',
      v: WEB_PROTOCOL_VERSION,
      name: this.env.name,
      ...(key ? { key } : {}),
      ...(code ? { code } : {}),
    }
  }

  private message(message: ServerToRemote): void {
    switch (message.t) {
      case 'welcome':
        this.env.keys.set(message.key)
        // The QR key has done its job; reusing it would make the computer issue more keys.
        this.hashKey = null
        this.setAside = null
        this.everOnline = true
        this.lastPlayback = ''
        this.set({
          phase: 'online', reason: null, retryInMs: null, checkingCode: false, attempts: 0, key: message.key,
          ...this.stateFields(message.state),
        })
        this.applyPreviews()
        return
      case 'state':
        this.set(this.stateFields(message.state))
        return
      case 'preview':
        if (typeof message.version === 'number') {
          this.set({ previews: { ...this.view.previews, [message.sourceId]: message.version } })
        }
        return
    }
  }

  private stateFields(state: RemoteState): Partial<View> {
    const stamp = state.queue && state.queue.playback ? playbackStamp(state.queue.playback) : ''
    const fields: Partial<View> = { state }
    if (stamp !== this.lastPlayback) {
      this.lastPlayback = stamp
      fields.playbackSeenAt = this.now()
    }
    // Forget dismissals of notices the computer no longer has, or that it has made again since: more
    // text was not typed, for example.
    const times = new Map((state.notices ?? []).map(n => [n.id, n.at]))
    const dismissed = this.view.dismissed.filter(id => times.has(id) && times.get(id) === this.dismissedAt.get(id))
    for (const id of [...this.dismissedAt.keys()]) if (dismissed.indexOf(id) < 0) this.dismissedAt.delete(id)
    if (dismissed.length !== this.view.dismissed.length) fields.dismissed = dismissed
    return fields
  }

  private denied(reason: string): void {
    this.latest.clear()
    // A stored key that stopped working: the QR key in the address may still be good.
    if (this.usedKey === 'stored' && this.hashKey) {
      this.setAside = this.env.keys.get()
      this.env.keys.clear()
      this.link.connect()
      return
    }
    // Both refused (remote switched off?): keep the stored key for later.
    if (this.setAside) {
      this.env.keys.set(this.setAside)
      this.setAside = null
    }
    this.set({ phase: 'pair', reason, checkingCode: false, retryInMs: null })
  }

  private down(reason: string | null, retryInMs: number): void {
    this.latest.clear()
    const phase: Phase = this.everOnline ? 'offline' : 'connecting'
    this.set({ phase, reason, retryInMs, checkingCode: false, attempts: this.view.attempts + 1 })
  }

  private reloadPage(): void {
    const reloaded = this.env.reload ? this.env.reload() : false
    if (!reloaded) this.set({ phase: 'reload', reason: 'This page is out of date. Reload it.' })
  }

  private inputFailed(error: string): void {
    const now = this.now()
    if (now - this.lastInputToast < INPUT_TOAST_GAP_MS) return
    this.lastInputToast = now
    this.toast(error)
  }

  private applyPreviews(): void {
    this.link.setPreviews(this.visible ? this.wantPreviews : [])
  }

  private set(patch: Partial<View>): void {
    if (this.disposed) return
    this.view = { ...this.view, ...patch }
    for (const listener of [...this.listeners]) listener(this.view)
  }
}
