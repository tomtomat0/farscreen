/**
 * One receiver in use. Work on a receiver runs strictly one step after another (`tail`); every
 * change of mind bumps `revision` and aborts the step in progress, whose late results are thrown
 * away. Users of this class state what they want (`show`) and the session works towards it.
 */
import type { RtcSignal } from '../../shared/engine.ts'
import { FarscreenError, errorCode, errorMessage } from '../../shared/model.ts'
import type {
  LatencyClass, MediaItem, PlaybackStatus, Receiver, Session, SessionState, SessionStats, SourceSpec, TransportKind,
} from '../../shared/model.ts'
import { randomId } from '../core/ids.ts'
import { DEFAULT_TIMEOUTS as ENGINE_TIMEOUTS } from '../engine/client.ts'
import { LIVE_STREAM_DEFAULTS } from '../streams/index.ts'
import type {
  EngineClient, LiveStreamService, Logger, MediaLibrary, PcmSink, PipelineHandle, PreparedMedia, ReceiverConnection,
  ReceiverDriver, RtcChannel, Store, StoredCredential,
} from '../core/types.ts'
import { cancelled, deferred, guard } from './async.ts'
import { openMirror } from './mirror.ts'
import { planLive, sameShape } from './plan.ts'
import type { LivePlan, PlanSource } from './plan.ts'
import type { Lease, SharedStreams, StreamHolder } from './shared-streams.ts'

export interface SessionTimeouts {
  connectMs: number
  /** One request to a receiver (load, play, volume…). */
  requestMs: number
  /** Preparing a file (probing, publishing, starting a conversion). */
  prepareMs: number
  /** Waiting for the capture engine to be ready (it may be starting or restarting). */
  engineReadyMs: number
  /**
   * Starting a capture (engine.start) or a live stream (engine.start plus the first data). Longer
   * than the engine's and the streams' own limits, so their more specific errors reach the user.
   */
  captureStartMs: number
  rtcConnectMs: number
  rtcDisconnectedMs: number
  closeMs: number
  /** Nobody fetched the stream after this long: tell the user about firewalls. */
  fetchMs: number
  /** A connection that survives this long after a reconnect counts as healthy again. */
  healthyMs: number
  backoffMs: number[]
}

export const DEFAULT_TIMEOUTS: SessionTimeouts = {
  connectMs: 20000,
  requestMs: 15000,
  prepareMs: 30000,
  engineReadyMs: ENGINE_TIMEOUTS.bootMs + 5000,
  captureStartMs: ENGINE_TIMEOUTS.startMs + LIVE_STREAM_DEFAULTS.initTimeoutMs + 5000,
  rtcConnectMs: 20000,
  rtcDisconnectedMs: 8000,
  closeMs: 5000,
  fetchMs: 15000,
  healthyMs: 30000,
  backoffMs: [500, 2000, 4000, 8000, 15000, 15000],
}

/** The queue item all media sessions are supposed to play. */
export interface CurrentMedia {
  item: MediaItem
  /** Changes with every (re)start of an item, so each start is acted upon exactly once. */
  serial: number
  paused: boolean
}

/** What a session needs from its manager. */
export interface SessionHost {
  readonly log: Logger
  readonly engine: EngineClient
  readonly live: LiveStreamService
  readonly streams: SharedStreams
  readonly media: MediaLibrary
  readonly store: Store
  readonly title: string
  readonly timeouts: SessionTimeouts
  receiver(id: string): Receiver | undefined
  driver(receiver: Receiver): ReceiverDriver
  refreshPaired(id: string): void
  /** Asks the user for a code or password; rejects when they decline or `signal` aborts. */
  askSecret(session: ReceiverSession, kind: 'pin' | 'password', error: string | undefined, signal: AbortSignal): Promise<string>
  currentMedia(): CurrentMedia | null
  /** Where a receiver that joins (or lost) the current item should start. */
  mediaPosition(): number
  /** A receiver finished, failed or was stopped. */
  mediaProgress(session: ReceiverSession): void
  changed(): void
  notice(level: 'info' | 'warning' | 'error', text: string, receiverId: string): void
  /** The captured window or screen is gone. */
  sourceEnded(session: ReceiverSession): void
  /** The session is over (closed here or by the receiver). */
  removed(session: ReceiverSession): void
}

/** Progress of one queue item on this receiver. */
export interface MediaProgress {
  serial: number
  item: MediaItem
  status: PlaybackStatus
  outcome: 'running' | 'finished' | 'failed' | 'stopped'
  /** Added to positions the receiver reports (converted streams start at zero). */
  offsetSec: number
  /** The engine plays an ffmpeg conversion, which cannot seek: a seek prepares the file again. */
  seekByReload?: boolean
  /**
   * Final states are believed only after the receiver showed signs of playing this item: right
   * after a load many still report the end of the previous one.
   */
  armed: boolean
  loadedAt: number
  /** Withdraws the URLs published for this playback. */
  release?: () => void
}

type Delivery = { offs: Array<() => void>; media: MediaProgress | null; frozen?: boolean } & (
  | { kind: 'webrtc'; plan: LivePlan; pipeline: PipelineHandle; channel: RtcChannel }
  | { kind: 'pcm'; plan: LivePlan; pipeline: PipelineHandle; sink: PcmSink }
  | { kind: 'stream'; plan: LivePlan; lease: Lease; played: boolean; pausedByReceiver: boolean }
  | { kind: 'url'; prepared: Extract<PreparedMedia, { mode: 'url' }>; media: MediaProgress }
)

/** Outcome of a step that was overtaken by a newer wish. */
const SUPERSEDED = Symbol('superseded')
/** Errors that may go away by themselves. */
const TRANSIENT = new Set(['unreachable', 'closed', 'busy', 'internal', 'rejected'])
/** With a file, other errors say something about the file and repeating does not help. */
const TRANSIENT_MEDIA = new Set(['unreachable', 'closed', 'busy'])

export class ReceiverSession implements StreamHolder {
  readonly id = randomId(9)
  readonly receiverId: string
  readonly startedAt = Date.now()
  desired: SourceSpec
  media: MediaProgress | null = null
  /** Resolves when the user has to be asked for a secret. */
  prompted = deferred<'pin' | 'password'>()

  private readonly host: SessionHost
  private readonly log: Logger
  private state: SessionState = 'connecting'
  private transport: TransportKind | null = null
  private latency: LatencyClass | null = null
  private error: string | undefined
  private code: string | undefined
  private stats: SessionStats | undefined
  private volume: number | null = null
  private muted = false
  private paused = false

