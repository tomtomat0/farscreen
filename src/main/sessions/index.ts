/** Sessions with receivers: what is sent where, and the commands that change it. */
import { FarscreenError, errorMessage, sameSource } from '../../shared/model.ts'
import type { AppState, CaptureSource, MediaItem, PlaybackStatus, Receiver, Session, SourceSpec } from '../../shared/model.ts'
import type { CommandOrigin } from '../../shared/commands.ts'
import { Emitter } from '../core/emitter.ts'
import type { Logger, SessionManager, SessionManagerEvents } from '../core/types.ts'
import type { CreateSessionManager } from '../core/wiring.ts'
import { cancelled, deferred } from './async.ts'
import type { Deferred } from './async.ts'
import { LIVE_SETTINGS } from './plan.ts'
import { QueuePlayer } from './queue-player.ts'
import { DEFAULT_TIMEOUTS, ReceiverSession } from './session.ts'
import type { SessionHost, SessionTimeouts } from './session.ts'
import { SharedStreams } from './shared-streams.ts'

type Deps = Parameters<CreateSessionManager>[0]

interface Prompt {
  session: ReceiverSession
  kind: 'pin' | 'password'
  error: string | undefined
  answer: Deferred<string>
}

const SETTINGS_DEBOUNCE_MS = 250
/** "Previous" goes back to the start of the item first when more than this was played. */
const RESTART_AFTER_SEC = 5
const STORE_KEY = 'selectedSource'

/** Checks a source that came from a command (possibly sent by a phone) or from disk. */
export function validSource(source: unknown): SourceSpec | null {
  if (!source || typeof source !== 'object') return null
  const { kind, sourceId, displayId } = source as { kind?: unknown; sourceId?: unknown; displayId?: unknown }
  if (kind === 'audio' || kind === 'media') return { kind }
  if (kind !== 'display' && kind !== 'window') return null
  if (typeof sourceId !== 'string' || sourceId.length > 200) return null
  if (!sourceId.startsWith(kind === 'display' ? 'screen:' : 'window:')) return null
  if (kind === 'display' && typeof displayId === 'string' && /^[\w.:-]{1,64}$/.test(displayId)) return { kind, sourceId, displayId }
  return { kind, sourceId }
}

/**
 * Whether the listed sources still contain `source`. Display source ids are positions
 * ("screen:1:0"), so after a monitor is unplugged another one can take the same id: the display
 * id tells them apart when both are known.
 */
function stillListed(source: Extract<SourceSpec, { kind: 'display' | 'window' }>, sources: readonly CaptureSource[]): boolean {
  const listed = sources.find(s => s.sourceId === source.sourceId)
  if (!listed) return false
  return source.kind !== 'display' || !source.displayId || !listed.displayId || listed.displayId === source.displayId
}

/** A source that ends again right after each new capture is not retried forever. */
const RECAPTURE_WINDOW_MS = 60_000
const MAX_RECAPTURES = 3

export class Sessions extends Emitter<SessionManagerEvents> implements SessionManager {
  private readonly deps: Deps
  private readonly log: Logger
  private readonly host: SessionHost
  private readonly player: QueuePlayer
  private sessions = new Map<string, ReceiverSession>()
  /** Teardown in progress per receiver; a new session waits for it. */
  private leaving = new Map<string, Promise<void>>()
  private prompts: Prompt[] = []
  private selected: SourceSpec | null
  private ending = false
  private settingsTimer: ReturnType<typeof setTimeout> | null = null
  private checkingSources = new Set<string>()
  /** When sources that ended but were still listed were captured again, per source id. */
  private recaptures = new Map<string, number[]>()
  private offs: Array<() => void> = []
  private disposed = false

