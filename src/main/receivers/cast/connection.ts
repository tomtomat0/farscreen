/**
 * A session with the Default Media Receiver (DMR) of one Cast device: launch or join the app,
 * LOAD URLs, transport control, receiver volume, and noticing when the device or another sender
 * ends our playback.
 */
import { Emitter } from '../../core/emitter.ts'
import { FarscreenError, errorMessage } from '../../../shared/model.ts'
import type { PlaybackState, PlaybackStatus, Receiver } from '../../../shared/model.ts'
import type { ConnectionEvents, LoadRequest, Logger, ReceiverConnection } from '../../core/types.ts'
import { CHANNEL_TIMINGS, CastChannel, PLATFORM_ID } from './channel.ts'
import type { ChannelTimings, Json } from './channel.ts'
import { NS } from './codec.ts'

export const DMR_APP_ID = 'CC1AD845'
/** Idle-screen ("Backdrop") app: counts as nothing running. */
const IDLE_APP_IDS = new Set(['E8C28D3C'])

export interface CastTimings extends ChannelTimings {
  /** Ordinary request/reply. */
  requestMs: number
  /** LAUNCH until the app is listed. */
  launchMs: number
  /** Hard limit for the LOAD reply (the DMR answers once the media is loaded). */
  loadMs: number
  /**
   * load() resolves after this long without an error even if the reply is still outstanding: a
   * live HLS playlist may be held back by our server for up to 12 s, and the session layer gives
   * a request 15 s. A late failure is reported as a playback error instead.
   */
  loadAcceptMs: number
  /** Progress events while playing. */
  tickMs: number
  /** Media GET_STATUS to correct drift and notice silent stops. */
  syncMs: number
}

export const CAST_TIMINGS: CastTimings = {
  ...CHANNEL_TIMINGS,
  requestMs: 10000,
  launchMs: 18000,
  loadMs: 30000,
  loadAcceptMs: 13000,
  tickMs: 1000,
  syncMs: 5000,
}

interface AppEntry {
  appId: string
  sessionId: string
  transportId: string
}

const MEDIA_ERRORS = new Set(['LOAD_FAILED', 'LOAD_CANCELLED', 'INVALID_PLAYER_STATE', 'INVALID_REQUEST', 'ERROR'])

const isObject = (v: unknown): v is Json => typeof v === 'object' && v !== null && !Array.isArray(v)
const str = (v: unknown, max = 256): string | null => (typeof v === 'string' && v.length > 0 && v.length <= max ? v : null)
const num = (v: unknown): number | null => (typeof v === 'number' && Number.isFinite(v) ? v : null)

export function parseApps(status: unknown): AppEntry[] {
  if (!isObject(status) || !Array.isArray(status.applications)) return []
  const out: AppEntry[] = []
  for (const a of status.applications.slice(0, 32)) {
    if (!isObject(a)) continue
    const appId = str(a.appId, 64)
    const sessionId = str(a.sessionId)
    const transportId = str(a.transportId)
    if (appId && sessionId && transportId && a.isIdleScreen !== true && !IDLE_APP_IDS.has(appId)) out.push({ appId, sessionId, transportId })
  }
  return out
}

const baseMime = (mime: string): string => mime.split(';')[0]!.trim().toLowerCase()

const TEXT_STYLE = {
  foregroundColor: '#FFFFFFFF',
  backgroundColor: '#00000000',
  edgeType: 'OUTLINE',
  edgeColor: '#000000FF',
  fontScale: 1,
  fontGenericFamily: 'SANS_SERIF',
}