  private conn: ReceiverConnection | null = null
  private connOffs: Array<() => void> = []
  /** Aborts when the connection goes away, so that nobody waits for answers over a dead one. */
  private wire = new AbortController()
  private delivery: Delivery | null = null
  private closing: Promise<void> | null = null
  private opening: Promise<unknown> = Promise.resolve()
  private readonly life = new AbortController()
  private step = new AbortController()
  private revision = 0
  private tail: Promise<unknown> = Promise.resolve()
  private latest: Promise<void> = Promise.resolve()
  private busy = false
  private everActive = false
  private attempts = 0
  private retryTimer: ReturnType<typeof setTimeout> | null = null
  private healthyTimer: ReturnType<typeof setTimeout> | null = null
  private fetchTimer: ReturnType<typeof setTimeout> | null = null
  private rtcTimer: ReturnType<typeof setTimeout> | null = null
  private forceReload = false
  /** Position to continue at, overriding the host's (seek in a converted stream, reconnect). */
  private resumeAt: { serial: number; sec: number } | null = null
  private wantedVolume: number | null = null
  private volumeRun: Promise<void> | null = null

  /** `after`: teardown of an earlier session with the same receiver. */
  constructor(host: SessionHost, receiverId: string, source: SourceSpec, after?: Promise<void>) {
    if (after) this.tail = after.catch(() => undefined)
    this.host = host
    this.receiverId = receiverId
    this.desired = source
    this.log = host.log.child(receiverId)
  }

  get closed(): boolean {
    return this.life.signal.aborted
  }

  get failed(): boolean {
    return this.state === 'error'
  }

  get connected(): boolean {
    return this.conn !== null
  }

  private get name(): string {
    return this.host.receiver(this.receiverId)?.name ?? 'The receiver'
  }

  view(): Session {
    const { state, error, code, stats } = this
    const d = this.delivery
    // Live deliveries: whether sound goes along (a mirroring receiver may take the picture only).
    const withSound = d && d.kind !== 'url' ? ('withSound' in d && typeof d.withSound === 'boolean' ? d.withSound : d.plan.audio !== null) : undefined
    return {
      id: this.id, receiverId: this.receiverId, source: this.desired, state, transport: this.transport, latency: this.latency,
      startedAt: this.startedAt, volume: this.volume, muted: this.muted, ...(withSound === undefined ? {} : { withSound }),
      ...(error ? { error } : {}), ...(code ? { errorCode: code } : {}), ...(stats ? { stats } : {}),
    }
  }

  private set(state: SessionState, err?: unknown): void {
    this.state = state
    this.error = err === undefined ? undefined : errorMessage(err)
    this.code = err === undefined ? undefined : errorCode(err)
    this.host.changed()
  }

  // ---- wishes -------------------------------------------------------------------------------------

  /** Show `source` (connecting first if needed). Settles when it is on screen or failed for good. */
  show(source: SourceSpec): Promise<void> {
    if (source !== this.desired) this.paused = false
    this.desired = source
    this.attempts = 0
    this.prompted = deferred()
    return this.apply()
  }

  /** Outcome of the work in progress (or of the last one). */
  get outcome(): Promise<void> {
    return this.latest
  }

  /** Re-evaluate the current wish, e.g. after a settings change. */
  apply(): Promise<void> {
    if (this.closed) return Promise.reject(cancelled())
    const revision = ++this.revision
    this.clearRetry()
    this.step.abort(cancelled())
    const step = (this.step = new AbortController())
    if (!this.conn) this.set(this.everActive ? 'reconnecting' : 'connecting')
    const run = this.tail.then(() => (revision === this.revision ? this.work(revision, step.signal) : SUPERSEDED))
    this.tail = run.catch(() => undefined)
    // Waiting for the newest wish must happen outside of the chain, which would wait for itself.
    const outcome = run.then(r => (r === SUPERSEDED ? this.latest : undefined))
    outcome.catch(() => undefined)
    this.latest = outcome
    return outcome
  }

  /** Plan for the current live source, or null when it does not apply (yet). */
  wantedKey(): string | null {
    const { capabilities } = this.host.engine
    const receiver = this.host.receiver(this.receiverId)
    if (this.closed || !capabilities || !receiver || this.desired.kind === 'media') return null
    try {
      return this.plan(this.desired, receiver).key
    } catch {
      return null
    }
  }

  /** Settings changed: adapt a running live picture. */
  refresh(): void {
    const d = this.delivery
    if (this.closed || this.state === 'error' || !d || d.kind === 'url') return
    if (d.media && d.media.outcome !== 'running') return
    if (this.desired.kind === 'media' || this.wantedKey() !== d.plan.key) this.apply().catch(() => undefined)
  }

  private plan(source: PlanSource, receiver: Receiver): LivePlan {
    const { capabilities } = this.host.engine
    if (!capabilities) throw new FarscreenError('internal', 'The capture engine is not ready.')
    return planLive({
      source, receiver, driver: this.host.driver(receiver), settings: this.host.store.settings, capabilities,
      pickFormat: (f, c) => this.host.live.pickFormat(f, c),
    })
  }

  // ---- one step -----------------------------------------------------------------------------------

  private async work(revision: number, signal: AbortSignal): Promise<void | typeof SUPERSEDED> {
    this.busy = true
    try {
      if (this.closed) throw cancelled()
      const receiver = this.host.receiver(this.receiverId)
      if (!receiver) throw new FarscreenError('unreachable', 'The receiver is no longer available.')
      if (!this.conn) await this.open(receiver)
      if (revision !== this.revision) return SUPERSEDED
      if (this.desired.kind === 'media') await this.deliverMedia(receiver, signal)
      else await this.deliverLive(receiver, this.desired, signal)
      signal.throwIfAborted()
      this.everActive = true
      if (this.attempts > 0) {
        this.healthyTimer = setTimeout(() => { this.attempts = 0 }, this.host.timeouts.healthyMs)
        this.healthyTimer.unref()
      }
      await this.syncPause().catch(err => this.log.debug('cannot pause after loading', err))
      signal.throwIfAborted()
      this.showState()
    } catch (err) {
      if (this.closed) throw cancelled()
      if (revision !== this.revision) return SUPERSEDED
      // A step aborted by an event (connection lost…) carries the reason in its signal.
      const cause: unknown = signal.aborted ? signal.reason : err
      if (errorCode(cause) === 'source-gone' && (this.desired.kind === 'display' || this.desired.kind === 'window')) {
        // The window or screen vanished while its capture started: the manager captures it again
        // when it is still listed, or ends the sessions that show it.
        this.log.info(`the source ended while starting: ${errorMessage(cause)}`)
        this.host.sourceEnded(this)
        throw cause
      }
      this.handleFailure(cause)
      throw cause
    } finally {
      this.busy = false
    }
  }