  constructor(deps: Deps, timeouts: Partial<SessionTimeouts> = {}) {
    super()
    this.deps = deps
    this.log = deps.log.child('sessions')
    this.selected = validSource(deps.store.getValue<unknown>(STORE_KEY, null))
    this.player = new QueuePlayer({
      media: deps.media,
      members: () => [...this.sessions.values()].filter(s => s.desired.kind === 'media'),
      start: () => this.startQueue(),
    })
    const { player } = this
    this.host = {
      log: this.log,
      engine: deps.engine,
      live: deps.live,
      streams: new SharedStreams(deps.live),
      media: deps.media,
      store: deps.store,
      get title() {
        return deps.app.deviceName()
      },
      timeouts: { ...DEFAULT_TIMEOUTS, ...timeouts },
      receiver: id => deps.registry.get(id),
      driver: r => deps.drivers.get(r.family),
      refreshPaired: id => deps.registry.refreshPaired(id),
      askSecret: (s, kind, error, signal) => this.askSecret(s, kind, error, signal),
      currentMedia: () => player.current,
      mediaPosition: () => player.position(),
      mediaProgress: () => {
        player.progress()
        this.changed()
      },
      changed: () => this.changed(),
      notice: (level, text, receiverId) => void deps.notices.add(level, text, receiverId),
      sourceEnded: s => void this.sourceEnded(s.desired),
      removed: s => this.removed(s),
    }
    deps.state.provide('selectedSource', () => this.selectedSource)
    deps.state.provide('sessions', () => this.list())
    deps.state.provide('authPrompt', () => this.authPrompt)
    deps.state.provide('queue', () => {
      const { items, currentId, repeat, shuffle, subtitleId } = deps.media
      return { items: [...items], currentId, repeat, shuffle, subtitleId, playback: this.playback }
    })
    this.offs.push(
      deps.store.on('settings', (_s, changed) => {
        if (!changed.some(k => LIVE_SETTINGS.includes(k))) return
        if (this.settingsTimer) clearTimeout(this.settingsTimer)
        this.settingsTimer = setTimeout(() => {
          for (const s of this.sessions.values()) s.refresh()
        }, SETTINGS_DEBOUNCE_MS)
        this.settingsTimer.unref()
      }),
      deps.registry.on('online', r => this.sessions.get(r.id)?.retryNow()),
      deps.registry.on('change', receivers => {
        const known = new Set(receivers.map(r => r.id))
        for (const s of [...this.sessions.values()]) if (s.failed && !known.has(s.receiverId)) void s.close()
      }),
      deps.media.on('change', () => this.onLibraryChange()),
      deps.sources.on('change', () => this.ensureSelection()),
    )
    this.registerCommands()
  }

  // ---- state --------------------------------------------------------------------------------------

  list(): Session[] {
    return [...this.sessions.values()].map(s => s.view())
  }

  get selectedSource(): SourceSpec | null {
    return this.selected
  }

  get playback(): PlaybackStatus {
    return this.player.status()
  }

  get authPrompt(): AppState['authPrompt'] {
    const p = this.prompts[0]
    return p ? { receiverId: p.session.receiverId, kind: p.kind, ...(p.error ? { error: p.error } : {}) } : null
  }

  private changed(): void {
    // A failed session holds nothing open, so its receiver may age out of the list.
    for (const s of this.sessions.values()) this.deps.registry.setInUse(s.receiverId, !s.failed)
    this.deps.state.invalidate()
    this.emit('change')
  }

  private select(source: SourceSpec): void {
    if (sameSource(this.selected, source)) return
    this.selected = source
    // Window ids mean nothing after a restart.
    if (source.kind !== 'window') this.deps.store.setValue(STORE_KEY, source)
    this.changed()
  }

  private defaultDisplay(): SourceSpec | null {
    const displays = this.deps.sources.list().filter(s => s.kind === 'display')
    const d = displays.find(s => s.primary) ?? displays[0]
    return d ? { kind: 'display', sourceId: d.sourceId, ...(d.displayId ? { displayId: d.displayId } : {}) } : null
  }

  /** Something sensible is always selected; a display that was unplugged is replaced. */
  private ensureSelection(): void {
    const { selected } = this
    const sources = this.deps.sources.list()
    if (sources.length === 0) return
    const stale = selected?.kind === 'display' && !stillListed(selected, sources)
    if (selected && !stale) return
    if (selected && [...this.sessions.values()].some(s => sameSource(s.desired, selected))) return
    const fallback = this.defaultDisplay()
    if (fallback) this.select(fallback)
  }

  // ---- sessions -----------------------------------------------------------------------------------

  private session(receiverId: string): ReceiverSession {
    const s = this.sessions.get(receiverId)
    if (!s) throw new FarscreenError('invalid', 'Nothing is being sent to this receiver.')
    return s
  }