/** The LOAD message for the Default Media Receiver. */
export function buildLoad(request: LoadRequest, sessionId: string): Json {
  const contentType = baseMime(request.mime)
  const title = request.title.slice(0, 200)
  const metadata: Json =
    request.kind === 'image' ? { metadataType: 4, title } : request.kind === 'audio' ? { metadataType: 3, title } : { metadataType: 0, title }
  if (request.artUrl) metadata.images = [{ url: request.artUrl }]
  const media: Json = {
    contentId: request.url,
    contentType,
    streamType: request.live ? 'LIVE' : 'BUFFERED',
    metadata,
  }
  if (!request.live && request.durationSec && request.durationSec > 0) media.duration = request.durationSec
  if (request.live && /mpegurl/.test(contentType)) {
    // Our live HLS uses fragmented MP4 segments; the DMR assumes MPEG-TS unless told otherwise.
    media.hlsSegmentFormat = 'fmp4'
    media.hlsVideoSegmentFormat = 'fmp4'
  }
  const subtitles = request.subtitles ?? []
  if (subtitles.length > 0) {
    media.tracks = subtitles.slice(0, 32).map((s, i) => ({
      trackId: i + 1,
      type: 'TEXT',
      subtype: 'SUBTITLES',
      trackContentId: s.url,
      trackContentType: 'text/vtt',
      name: s.label.slice(0, 100),
      language: s.language || 'und',
    }))
    media.textTrackStyle = TEXT_STYLE
  }
  const msg: Json = { type: 'LOAD', sessionId, media, autoplay: true }
  msg.currentTime = !request.live && request.seekable && request.startSec && request.startSec > 0 ? request.startSec : 0
  const active = request.activeSubtitle
  if (typeof active === 'number' && active >= 0 && active < subtitles.length && active < 32) msg.activeTrackIds = [active + 1]
  return msg
}

interface LoadWaiter {
  generation: number
  accept(): void
  fail(err: Error): void
  readonly settled: boolean
}

export class CastConnection extends Emitter<ConnectionEvents> implements ReceiverConnection {
  readonly receiverId: string
  private readonly name: string
  private readonly host: string
  private readonly port: number
  private readonly log: Logger
  private readonly timings: CastTimings
  private channel: CastChannel | null = null
  private app: AppEntry | null = null
  private launchedByUs = false
  private loadedSomething = false
  private closed = false

  private volumeLevel: number | null = null
  private muted = false
  private volumeFixed = false

  private request: LoadRequest | null = null
  private generation = 0
  private mediaSessionId: number | null = null
  /** Media session ids only grow: an id at or below this one belongs to an earlier load. */
  private lastAdopted = -1
  private loadRequestId: number | null = null
  private loadPending = false
  /** Generation of a LOAD that stop() cancelled before the device answered it. */
  private stopOnReply: number | null = null
  private waiter: LoadWaiter | null = null
  private hasPlayed = false
  private durationSec: number | null = null
  private last: PlaybackStatus | null = null
  private rate = 1
  private timer: ReturnType<typeof setInterval> | null = null
  private ticks = 0

  constructor(receiver: Pick<Receiver, 'id' | 'name' | 'host' | 'port'>, log: Logger, timings: Partial<CastTimings> = {}) {
    super()
    this.receiverId = receiver.id
    this.name = receiver.name
    this.host = receiver.host
    this.port = receiver.port
    this.log = log
    this.timings = { ...CAST_TIMINGS, ...timings }
  }

  /** Connects, reads the receiver status and launches (or joins) the Default Media Receiver. */
  async open(signal?: AbortSignal): Promise<void> {
    try {
      const channel = await CastChannel.open(this.host, this.port, this.log, { timings: this.timings, signal }).catch(err => {
        throw new FarscreenError(err instanceof FarscreenError && err.code === 'cancelled' ? 'cancelled' : 'unreachable', `${this.name} could not be reached.`, { cause: err })
      })
      this.channel = channel
      channel.on('message', (ns, source, payload) => {
        try {
          this.onMessage(ns, source, payload)
        } catch (err) {
          this.log.warn(`unexpected message from ${this.name}: ${errorMessage(err)}`)
        }
      })
      channel.on('closed', reason => this.lose(false, `The connection to ${this.name} was lost.`, reason))
      if (this.closed) throw new FarscreenError('cancelled', 'The connection was closed.')
      const reply = await channel.request(PLATFORM_ID, NS.receiver, { type: 'GET_STATUS' }, this.timings.requestMs)
      if (reply.type !== 'RECEIVER_STATUS') throw new FarscreenError('unsupported', `${this.name} did not answer like a Cast device.`)
      await this.ensureApp(reply.status)
      setTimeout(() => {
        if (!this.closed && this.volumeLevel !== null) this.emit('volume', this.volumeLevel, this.muted)
      }, 0)
    } catch (err) {
      this.closed = true
      this.channel?.close('open failed')
      throw err
    }
  }