  private showState(): void {
    if (this.state === 'error' && this.media?.outcome === 'failed') return
    const pausedMedia = this.delivery?.media && this.media?.status.state === 'paused'
    this.set(this.paused || pausedMedia ? 'paused' : 'active')
  }

  // ---- connection and authentication --------------------------------------------------------------

  private async open(receiver: Receiver): Promise<void> {
    const { host } = this
    if (receiver.auth === 'unsupported') {
      throw new FarscreenError('unsupported', receiver.note ?? `${receiver.name} only accepts devices of its own manufacturer.`)
    }
    const driver = host.driver(receiver)
    let credential = host.store.getCredential(receiver.id)
    let unsaved = false
    for (;;) {
      try {
        const pending = driver.connect(receiver, credential)
        this.opening = pending.then(() => undefined, () => undefined)
        const conn = await guard(pending, {
          signal: this.life.signal, ms: host.timeouts.connectMs,
          timeout: () => new FarscreenError('unreachable', `${receiver.name} did not answer.`),
          discard: c => void c.close().catch(() => undefined),
        })
        if (this.closed) {
          void conn.close().catch(() => undefined)
          throw cancelled()
        }
        if (unsaved) this.saveCredential(credential)
        this.adopt(conn)
        return
      } catch (err) {
        const code = errorCode(err)
        if (this.closed || (code !== 'auth-required' && code !== 'auth-failed')) throw err
        credential = await this.authenticate(receiver, driver, credential, code === 'auth-failed' ? errorMessage(err) : undefined)
        unsaved = true
      }
    }
  }

  private saveCredential(credential: StoredCredential | null): void {
    this.host.store.setCredential(this.receiverId, credential)
    this.host.refreshPaired(this.receiverId)
  }

  private async authenticate(
    receiver: Receiver, driver: ReceiverDriver, credential: StoredCredential | null, problem: string | undefined,
  ): Promise<StoredCredential> {
    const { host } = this
    const { signal } = this.life
    const ask = (kind: 'pin' | 'password'): Promise<string> => {
      this.code = 'auth-required'
      this.prompted.resolve(kind)
      host.changed()
      return host.askSecret(this, kind, problem, signal)
    }
    if (receiver.auth !== 'pin' || !driver.beginPairing) {
      const password = await ask('password')
      this.code = undefined
      return { ...credential, password }
    }
    for (;;) {
      // Every attempt needs a fresh flow: receivers show a new code after a wrong one.
      const flow = await guard(driver.beginPairing(receiver), {
        signal, ms: host.timeouts.connectMs,
        timeout: () => new FarscreenError('unreachable', `${receiver.name} did not show a code.`),
        discard: f => f.cancel(),
      })
      try {
        const pin = (await ask('pin')).trim()
        const paired = await guard(flow.submit(pin), {
          signal, ms: host.timeouts.connectMs,
          timeout: () => new FarscreenError('unreachable', `${receiver.name} did not answer.`),
        })
        this.code = undefined
        const merged = { ...credential, ...paired }
        // Pairing is valid from now on, even if the connection that follows fails.
        this.saveCredential(merged)
        return merged
      } catch (err) {
        flow.cancel()
        if (errorCode(err) !== 'auth-failed') throw err
        problem = errorMessage(err)
      }
    }
  }

  private adopt(conn: ReceiverConnection): void {
    this.conn = conn
    this.wire = new AbortController()
    this.connOffs = [
      conn.on('closed', info => {
        if (this.conn !== conn) return
        this.log.info(`connection closed ${info.byReceiver ? 'by the receiver' : ''}: ${info.reason}`)
        this.dropConnection(false)
        if (info.byReceiver && this.everActive) {
          this.host.notice('info', `${this.name} ended the session.`, this.receiverId)
          void this.close()
          return
        }
        this.interrupt(new FarscreenError('closed', info.byReceiver
          ? `${this.name} closed the connection.`
          : `The connection to ${this.name} was lost.`))
      }),
      conn.on('volume', (level, muted) => {
        this.volume = level
        this.muted = muted
        this.host.changed()
      }),
      conn.on('playback', status => this.onPlayback(status)),
    ]
  }

  private dropConnection(close: boolean): void {
    const { conn } = this
    this.conn = null
    for (const off of this.connOffs.splice(0)) off()
    this.wire.abort(new FarscreenError('closed', `The connection to ${this.name} was lost.`))
    this.releaseDelivery()
    if (conn && close) void conn.close().catch(() => undefined)
  }

  // ---- failures -----------------------------------------------------------------------------------

  /** Something broke outside of a step, or under the feet of the one in progress. */
  private interrupt(cause: FarscreenError): void {
    if (this.closed) return
    if (this.busy) this.step.abort(cause)
    else this.handleFailure(cause)
  }

  private handleFailure(err: unknown): void {
    if (this.closed) return
    const code = errorCode(err)
    if (code === 'cancelled') {
      // The user declined the password prompt.
      void this.close()
      return
    }
    this.log.warn(`failed (${code}): ${errorMessage(err)}`)
    const { backoffMs } = this.host.timeouts
    const transient = this.media?.outcome === 'running' ? TRANSIENT_MEDIA : TRANSIENT
    if (this.everActive && transient.has(code) && this.attempts < backoffMs.length) {
      this.rememberPosition()
      this.releaseDelivery()
      this.clearHealthy()
      const wait = backoffMs[this.attempts++]
      this.set('reconnecting', err)
      this.retryTimer = setTimeout(() => {
        this.retryTimer = null
        this.apply().catch(() => undefined)
      }, wait)
      this.retryTimer.unref()
      return
    }
    if (this.media && this.conn && this.media.outcome === 'running') {
      // Only this file is the problem; the receiver stays connected for the next one.
      this.failMedia(errorMessage(err), code)
      return
    }
    this.releaseDelivery()
    // Keep a healthy connection when only the chosen source does not work.
    if (code !== 'unsupported' && code !== 'invalid') this.dropConnection(true)
    this.transport = null
    const m = this.media
    if (m?.outcome === 'running') {
      // This receiver no longer plays the item: its last report must not speak for the queue.
      m.outcome = 'failed'
      m.status = { ...m.status, positionSec: currentPosition(m.status), state: 'error', error: errorMessage(err), at: Date.now() }
    }
    this.set('error', err)
    this.host.notice('error', `${this.name}: ${errorMessage(err)}`, this.receiverId)
    if (this.media) this.host.mediaProgress(this)
  }