  private removed(session: ReceiverSession): void {
    const { receiverId } = session
    if (this.sessions.get(receiverId) === session) this.sessions.delete(receiverId)
    const done = session.close()
    this.leaving.set(receiverId, done)
    void done.finally(() => {
      if (this.leaving.get(receiverId) === done) this.leaving.delete(receiverId)
    })
    this.prompts = this.prompts.filter(p => p.session !== session)
    this.deps.registry.setInUse(receiverId, this.sessions.has(receiverId))
    if (session.desired.kind === 'media') this.player.left(session)
    this.changed()
  }

  private async connect(receiverId: string, wanted: SourceSpec | undefined, origin: CommandOrigin): Promise<void> {
    if (this.ending || this.disposed) throw new FarscreenError('cancelled', 'Farscreen is stopping.')
    const receiver = this.deps.registry.get(receiverId)
    if (!receiver) throw new FarscreenError('unreachable', 'This receiver is no longer available.')
    let source: SourceSpec
    if (wanted === undefined) {
      if (!this.selected && this.deps.sources.list().length === 0) await this.deps.sources.refresh().catch(() => [])
      this.ensureSelection()
      if (!this.selected) throw new FarscreenError('invalid', 'Choose what to send first.')
      source = this.selected
    } else {
      const valid = validSource(wanted)
      if (!valid) throw new FarscreenError('invalid', 'This cannot be sent.')
      source = valid
      if (!this.selected) this.select(source)
    }
    if (source.kind === 'media' && !this.player.current) {
      const first = this.currentItem()
      if (!first) throw new FarscreenError('invalid', 'Add a file to the queue first.')
      this.player.set(first)
    }
    let session = this.sessions.get(receiverId)
    if (session && !session.failed && sameSource(session.desired, source)) {
      // Asked twice: report the outcome of what is already under way.
      await this.settled(session, session.outcome, origin)
      return
    }
    if (!session) {
      session = new ReceiverSession(this.host, receiverId, source, this.leaving.get(receiverId))
      this.sessions.set(receiverId, session)
    }
    this.deps.registry.setInUse(receiverId, true)
    const work = session.show(source)
    this.changed()
    await this.settled(session, work, origin)
  }

  /** Waits for `work`, but not for a person typing a password. */
  private async settled(session: ReceiverSession, work: Promise<void>, origin: CommandOrigin): Promise<void> {
    const prompt = await Promise.race([work.then(() => null), session.prompted.promise])
    if (prompt && origin === 'remote') {
      const what = prompt === 'pin' ? 'the code shown on its screen' : 'its password'
      const name = this.deps.registry.get(session.receiverId)?.name ?? 'This receiver'
      throw new FarscreenError('auth-required', `${name} asks for ${what}. Enter it on the computer.`)
    }
  }

  /** Runs the same wish on several receivers; fails only when it worked nowhere. */
  private async all(work: Array<Promise<void>>): Promise<void> {
    const results = await Promise.allSettled(work)
    const failed = results.filter(r => r.status === 'rejected')
    if (failed.length > 0 && failed.length === results.length) throw failed[0].reason
  }

  private async selectSource(requested: SourceSpec): Promise<void> {
    const source = validSource(requested)
    if (!source) throw new FarscreenError('invalid', 'This cannot be sent.')
    this.select(source)
    const targets = this.reachable()
    if (source.kind === 'media') {
      // Browsing to an empty queue must not interrupt what is on screen.
      if (!this.player.current) {
        const first = this.currentItem()
        if (!first) return
        if (targets.length > 0) this.player.set(first)
      }
    } else this.player.setStart(this.player.position()) // coming back to the queue continues there
    await this.all(targets.filter(s => !sameSource(s.desired, source) || s.failed).map(s => s.show(source)))
  }

  /** Sessions a new source can be applied to (not those that never got a connection). */
  private reachable(): ReceiverSession[] {
    return [...this.sessions.values()].filter(s => !s.failed || s.connected)
  }