  private async ensureApp(status: unknown): Promise<void> {
    const channel = this.channel!
    let app = parseApps(status).find(a => a.appId === DMR_APP_ID)
    // Joining a running media player keeps whatever another sender started until we load.
    for (let attempt = 0; !app; attempt++) {
      const deadline = Date.now() + this.timings.launchMs
      const reply = await channel.request(PLATFORM_ID, NS.receiver, { type: 'LAUNCH', appId: DMR_APP_ID }, this.timings.launchMs)
      if (reply.type === 'LAUNCH_ERROR') {
        if (reply.reason === 'CANCELLED' && attempt === 0) continue
        this.log.info(`launch refused: ${String(reply.reason).slice(0, 60)}`)
        throw new FarscreenError('rejected', `${this.name} could not start its media player.`)
      }
      if (reply.type !== 'RECEIVER_STATUS') throw new FarscreenError('rejected', `${this.name} could not start its media player.`)
      this.launchedByUs = true
      app = parseApps(reply.status).find(a => a.appId === DMR_APP_ID)
      while (!app && Date.now() < deadline) {
        await new Promise(r => setTimeout(r, 500))
        if (this.closed) throw new FarscreenError('cancelled', 'The connection was closed.')
        const again = await channel.request(PLATFORM_ID, NS.receiver, { type: 'GET_STATUS' }, this.timings.requestMs)
        app = parseApps(again.status).find(a => a.appId === DMR_APP_ID)
      }
      if (!app) throw new FarscreenError('unreachable', `${this.name} did not start its media player in time.`)
    }
    this.app = app
    channel.connectTo(app.transportId)
  }

  // ---- incoming --------------------------------------------------------------------------------

  private onMessage(ns: string, source: string, payload: Json): void {
    if (this.closed) return
    if (ns === NS.receiver && payload.type === 'RECEIVER_STATUS') this.onReceiverStatus(payload.status)
    else if (ns === NS.media && payload.type === 'MEDIA_STATUS') {
      if (this.app && source === this.app.transportId) this.onMediaStatus(payload)
    } else if (ns === NS.connection && payload.type === 'CLOSE') {
      if (source === PLATFORM_ID) this.lose(false, `${this.name} closed the connection.`, 'platform CLOSE')
      else if (this.app && source === this.app.transportId) {
        // The app dropped our virtual connection: find out whether it is still running.
        this.channel?.request(PLATFORM_ID, NS.receiver, { type: 'GET_STATUS' }, this.timings.requestMs).then(
          () => {
            if (!this.closed && this.app) this.channel?.connectTo(this.app.transportId)
          },
          () => undefined,
        )
      }
    }
  }

  private onReceiverStatus(status: unknown): void {
    if (!isObject(status)) return
    const volume = status.volume
    if (isObject(volume)) {
      const level = num(volume.level)
      const muted = typeof volume.muted === 'boolean' ? volume.muted : this.muted
      this.volumeFixed = volume.controlType === 'fixed'
      const next = level === null ? this.volumeLevel : Math.min(1, Math.max(0, level))
      if (next !== this.volumeLevel || muted !== this.muted) {
        const first = this.volumeLevel === null
        this.volumeLevel = next
        this.muted = muted
        if (!first && next !== null) this.emit('volume', next, muted)
      }
    }
    const app = this.app
    if (!app) return
    const apps = parseApps(status)
    if (apps.some(a => a.sessionId === app.sessionId)) return
    const other = apps.length > 0
    this.lose(true, other ? `${this.name} switched to another app.` : `Casting was stopped on ${this.name}.`, 'app gone')
  }

  private onMediaStatus(payload: Json): void {
    const request = this.request
    if (!request) return
    const entries = Array.isArray(payload.status) ? payload.status.filter(isObject).slice(0, 8) : []
    const replyToLoad = this.loadPending && this.loadRequestId !== null && payload.requestId === this.loadRequestId
    if (replyToLoad) {
      // The reply to our LOAD is authoritative, whatever a broadcast suggested before.
      const id = entries.map(e => num(e.mediaSessionId)).find(v => v !== null)
      if (id !== undefined && id !== null && id !== this.mediaSessionId) this.adopt(id)
    }
    for (const entry of entries) {
      const id = num(entry.mediaSessionId)
      if (id === null) continue
      if (this.mediaSessionId === null) {
        // Broadcasts may announce our new media before the reply: same URL, newer id, not finished.
        const contentId = isObject(entry.media) ? entry.media.contentId : undefined
        if (!this.loadPending || id <= this.lastAdopted || contentId !== request.url || entry.playerState === 'IDLE') continue
        this.adopt(id)
      }
      const ours = this.mediaSessionId
      if (id === ours) this.applyStatus(entry, request)
      else if (ours !== null && id > ours && !this.loadPending) {
        this.lose(true, `Another device started playing on ${this.name}.`, 'media replaced')
        return
      }
    }
    if (entries.length === 0 && this.mediaSessionId !== null && !this.loadPending) {
      // The media session is gone without a final status: treat as stopped on the device.
      this.endMedia('idle')
    }
  }