  /** The receiver is back on the network: do not wait for the rest of the pause. */
  retryNow(): void {
    if (!this.retryTimer) return
    this.clearRetry()
    this.apply().catch(() => undefined)
  }

  private clearRetry(): void {
    if (this.retryTimer) clearTimeout(this.retryTimer)
    this.retryTimer = null
    this.clearHealthy()
  }

  private clearHealthy(): void {
    if (this.healthyTimer) clearTimeout(this.healthyTimer)
    this.healthyTimer = null
  }

  // ---- live delivery ------------------------------------------------------------------------------

  private request<T>(work: Promise<T>, signal: AbortSignal, discard?: (value: T) => void): Promise<T> {
    return guard(work, {
      signal, ms: this.host.timeouts.requestMs, discard,
      timeout: () => new FarscreenError('unreachable', `${this.name} did not answer in time.`),
    })
  }

  private async deliverLive(receiver: Receiver, source: PlanSource, signal: AbortSignal, media: MediaProgress | null = null): Promise<void> {
    await guard(this.host.engine.whenReady(), {
      signal, ms: this.host.timeouts.engineReadyMs,
      timeout: () => new FarscreenError('internal', 'The capture engine did not start.'),
    })
    const plan = this.plan(source, receiver)
    if (!media) this.media = null
    const d = this.delivery
    if (d && d.kind !== 'url') {
      if (d.plan.key === plan.key && !media && !d.media) {
        if (d.kind === 'stream' && this.forceReload) await this.loadStream(receiver, d, signal)
        return
      }
      if (await this.switchInPlace(receiver, d, plan, media, signal)) return
    }
    this.forceReload = false
    const conn = this.conn
    if (!conn) throw new FarscreenError('closed', `The connection to ${this.name} was lost.`)

    if (plan.format.transport === 'live-http' || plan.format.transport === 'hls') {
      const lease = await guard(this.host.streams.acquire(plan, this), {
        signal, ms: this.host.timeouts.captureStartMs, discard: l => l.release(),
        timeout: () => new FarscreenError('internal', 'The live stream could not be started.'),
      }).catch(err => { throw startError(err, plan) })
      const next: Extract<Delivery, { kind: 'stream' }> = {
        kind: 'stream', plan, lease, media, offs: [], played: false, pausedByReceiver: false,
      }
      // The engine's player waits on its first picture until startPlayer, once the receiver is there.
      this.watchStream(next)
      try {
        // Loading replaces whatever the receiver plays; only other kinds of sessions end first.
        if (this.delivery && (this.delivery.kind === 'webrtc' || this.delivery.kind === 'pcm')) this.releaseDelivery()
        await this.loadStream(receiver, next, signal)
      } catch (err) {
        this.dispose(next)
        throw err
      }
      this.replaceDelivery(next)
      if (media) this.startPlayer(next, media)
      this.transport = plan.format.transport
      this.latency = receiver.capabilities.liveLatency
      return
    }

    const before = this.delivery
    this.releaseDelivery()
    if (before?.kind === 'url' || before?.kind === 'stream') {
      await this.request(conn.stop(), signal).catch(err => {
        signal.throwIfAborted()
        this.log.debug('stop before a real-time session failed', err)
      })
    }
    if (plan.format.transport === 'webrtc') await this.openRtc(conn, plan, media, signal)
    else if (plan.format.transport === 'airplay-mirror') {
      const { name, host } = this
      let opened: Awaited<ReturnType<typeof openMirror>>
      try {
        opened = await openMirror(conn, plan, signal, {
          name, engine: host.engine, ...host.timeouts, startError: err => startError(err, plan), log: this.log,
        })
      } catch (err) {
        // A driver stops offering mirroring after a failed start: go on with its next format.
        signal.throwIfAborted()
        // The window or screen went away: apply() hands that to the manager.
        if (errorCode(err) === 'source-gone') throw err
        if (this.plan(source, receiver).format.transport === 'airplay-mirror') throw err
        this.log.info('screen mirroring did not start, using the next format', err)
        return this.deliverLive(receiver, source, signal, media)
      }
      const d: Delivery = { ...opened, media }
      d.offs.push(...this.watchPipeline(d))
      this.delivery = d
      if (media) this.startPlayer(d, media)
    } else await this.openPcm(conn, plan, plan.format, media, signal)
    this.transport = plan.format.transport
    const realtime = plan.format.transport === 'webrtc' || plan.format.transport === 'airplay-mirror'
    this.latency = realtime ? 'realtime' : receiver.capabilities.liveLatency
  }

  /** A re-captured file has to follow changes of quality and the like, too. */
  private settingsChanged(receiver: Receiver): boolean {
    const d = this.delivery
    if (!d || d.kind === 'url' || d.plan.input.kind !== 'player') return false
    const { url, hasVideo } = d.plan.input
    return this.plan({ kind: 'player', url, hasVideo }, receiver).key !== d.plan.key
  }

  private async switchInPlace(
    receiver: Receiver, d: Exclude<Delivery, { kind: 'url' }>, plan: LivePlan, media: MediaProgress | null, signal: AbortSignal,
  ): Promise<boolean> {
    if (!sameShape(d.plan, plan)) return false
    if (d.kind === 'stream') {
      // A stream for a file belongs to its receiver alone, others may be shared: never mix them.
      if (!d.media !== !media || !d.lease.retarget(plan)) return false
    } else {
      d.pipeline.update({ input: plan.input, video: plan.video, audio: plan.audio })
      if (d.kind === 'pcm') d.sink.flush()
    }
    d.plan = plan
    d.media?.release?.()
    d.media = media
    if (media) this.startPlayer(d, media)
    if (d.kind === 'stream' && this.forceReload) await this.loadStream(receiver, d, signal)
    return true
  }