  private async sourceEnded(source: SourceSpec): Promise<void> {
    if (source.kind !== 'display' && source.kind !== 'window') return
    const { sourceId } = source
    // Every session that shows it reports the same event.
    if (this.checkingSources.has(sourceId)) return
    this.checkingSources.add(sourceId)
    try {
      const sources = await this.deps.sources.refresh().catch(() => this.deps.sources.list())
      const affected = [...this.sessions.values()].filter(s => sameSource(s.desired, source))
      const now = Date.now()
      const recent = (this.recaptures.get(sourceId) ?? []).filter(t => now - t < RECAPTURE_WINDOW_MS)
      const listed = stillListed(source, sources)
      if (listed && recent.length < MAX_RECAPTURES) {
        // Still there (a display changed its mode, a window was moved to another desktop…).
        this.recaptures.set(sourceId, [...recent, now])
        for (const s of affected) s.recapture()
        return
      }
      this.recaptures.delete(sourceId)
      if (affected.length > 0) {
        this.deps.notices.add('info', !listed
          ? source.kind === 'window'
            ? 'The window you were sending was closed.'
            : 'The screen you were sending was disconnected.'
          : `The ${source.kind === 'window' ? 'window' : 'screen'} you were sending keeps stopping, so Farscreen stopped sending it.`)
      }
      for (const s of affected) void s.close()
      if (sameSource(this.selected, source)) {
        this.selected = null
        this.ensureSelection()
        this.changed()
      }
    } finally {
      this.checkingSources.delete(sourceId)
    }
  }

  async stopAll(reason?: string): Promise<void> {
    if (this.sessions.size > 0) this.log.info(`stopping everything${reason ? `: ${reason}` : ''}`)
    this.ending = true
    try {
      await Promise.all([...[...this.sessions.values()].map(s => s.close()), ...this.leaving.values()])
    } finally {
      this.ending = false
    }
  }

  async dispose(): Promise<void> {
    if (this.disposed) return
    this.disposed = true
    if (this.settingsTimer) clearTimeout(this.settingsTimer)
    for (const off of this.offs.splice(0)) off()
    await this.stopAll('shutting down')
    this.removeAllListeners()
  }

  // ---- passwords and codes ------------------------------------------------------------------------

  private askSecret(session: ReceiverSession, kind: 'pin' | 'password', error: string | undefined, signal: AbortSignal): Promise<string> {
    const answer = deferred<string>()
    const prompt: Prompt = { session, kind, error, answer }
    this.prompts.push(prompt)
    this.changed()
    const onAbort = (): void => {
      this.prompts = this.prompts.filter(p => p !== prompt)
      answer.reject(cancelled())
      this.changed()
    }
    if (signal.aborted) onAbort()
    else signal.addEventListener('abort', onAbort, { once: true })
    return answer.promise.finally(() => signal.removeEventListener('abort', onAbort))
  }

  private takePrompt(receiverId: string): Prompt {
    const prompt = this.prompts.find(p => p.session.receiverId === receiverId)
    if (!prompt) throw new FarscreenError('invalid', 'This receiver is not waiting for a code.')
    this.prompts = this.prompts.filter(p => p !== prompt)
    return prompt
  }

  private async submitAuth(receiverId: string, secret: string): Promise<void> {
    if (typeof secret !== 'string' || secret.trim() === '') throw new FarscreenError('invalid', 'Enter the code or password.')
    const { session, answer } = this.takePrompt(receiverId)
    const again = (session.prompted = deferred())
    answer.resolve(secret)
    this.changed()
    const prompt = await Promise.race([session.outcome.then(() => null), again.promise])
    if (prompt) {
      const error = this.prompts.find(p => p.session === session)?.error
      throw new FarscreenError('auth-failed', error ?? 'That was not accepted. Try again.')
    }
  }

  // ---- media queue --------------------------------------------------------------------------------

  private currentItem(): MediaItem | undefined {
    const { media } = this.deps
    return (media.currentId ? media.get(media.currentId) : undefined) ?? media.items[0]
  }

  private members(): ReceiverSession[] {
    return this.reachable().filter(s => s.desired.kind === 'media')
  }

  /** Lets every receiver that plays the queue take up the current item. */
  private startQueue(): void {
    for (const s of this.members()) s.show({ kind: 'media' }).catch(() => undefined)
    this.changed()
  }

  private async play(item: MediaItem): Promise<void> {
    this.player.set(item)
    this.select({ kind: 'media' })
    const targets = this.reachable()
    this.changed()
    if (targets.length === 0) throw new FarscreenError('invalid', 'Choose a receiver to play on.')
    await this.all(targets.map(s => s.show({ kind: 'media' })))
  }

  private async playCommand(itemId: string | undefined): Promise<void> {
    const item = itemId === undefined ? this.currentItem() : this.deps.media.get(itemId)
    if (!item) throw new FarscreenError('invalid', itemId === undefined ? 'The queue is empty.' : 'This file is no longer in the queue.')
    const { state } = this.playback
    const loaded = this.player.current?.item.id === item.id && this.members().length > 0
    if (itemId === undefined && loaded && (state === 'paused' || state === 'playing' || state === 'buffering' || state === 'loading')) {
      // Plain "play" continues what is loaded instead of starting over.
      this.select({ kind: 'media' })
      if (state === 'paused') await this.pauseQueue(false)
      return
    }
    await this.play(item)
  }