  private adopt(id: number): void {
    this.mediaSessionId = id
    this.lastAdopted = Math.max(this.lastAdopted, id)
    this.waiter?.accept()
  }

  private applyStatus(entry: Json, request: LoadRequest): void {
    if (isObject(entry.media)) {
      const d = num(entry.media.duration)
      if (d !== null && d > 0) this.durationSec = d
    }
    const position = num(entry.currentTime)
    const rate = num(entry.playbackRate)
    if (rate !== null && rate > 0 && rate <= 16) this.rate = rate
    const pos = position !== null && position >= 0 ? position : (this.last?.positionSec ?? 0)
    switch (entry.playerState) {
      case 'PLAYING':
        this.hasPlayed = true
        this.status('playing', pos)
        break
      case 'PAUSED':
        this.hasPlayed = true
        this.status('paused', pos)
        break
      case 'BUFFERING':
        this.status(this.hasPlayed ? 'buffering' : 'loading', pos)
        break
      case 'LOADING':
        this.status('loading', pos)
        break
      case 'IDLE':
        this.onIdle(entry, request, pos)
        break
      default:
        break
    }
  }

  private onIdle(entry: Json, request: LoadRequest, pos: number): void {
    switch (entry.idleReason) {
      case 'FINISHED':
        this.endMedia('ended', pos)
        break
      case 'CANCELLED':
        this.endMedia('idle', pos)
        break
      case 'INTERRUPTED':
        // Our own media session was replaced by somebody else's LOAD (ours resets the id first).
        if (this.loadPending) break
        this.lose(true, `Another device started playing on ${this.name}.`, 'media interrupted')
        break
      case 'ERROR': {
        const message = request.live ? `${this.name} could not play the live stream.` : `${this.name} could not play "${request.title}".`
        if (this.waiter && !this.waiter.settled) this.waiter.fail(new FarscreenError('rejected', message))
        else this.endMedia('error', pos, message)
        break
      }
      default:
        break // IDLE without a reason: the player just started
    }
  }

  // ---- progress --------------------------------------------------------------------------------

  private status(state: PlaybackState, positionSec: number, error?: string): void {
    const request = this.request
    const durationSec = !request || request.live ? null : (this.durationSec ?? request.durationSec ?? null)
    const s: PlaybackStatus = { state, positionSec, durationSec, at: Date.now() }
    if (error) s.error = error
    this.last = s
    this.emit('playback', s)
  }

  private endMedia(state: 'ended' | 'idle' | 'error', positionSec = this.last?.positionSec ?? 0, error?: string): void {
    this.status(state, state === 'ended' && this.durationSec ? this.durationSec : positionSec, error)
    this.request = null
    this.mediaSessionId = null
    this.loadPending = false
    this.stopTimer()
  }

  private startTimer(): void {
    this.stopTimer()
    this.ticks = 0
    this.timer = setInterval(() => this.tick(), this.timings.tickMs)
    this.timer.unref?.()
  }

  private stopTimer(): void {
    if (this.timer) clearInterval(this.timer)
    this.timer = null
  }

  private tick(): void {
    if (this.closed || !this.request) return
    const last = this.last
    if (last && last.state === 'playing') {
      let position = last.positionSec + ((Date.now() - last.at) / 1000) * this.rate
      if (last.durationSec !== null) position = Math.min(position, last.durationSec)
      this.status('playing', position)
    }
    this.ticks++
    if (this.mediaSessionId !== null && this.app && this.ticks * this.timings.tickMs >= this.timings.syncMs) {
      this.ticks = 0
      const { transportId } = this.app
      this.channel?.request(transportId, NS.media, { type: 'GET_STATUS', mediaSessionId: this.mediaSessionId }, this.timings.requestMs)
        .catch(err => this.log.debug(`status poll failed: ${errorMessage(err)}`))
    }
  }

  // ---- commands --------------------------------------------------------------------------------

  private usable(): { channel: CastChannel; app: AppEntry } {
    if (this.closed || !this.channel || !this.app) throw new FarscreenError('closed', `The connection to ${this.name} is closed.`)
    return { channel: this.channel, app: this.app }
  }