  private async loadStream(receiver: Receiver, d: Extract<Delivery, { kind: 'stream' }>, signal: AbortSignal): Promise<void> {
    const conn = this.conn
    if (!conn) throw new FarscreenError('closed', `The connection to ${this.name} was lost.`)
    this.forceReload = false
    const { stream } = d.lease
    d.played = false
    let fetched = false
    // Only a request from this receiver proves that the firewall lets it in (another receiver of a
    // shared stream does not). Browser pages have no known address: any request counts for them.
    const expected = normalizeAddress(receiver.host)
    const off = stream.on('fetch', address => {
      if (expected && normalizeAddress(address) !== expected) return
      fetched = true
      off()
    })
    d.offs.push(off)
    await this.request(
      conn.load({
        url: stream.urlFor(receiver.host || null), mime: stream.mime, kind: stream.hasVideo ? 'video' : 'audio', live: true,
        title: d.media?.item.title ?? this.host.title, seekable: false,
      }),
      signal,
    )
    if (this.fetchTimer) clearTimeout(this.fetchTimer)
    this.fetchTimer = setTimeout(() => {
      if (fetched || this.closed || this.delivery !== d) return
      this.host.notice(
        'warning',
        `${this.name} has not started to fetch the stream. A firewall on this computer may be blocking Farscreen.`,
        this.receiverId,
      )
    }, this.host.timeouts.fetchMs)
    this.fetchTimer.unref()
  }

  private watchStream(d: Extract<Delivery, { kind: 'stream' }>): void {
    const { stream } = d.lease
    // Also true while the receiver is still loading it: dispose() ends these subscriptions.
    const mine = (): boolean => !this.closed
    d.offs.push(
      stream.on('ended', error => {
        if (mine()) this.captureEnded(error, d)
      }),
      stream.on('reload', address => {
        if (!mine()) return
        if (address === null) {
          // The format changed under way: the receiver needs to open the stream again.
          this.forceReload = true
          this.apply().catch(() => undefined)
        } else if (address === this.host.receiver(this.receiverId)?.host) {
          // Paused on its own, it stopped reading on purpose; resuming loads the stream again anyway.
          if (d.pausedByReceiver) return
          this.interrupt(new FarscreenError('closed', `${this.name} could not keep up with the stream.`))
        }
      }),
      stream.on('stats', s => this.onStats(s)),
      stream.on('player', s => {
        if (mine() && d.media && reportable(d.media, s.state)) this.onMediaStatus(d.media, shifted(d.media, s))
      }),
    )
  }

  private async openRtc(conn: ReceiverConnection, plan: LivePlan, media: MediaProgress | null, signal: AbortSignal): Promise<void> {
    if (!conn.openRtc) throw new FarscreenError('unsupported', `${this.name} cannot receive a real-time picture.`)
    // A fresh id per attempt keeps late signals of an older peer connection apart.
    const channel = await this.request(
      conn.openRtc({ sessionId: randomId(9), audio: plan.audio !== null, video: plan.video !== null }), signal, c => c.close(),
    )
    let pipeline: PipelineHandle | null = null
    const early: RtcSignal[] = []
    const offs = [
      channel.on('signal', s => {
        if (pipeline) pipeline.sendRtcSignal(s)
        else early.push(s)
      }),
    ]
    const connected = deferred()
    let onState: (state: string) => void = state => {
      if (state === 'connected') connected.resolve()
      else if (state === 'failed') connected.reject(new FarscreenError('unreachable', `${this.name} could not be reached for a direct connection.`))
    }
    offs.push(channel.on('state', s => onState(s)))
    try {
      pipeline = await guard(
        this.host.engine.start({ id: '', input: plan.input, video: plan.video, audio: plan.audio, output: { kind: 'webrtc' } }),
        {
          signal, ms: this.host.timeouts.captureStartMs, discard: p => p.stop(),
          timeout: () => new FarscreenError('internal', 'The capture did not start.'),
        },
      ).catch(err => { throw startError(err, plan) })
      const handle = pipeline
      // A file waits on its first picture until startPlayer, once the peer connection is up.
      const d: Extract<Delivery, { kind: 'webrtc' }> = { kind: 'webrtc', plan, pipeline: handle, channel, media, offs }
      offs.push(
        handle.on('rtcSignal', s => channel.send(s)),
        handle.on('rtcState', s => onState(s)),
        handle.on('stats', s => this.onStats(s)),
        ...this.watchPipeline(d),
      )
      for (const s of early) handle.sendRtcSignal(s)
      this.delivery = d
      await guard(connected.promise, {
        signal, ms: this.host.timeouts.rtcConnectMs,
        timeout: () => new FarscreenError('unreachable', `${this.name} did not open the direct connection. Check that both devices are on the same network.`),
      })
      onState = state => this.onRtcState(d, state)
      if (media) this.startPlayer(d, media)
    } catch (err) {
      if (this.delivery?.kind === 'webrtc' && this.delivery.channel === channel) this.delivery = null
      for (const off of offs.splice(0)) off()
      pipeline?.stop()
      channel.close()
      throw err
    }
  }

  private onRtcState(d: Delivery, state: string): void {
    if (this.delivery !== d || this.closed) return
    const { rtcDisconnectedMs } = this.host.timeouts
    const lost = (): void => this.interrupt(new FarscreenError('closed', `The connection to ${this.name} was lost.`))
    if (state === 'failed' || state === 'closed') lost()
    else if (state === 'disconnected' && !this.rtcTimer) {
      // Often heals by itself after a moment of bad Wi-Fi.
      this.set('reconnecting', new FarscreenError('closed', `The connection to ${this.name} is unstable.`))
      this.rtcTimer = setTimeout(() => {
        this.rtcTimer = null
        if (this.delivery === d) lost()
      }, rtcDisconnectedMs)
      this.rtcTimer.unref()
    } else if (state === 'connected') {
      this.clearRtcTimer()
      if (this.state === 'reconnecting' && !this.busy) this.showState()
    }
  }

  private clearRtcTimer(): void {
    if (this.rtcTimer) clearTimeout(this.rtcTimer)
    this.rtcTimer = null
  }

  private async openPcm(
    conn: ReceiverConnection, plan: LivePlan, format: Extract<LivePlan['format'], { transport: 'pcm' }>,
    media: MediaProgress | null, signal: AbortSignal,
  ): Promise<void> {
    if (!conn.openPcm) throw new FarscreenError('unsupported', `${this.name} cannot receive live sound.`)
    const { sampleRate, blockFrames } = format
    const sink = await this.request(conn.openPcm({ sampleRate, blockFrames }), signal, s => void s.close().catch(() => undefined))
    try {
      const pipeline = await guard(
        this.host.engine.start({ id: '', input: plan.input, video: null, audio: plan.audio, output: { kind: 'pcm', sampleRate, blockFrames } }),
        {
          signal, ms: this.host.timeouts.captureStartMs, discard: p => p.stop(),
          timeout: () => new FarscreenError('internal', 'The capture did not start.'),
        },
      ).catch(err => { throw startError(err, plan) })
      const d: Delivery = { kind: 'pcm', plan, pipeline, sink, media, offs: [] }
      d.offs.push(pipeline.on('pcm', (meta, data) => sink.write(data, meta)), ...this.watchPipeline(d))
      this.delivery = d
      if (media) this.startPlayer(d, media)
    } catch (err) {
      void sink.close().catch(() => undefined)
      throw err
    }
  }