  private async pauseQueue(paused: boolean): Promise<void> {
    if (!this.player.current) throw new FarscreenError('invalid', 'Nothing is playing.')
    this.player.setPaused(paused)
    await this.all(this.members().map(s => s.syncMediaPause()))
    this.changed()
  }

  private async stopQueue(): Promise<void> {
    if (!this.player.current) return
    this.player.set(null)
    this.changed()
    await this.all(this.members().map(s => s.show({ kind: 'media' })))
  }

  private async seek(positionSec: number): Promise<void> {
    const { current } = this.player
    if (!current) throw new FarscreenError('invalid', 'Nothing is playing.')
    if (!Number.isFinite(positionSec)) throw new FarscreenError('invalid', 'Invalid position.')
    const duration = this.playback.durationSec ?? Infinity
    const target = Math.min(Math.max(0, positionSec), Math.max(0, duration - 0.5))
    this.player.setStart(target)
    await this.all(this.members().map(s => s.seekMedia(target)))
  }

  private async skip(direction: 'next' | 'previous'): Promise<void> {
    if (direction === 'previous' && this.player.current && this.player.position() > RESTART_AFTER_SEC) {
      await this.seek(0)
      return
    }
    const { media } = this.deps
    const item = direction === 'next' ? media.nextItem(true) : media.previousItem()
    if (!item) throw new FarscreenError('invalid', direction === 'next' ? 'This is the last file in the queue.' : 'This is the first file in the queue.')
    await this.play(item)
  }

  private onLibraryChange(): void {
    const { current } = this.player
    if (current && !this.deps.media.get(current.item.id)) {
      this.stopQueue().catch(err => this.log.debug(`stopping a removed file: ${errorMessage(err)}`))
    }
    this.changed()
  }

  // ---- commands -----------------------------------------------------------------------------------

  private registerCommands(): void {
    const { bus, media } = this.deps
    bus.register('source.select', c => this.selectSource(c.source))
    bus.register('receiver.connect', (c, origin) => this.connect(c.receiverId, c.source, origin))
    bus.register('receiver.disconnect', async c => {
      const s = this.sessions.get(c.receiverId)
      if (s) await s.close()
    })
    bus.register('receiver.setVolume', async c => {
      if (!Number.isFinite(c.level)) throw new FarscreenError('invalid', 'Invalid volume.')
      await this.volumeSession(c.receiverId).setVolume(c.level)
    })
    bus.register('receiver.setMuted', c => this.volumeSession(c.receiverId).setMuted(c.muted === true))
    bus.register('receiver.submitAuth', c => this.submitAuth(c.receiverId, c.secret))
    bus.register('receiver.cancelAuth', c => {
      this.takePrompt(c.receiverId).answer.reject(cancelled())
      this.changed()
    })
    bus.register('session.pause', c => this.session(c.receiverId).setPaused(true))
    bus.register('session.resume', c => this.session(c.receiverId).setPaused(false))
    bus.register('sessions.stopAll', () => this.stopAll('requested'))
    bus.register('media.play', c => this.playCommand(c.itemId))
    bus.register('media.pause', () => this.pauseQueue(true))
    bus.register('media.resume', () => this.playCommand(undefined))
    bus.register('media.stop', () => this.stopQueue())
    bus.register('media.seek', c => this.seek(c.positionSec))
    bus.register('media.next', () => this.skip('next'))
    bus.register('media.previous', () => this.skip('previous'))
    bus.register('media.setSubtitle', async c => {
      media.setSubtitle(c.subtitleId)
      await this.all(this.members().map(s => s.applySubtitle(c.subtitleId)))
      this.changed()
    })
  }

  private volumeSession(receiverId: string): ReceiverSession {
    const receiver: Receiver | undefined = this.deps.registry.get(receiverId)
    const session = this.session(receiverId)
    if (receiver && !receiver.capabilities.volume) {
      throw new FarscreenError('unsupported', `The volume of ${receiver.name} cannot be changed from here.`)
    }
    return session
  }
}

export const createSessionManager: CreateSessionManager = deps => new Sessions(deps)