  private cancelWaiter(reason: string): void {
    const w = this.waiter
    this.waiter = null
    if (w && !w.settled) w.fail(new FarscreenError('cancelled', reason))
  }

  async load(request: LoadRequest): Promise<void> {
    const { channel, app } = this.usable()
    this.cancelWaiter('Replaced by a newer request.')
    const generation = ++this.generation
    // This LOAD replaces whatever a cancelled one would have started.
    this.stopOnReply = null
    this.request = request
    this.mediaSessionId = null
    this.loadRequestId = null
    this.loadPending = true
    this.hasPlayed = false
    this.durationSec = null
    this.rate = 1
    this.loadedSomething = true
    this.startTimer()
    this.status('loading', request.startSec ?? 0)
    const body = buildLoad(request, app.sessionId)

    await new Promise<void>((resolve, reject) => {
      let settled = false
      const soft = setTimeout(() => {
        this.log.debug('LOAD still unanswered, assuming the device is still loading')
        waiter.accept()
      }, this.timings.loadAcceptMs)
      const waiter: LoadWaiter = {
        generation,
        get settled() {
          return settled
        },
        accept: () => {
          if (settled) return
          settled = true
          clearTimeout(soft)
          resolve()
        },
        fail: err => {
          if (settled) return
          settled = true
          clearTimeout(soft)
          if (this.generation === generation) {
            this.request = null
            this.mediaSessionId = null
            this.loadPending = false
            this.stopTimer()
          }
          reject(err)
        },
      }
      this.waiter = waiter
      channel.request(app.transportId, NS.media, body, this.timings.loadMs, id => { this.loadRequestId = id }).then(
        reply => {
          if (generation !== this.generation) {
            if (this.stopOnReply === generation) this.stopLate(reply)
            return
          }
          this.loadPending = false
          if (reply.type === 'MEDIA_STATUS') {
            if (this.mediaSessionId === null) {
              const first = Array.isArray(reply.status) ? reply.status.find(isObject) : undefined
              const id = first ? num(first.mediaSessionId) : null
              if (id !== null) this.adopt(id)
            }
            waiter.accept()
            return
          }
          this.loadFailed(waiter, request, reply)
        },
        err => {
          if (this.stopOnReply === generation) this.stopOnReply = null
          if (generation !== this.generation) return
          this.loadPending = false
          if (!waiter.settled) waiter.fail(err instanceof FarscreenError && err.code === 'unreachable'
            ? new FarscreenError('unreachable', `${this.name} did not start playing.`)
            : err)
          else if (this.request === request) this.endMedia('error', 0, `${this.name} did not start playing.`)
        },
      )
    })
  }

  /** The device answered a LOAD that stop() had cancelled: stop the media it started. */
  private stopLate(reply: Json): void {
    this.stopOnReply = null
    // A newer load() replaces the media on the device by itself; a STOP now could hit that one.
    if (this.closed || this.request !== null || reply.type !== 'MEDIA_STATUS' || !this.channel || !this.app) return
    const first = Array.isArray(reply.status) ? reply.status.find(isObject) : undefined
    const id = first ? num(first.mediaSessionId) : null
    if (id === null) return
    this.lastAdopted = Math.max(this.lastAdopted, id)
    this.log.debug('stopping media whose LOAD was answered after stop()')
    this.channel.request(this.app.transportId, NS.media, { type: 'STOP', mediaSessionId: id }, this.timings.requestMs)
      .catch(err => this.log.debug(`late STOP failed: ${errorMessage(err)}`))
  }

  private loadFailed(waiter: LoadWaiter, request: LoadRequest, reply: Json): void {
    const type = String(reply.type)
    const code = num(reply.detailedErrorCode)
    this.log.info(`LOAD answered ${type.slice(0, 40)}${code !== null ? ` (${code})` : ''}`)
    const message = type === 'LOAD_CANCELLED'
      ? `Another device started playing on ${this.name}.`
      : request.live ? `${this.name} cannot play the live stream.` : `${this.name} cannot play "${request.title}".`
    if (!waiter.settled) waiter.fail(new FarscreenError('rejected', message))
    else if (this.request === request) this.endMedia('error', 0, message)
  }