  private watchPipeline(d: Extract<Delivery, { kind: 'webrtc' | 'pcm' }>): Array<() => void> {
    const { pipeline } = d
    return [
      pipeline.on('state', (state, error) => {
        if (this.delivery !== d || this.closed) return
        if (state === 'ended') this.captureEnded(undefined, d)
        else if (state === 'error') this.captureEnded(error || 'The capture stopped unexpectedly.', d)
      }),
      pipeline.on('player', s => {
        if (this.delivery === d && d.media && reportable(d.media, s.state)) this.onMediaStatus(d.media, shifted(d.media, s))
      }),
    ]
  }

  private captureEnded(error: string | undefined, d: Delivery): void {
    if (d.media) {
      this.onMediaStatus(d.media, { ...d.media.status, state: error ? 'error' : 'ended', error, at: Date.now() })
      return
    }
    if (error === undefined && (this.desired.kind === 'display' || this.desired.kind === 'window')) this.host.sourceEnded(this)
    else this.interrupt(new FarscreenError('internal', error ?? 'The capture stopped.'))
  }

  /** The source turned out to be still there (e.g. a display changed its mode): capture it again. */
  recapture(): void {
    if (this.closed) return
    // Never shown yet (it ended while starting): simply try again rather than fail.
    if (!this.everActive && !this.busy) {
      this.apply().catch(() => undefined)
      return
    }
    this.interrupt(new FarscreenError('internal', 'The capture was interrupted.'))
  }

  private onStats(s: SessionStats): void {
    this.stats = { ...this.stats, ...Object.fromEntries(Object.entries(s).filter(([, v]) => v !== undefined)) }
    this.host.changed()
  }

  // ---- media delivery -----------------------------------------------------------------------------

  private async deliverMedia(receiver: Receiver, signal: AbortSignal): Promise<void> {
    const current = this.host.currentMedia()
    const conn = this.conn
    if (!conn) throw new FarscreenError('closed', `The connection to ${this.name} was lost.`)
    if (!current) {
      const had = this.delivery
      this.media = null
      this.resumeAt = null
      this.releaseDelivery()
      this.transport = null
      if (had) await this.request(conn.stop(), signal)
      return
    }
    const { item, serial } = current
    if (this.resumeAt?.serial !== serial) this.resumeAt = null // belongs to an earlier item
    if (this.media?.serial === serial && this.resumeAt === null && !this.forceReload) {
      const { outcome } = this.media
      // Played to its end or stopped at the receiver: a reconnect must not start it again.
      if (outcome === 'finished' || outcome === 'stopped' || (outcome === 'running' && this.delivery?.media === this.media && !this.settingsChanged(receiver))) return
    }
    if (this.media?.serial === serial && this.delivery?.media === this.media && this.resumeAt === null) this.rememberPosition()

    const startSec = Math.max(0, this.resumeAt?.sec ?? this.host.mediaPosition())
    this.resumeAt = null
    const progress: MediaProgress = {
      serial, item, outcome: 'running', offsetSec: 0, armed: false, loadedAt: Infinity,
      status: { state: 'loading', positionSec: startSec, durationSec: item.durationSec ?? null, at: Date.now() },
    }
    this.media = progress
    this.host.changed()
    const prepared = await guard(this.host.media.prepare(item, receiver, this.host.driver(receiver), startSec), {
      signal, ms: this.host.timeouts.prepareMs,
      discard: p => { if (p.mode !== 'unsupported') p.dispose() },
      timeout: () => new FarscreenError('internal', `"${item.title}" could not be prepared in time.`),
    })
    if (prepared.mode === 'unsupported') throw new FarscreenError('unsupported', prepared.reason)
    if (prepared.mode === 'recapture') {
      // A conversion for the engine begins at startSec and counts from zero, like one for a receiver.
      progress.offsetSec = prepared.offsetSec ?? 0
      progress.seekByReload = prepared.offsetSec !== undefined
      let released = false
      progress.release = () => {
        if (!released) prepared.dispose()
        released = true
      }
      try {
        await this.deliverLive(receiver, { kind: 'player', url: prepared.playerUrl, hasVideo: prepared.hasVideo }, signal, progress)
      } catch (err) {
        progress.release()
        throw err
      }
      return
    }
    // Converted streams begin at startSec but count from zero.
    progress.offsetSec = prepared.converted && !prepared.request.seekable ? startSec : 0
    const next: Extract<Delivery, { kind: 'url' }> = { kind: 'url', prepared, media: progress, offs: [] }
    try {
      if (this.delivery && (this.delivery.kind === 'webrtc' || this.delivery.kind === 'pcm')) this.releaseDelivery()
      await this.request(conn.load(prepared.request), signal)
    } catch (err) {
      prepared.dispose()
      throw err
    }
    this.replaceDelivery(next)
    this.transport = 'media-url'
    this.latency = null
    progress.loadedAt = Date.now()
    if (item.kind === 'image') progress.status = { state: 'playing', positionSec: 0, durationSec: null, at: Date.now() }
  }

  /**
   * Starts the engine's hidden player for a re-captured file, once the receiver is attached. The
   * player opens paused on its first picture; it goes to the start position, then plays unless the
   * queue is paused (syncPause shows that state).
   */
  private startPlayer(d: Exclude<Delivery, { kind: 'url' }>, media: MediaProgress): void {
    media.loadedAt = Date.now()
    this.player(d, { action: 'seek', positionSec: Math.max(0, media.status.positionSec - media.offsetSec) })
    if (!this.mediaPaused()) this.player(d, { action: 'play' })
  }

  private mediaPaused(): boolean {
    return this.paused || (this.host.currentMedia()?.paused ?? false)
  }

  private player(d: Exclude<Delivery, { kind: 'url' }>, action: Parameters<PipelineHandle['player']>[0]): void {
    if (d.kind === 'stream') d.lease.stream.player?.(action)
    else d.pipeline.player(action)
  }

  private onPlayback(status: PlaybackStatus): void {
    const d = this.delivery
    if (!d || this.closed) return
    if (d.kind === 'url') {
      this.onMediaStatus(d.media, {
        ...status, positionSec: status.positionSec + d.media.offsetSec,
        durationSec: d.media.offsetSec > 0 && status.durationSec !== null ? status.durationSec + d.media.offsetSec : status.durationSec,
      })
      return
    }
    if (d.kind !== 'stream') return
    if (status.state === 'playing' || status.state === 'buffering') d.played = true
    else if (d.played && !d.pausedByReceiver && (status.state === 'ended' || status.state === 'error')) {
      d.played = false
      this.interrupt(new FarscreenError('closed', status.error || `${this.name} stopped playing the stream.`))
    } else if (d.played && !d.pausedByReceiver && status.state === 'idle' && !this.busy) {
      this.host.notice('info', `${this.name} ended the session.`, this.receiverId)
      void this.close()
    } else if (!d.played && status.state === 'error' && !this.busy) {
      this.interrupt(new FarscreenError('rejected', status.error || `${this.name} cannot play the live stream.`))
    }
  }

  private onMediaStatus(m: MediaProgress, status: PlaybackStatus): void {
    if (this.media !== m || m.outcome !== 'running') return
    const final = status.state === 'ended' || status.state === 'idle'
    if (!final && status.state !== 'error') m.armed = true
    else if (!m.armed && Date.now() - m.loadedAt < (status.state === 'error' ? 0 : 1500)) return
    if (status.state === 'error') {
      this.failMedia(status.error || `${this.name} cannot play "${m.item.title}".`, 'rejected')
      return
    }
    const durationSec = m.item.durationSec ?? status.durationSec
    m.status = { ...status, durationSec, positionSec: Math.max(0, status.positionSec) }
    if (final) {
      m.outcome = status.state === 'ended' ? 'finished' : 'stopped'
      if (status.state === 'ended' && durationSec !== null) m.status.positionSec = durationSec
      this.host.changed()
      this.host.mediaProgress(this)
      return
    }
    if (!this.busy && (this.state === 'active' || this.state === 'paused')) this.showState()
    else this.host.changed()
  }

  private failMedia(message: string, code: string): void {
    const m = this.media
    if (!m) return
    this.everActive = true
    m.outcome = 'failed'
    m.status = { ...m.status, state: 'error', error: message, at: Date.now() }
    const d = this.delivery
    const conn = this.conn
    if (conn && d && d.media !== m && (d.kind === 'url' || d.kind === 'stream')) {
      // The receiver still plays the previous item, whose URLs are about to go away.
      this.control(async signal => {
        // Not when something newer was loaded in the meantime.
        if (this.conn === conn && this.delivery === null) await this.request(conn.stop(), signal)
      }).catch(err => this.log.debug('stop after a failed item failed', err))
    }
    this.releaseDelivery()
    this.transport = null
    this.set('error', new FarscreenError(code === 'unsupported' ? 'unsupported' : 'rejected', message))
    this.host.notice('error', `${this.name}: ${message}`, this.receiverId)
    this.host.mediaProgress(this)
  }

  private rememberPosition(): void {
    const m = this.media
    if (!m || m.outcome !== 'running') return
    this.resumeAt = { serial: m.serial, sec: currentPosition(m.status) }
  }

  // ---- controls -----------------------------------------------------------------------------------

  /** Runs `action` after the current step, so commands never overtake each other. */
  private control(action: (signal: AbortSignal) => Promise<void>): Promise<void> {
    const run = this.tail.then(async () => {
      if (this.closed) throw cancelled()
      await action(this.wire.signal)
    })
    this.tail = run.catch(() => undefined)
    return run
  }

  /** Pause or resume what this receiver shows; the connection stays. */
  setPaused(paused: boolean): Promise<void> {
    this.paused = paused
    return this.control(async () => {
      if (this.paused !== paused) return
      await this.syncPause(true)
      if (this.state === 'active' || this.state === 'paused') this.showState()
    })
  }

  private async syncPause(changed = false): Promise<void> {
    const d = this.delivery
    if (!d) return
    const paused = this.paused || (d.media !== null && (this.host.currentMedia()?.paused ?? false))
    if (!paused && !changed && !d.frozen) return
    d.frozen = paused
    if (d.media) {
      await this.pauseMedia(d, paused)
      return
    }
    if (d.kind === 'webrtc') {
      d.pipeline.setPaused(paused)
      d.channel.setPaused(paused)
    } else if (d.kind === 'pcm') {
      d.pipeline.setPaused(paused)
      if (paused) d.sink.flush()
    } else if (d.kind === 'stream') {
      const conn = this.conn
      if (paused && !d.lease.sole && conn) {
        // Others watch the same stream: freeze only this receiver.
        d.pausedByReceiver = true
        await this.request(conn.pause(), this.wire.signal)
      } else if (!paused && d.pausedByReceiver) {
        // Its buffer is outdated by now, so start over at the live edge.
        d.pausedByReceiver = false
        const receiver = this.host.receiver(this.receiverId)
        if (receiver) await this.loadStream(receiver, d, this.wire.signal)
      } else d.lease.setPaused(paused)
    }
  }

  private async pauseMedia(d: Delivery, paused: boolean): Promise<void> {
    const m = d.media
    if (!m || m.outcome !== 'running') return
    if (d.kind === 'url') {
      const conn = this.conn
      if (!conn || m.item.kind === 'image') return
      await this.request(paused ? conn.pause() : conn.play(), this.wire.signal)
    } else {
      this.player(d, { action: paused ? 'pause' : 'play' })
      if (paused && d.kind === 'pcm') d.sink.flush()
    }
    // Shown at once; the receiver's next report confirms or corrects it.
    m.status = { ...m.status, positionSec: currentPosition(m.status), state: paused ? 'paused' : 'playing', at: Date.now() }
    this.host.changed()
  }

  /** The queue's shared play/pause state changed. */
  syncMediaPause(): Promise<void> {
    this.paused = false
    return this.control(async () => {
      await this.syncPause(true)
      if (this.state === 'active' || this.state === 'paused') this.showState()
    })
  }