  private async mediaCommand(type: string, extra: Json = {}): Promise<void> {
    const { channel, app } = this.usable()
    if (this.mediaSessionId === null) throw new FarscreenError('invalid', `Nothing is playing on ${this.name}.`)
    const reply = await channel.request(app.transportId, NS.media, { type, mediaSessionId: this.mediaSessionId, ...extra }, this.timings.requestMs)
    if (MEDIA_ERRORS.has(String(reply.type))) {
      this.log.debug(`${type} answered ${String(reply.type).slice(0, 40)}`)
      throw new FarscreenError('rejected', `${this.name} refused the request.`)
    }
  }

  play(): Promise<void> {
    return this.mediaCommand('PLAY')
  }

  pause(): Promise<void> {
    return this.mediaCommand('PAUSE')
  }

  async seek(positionSec: number): Promise<void> {
    if (!this.request || this.request.live || !this.request.seekable) {
      throw new FarscreenError('unsupported', 'This stream cannot be rewound or skipped.')
    }
    const target = Math.max(0, Number.isFinite(positionSec) ? positionSec : 0)
    await this.mediaCommand('SEEK', { currentTime: target })
  }

  async setSubtitle(index: number | null): Promise<void> {
    const count = this.request?.subtitles?.length ?? 0
    if (index !== null && (!Number.isInteger(index) || index < 0 || index >= Math.min(count, 32))) {
      throw new FarscreenError('unsupported', 'This subtitle was not sent with the video.')
    }
    await this.mediaCommand('EDIT_TRACKS_INFO', { activeTrackIds: index === null ? [] : [index + 1] })
  }

  async stop(): Promise<void> {
    const { channel, app } = this.usable()
    // A LOAD still unanswered has no media session to stop yet: stop it once its reply arrives.
    // (Checked first: cancelling the waiter clears loadPending.)
    if (this.loadPending && this.mediaSessionId === null) this.stopOnReply = this.generation
    this.cancelWaiter('Stopped.')
    this.generation++
    const id = this.mediaSessionId
    this.request = null
    this.mediaSessionId = null
    this.loadPending = false
    this.stopTimer()
    if (id !== null) {
      // Error replies only mean there was nothing left to stop.
      await channel.request(app.transportId, NS.media, { type: 'STOP', mediaSessionId: id }, this.timings.requestMs)
    }
    this.last = null
    this.emit('playback', { state: 'idle', positionSec: 0, durationSec: null, at: Date.now() })
  }

  private async setReceiverVolume(volume: Json): Promise<void> {
    const { channel } = this.usable()
    if (this.volumeFixed) throw new FarscreenError('unsupported', `The volume of ${this.name} cannot be changed remotely.`)
    const reply = await channel.request(PLATFORM_ID, NS.receiver, { type: 'SET_VOLUME', volume }, this.timings.requestMs)
    if (reply.type !== 'RECEIVER_STATUS') throw new FarscreenError('rejected', `${this.name} refused the volume change.`)
  }

  setVolume(level: number): Promise<void> {
    const clamped = Math.round(Math.min(1, Math.max(0, Number.isFinite(level) ? level : 0)) * 1000) / 1000
    return this.setReceiverVolume({ level: clamped })
  }

  setMuted(muted: boolean): Promise<void> {
    return this.setReceiverVolume({ muted })
  }

  // ---- teardown --------------------------------------------------------------------------------

  async close(): Promise<void> {
    if (this.closed) return
    this.closed = true
    this.stopTimer()
    this.cancelWaiter('The connection was closed.')
    const channel = this.channel
    const app = this.app
    if (channel?.open) {
      if (app && (this.launchedByUs || this.loadedSomething)) {
        // Ends the media player on the device so the TV returns to its home screen.
        await channel.request(PLATFORM_ID, NS.receiver, { type: 'STOP', sessionId: app.sessionId }, 2000).catch(() => undefined)
      }
      if (app) channel.disconnectFrom(app.transportId)
      channel.disconnectFrom(PLATFORM_ID)
      channel.close('closed by us')
    }
    this.emit('closed', { byReceiver: false, reason: 'closed' })
  }

  private lose(byReceiver: boolean, reason: string, detail: string): void {
    if (this.closed) return
    this.closed = true
    this.log.info(`session ended (${detail})`)
    this.stopTimer()
    const w = this.waiter
    this.waiter = null
    if (w && !w.settled) w.fail(new FarscreenError('closed', reason))
    this.channel?.close(detail)
    this.emit('closed', { byReceiver, reason })
  }
}