  seekMedia(positionSec: number): Promise<void> {
    const m = this.media
    const d = this.delivery
    if (!m || !d?.media || m.outcome !== 'running' || (d.kind === 'url' && !d.prepared.request.seekable) || (d.kind !== 'url' && m.seekByReload)) {
      // Finished or not seekable: deliver the item again from there.
      if (m && m.item.kind === 'image') return Promise.resolve()
      const serial = this.host.currentMedia()?.serial
      if (serial !== undefined) this.resumeAt = { serial, sec: positionSec }
      return this.apply()
    }
    m.status = { ...m.status, positionSec, at: Date.now() }
    this.host.changed()
    return this.control(async signal => {
      if (this.delivery !== d) return
      if (d.kind === 'url') {
        if (this.conn) await this.request(this.conn.seek(positionSec), signal)
      } else {
        this.player(d, { action: 'seek', positionSec })
        if (d.kind === 'pcm') d.sink.flush()
        // The player never plays by itself (not even after its end): a running queue goes on.
        if (!this.mediaPaused()) this.player(d, { action: 'play' })
      }
    })
  }

  /** The selected subtitle changed. Receivers that cannot switch get the item again. */
  applySubtitle(subtitleId: string | null): Promise<void> {
    const d = this.delivery
    const m = this.media
    if (d?.kind !== 'url' || !m || m.outcome !== 'running') return Promise.resolve()
    const { subtitles = [] } = d.prepared.request
    // Nothing to switch to: loading the item again would only interrupt it.
    if (subtitles.length === 0) return Promise.resolve()
    const track = m.item.subtitles.find(t => t.id === subtitleId)
    const index = track ? subtitles.findIndex(s => s.label === track.label && s.language === track.language) : -1
    const conn = this.conn
    const again = (): Promise<void> => {
      this.rememberPosition()
      return this.apply()
    }
    if (!conn?.setSubtitle || (track && index < 0)) return again()
    return this.control(signal => this.request(conn.setSubtitle!(track ? index : null), signal))
      .catch(err => (errorCode(err) === 'unsupported' ? again() : Promise.reject(err)))
  }

  /** Slider movements arrive faster than receivers react: only the newest level is sent. */
  setVolume(level: number): Promise<void> {
    if (!this.conn) return Promise.reject(new FarscreenError('invalid', `${this.name} is not connected.`))
    this.wantedVolume = Math.min(1, Math.max(0, level))
    this.volume = this.wantedVolume
    this.host.changed()
    this.volumeRun ??= (async () => {
      try {
        while (this.wantedVolume !== null && this.conn) {
          const next = this.wantedVolume
          this.wantedVolume = null
          await this.request(this.conn.setVolume(next), this.wire.signal)
        }
      } finally {
        this.wantedVolume = null
        this.volumeRun = null
      }
    })()
    return this.volumeRun
  }

  async setMuted(muted: boolean): Promise<void> {
    if (!this.conn) throw new FarscreenError('invalid', `${this.name} is not connected.`)
    await this.request(this.conn.setMuted(muted), this.wire.signal)
    this.muted = muted
    this.host.changed()
  }

  // ---- teardown -----------------------------------------------------------------------------------

  private replaceDelivery(next: Delivery): void {
    const old = this.delivery
    this.delivery = next
    if (old && old !== next) this.dispose(old)
  }

  private releaseDelivery(): void {
    const old = this.delivery
    this.delivery = null
    if (old) this.dispose(old)
  }

  private dispose(d: Delivery): void {
    this.clearRtcTimer()
    this.stats = undefined
    for (const off of d.offs.splice(0)) off()
    switch (d.kind) {
      case 'webrtc':
        d.pipeline.stop()
        d.channel.close()
        break
      case 'pcm':
        d.pipeline.stop()
        void d.sink.close().catch(() => undefined)
        break
      case 'stream':
        d.lease.release()
        break
      case 'url':
        d.prepared.dispose()
        break
    }
    d.media?.release?.()
  }

  /** Ends the session. Resolves when the receiver was told (or did not react in time). */
  close(): Promise<void> {
    if (this.closing) return this.closing
    const { conn } = this
    this.conn = null
    for (const off of this.connOffs.splice(0)) off()
    const reason = cancelled()
    this.life.abort(reason)
    this.wire.abort(reason)
    this.step.abort(reason)
    this.clearRetry()
    if (this.fetchTimer) clearTimeout(this.fetchTimer)
    const old = this.delivery
    this.delivery = null
    const { closeMs } = this.host.timeouts
    this.closing = guard(
      (async () => {
        // Close the control connection before its streams so that receivers do not report errors.
        const done = conn?.close().catch(() => undefined)
        if (old) this.dispose(old)
        await done
        await this.opening
        await this.tail
      })(),
      { signal: new AbortController().signal, ms: closeMs, timeout: cancelled },
    ).catch(() => undefined)
    this.host.removed(this)
    return this.closing
  }
}

/** The player is held until the receiver is there: until then it is loading, whatever the player says. */
/** Addresses as both sides write them: no IPv4-mapped prefix, no zone, lower case, no brackets. */
function normalizeAddress(address: string): string {
  return address.trim().toLowerCase().replace(/^\[|\]$/g, '').replace(/^::ffff:/, '').replace(/%.*$/, '')
}

/**
 * Errors of engine.start / streams.acquire: a capture of a window or screen that ended before it
 * ran ('closed' from the pipeline, 'source-gone' from the stream) means the source went away.
 */
function startError(err: unknown, plan: LivePlan): unknown {
  const code = errorCode(err)
  const { input } = plan
  if ((code === 'closed' || code === 'source-gone') && input.kind === 'desktop') {
    const what = input.sourceId.startsWith('window:') ? 'window' : 'screen'
    return new FarscreenError('source-gone', `The ${what} is no longer there.`, { cause: err })
  }
  return err
}

function reportable(m: MediaProgress, state: PlaybackStatus['state']): boolean {
  return m.loadedAt !== Infinity || state === 'error'
}

/** A report of the engine's player, in the file's own times (a conversion starts at offsetSec). */
function shifted(m: MediaProgress, s: Omit<PlaybackStatus, 'at'>): PlaybackStatus {
  const offset = m.offsetSec
  return {
    ...s, at: Date.now(), positionSec: s.positionSec + offset,
    durationSec: offset > 0 && s.durationSec !== null ? s.durationSec + offset : s.durationSec,
  }
}

/** Position now, extrapolated while playing. */
export function currentPosition(s: PlaybackStatus, now = Date.now()): number {
  if (s.state !== 'playing' || s.at === 0) return s.positionSec
  const position = s.positionSec + Math.max(0, now - s.at) / 1000
  return s.durationSec !== null ? Math.min(position, s.durationSec) : position
}
