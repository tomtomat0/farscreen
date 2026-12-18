import { Emitter } from '../../core/emitter.ts'
import { FarscreenError, errorMessage } from '../../../shared/model.ts'
import type { PlaybackState, PlaybackStatus, Receiver } from '../../../shared/model.ts'
import type { ConnectionEvents, LoadRequest, Logger, ReceiverConnection } from '../../core/types.ts'
import { didlFor, formatTime, matchMime, parseTime } from './describe.ts'
import { UpnpError, httpCall, soapCall } from './soap.ts'
import { childText, find, findAll, parseXml } from './xml.ts'

const MAX_POLL_FAILURES = 5

export class DlnaConnection extends Emitter<ConnectionEvents> implements ReceiverConnection {
  readonly receiverId: string
  private readonly meta: Record<string, string>
  private readonly sink: string[]
  private readonly log: Logger
  private readonly pollMs: number
  private maxVolume = 100
  private request: LoadRequest | null = null
  private timer: ReturnType<typeof setTimeout> | null = null
  private generation = 0
  private failures = 0
  private stoppedPolls = 0
  private hasPlayed = false
  private lastPosition = 0
  private pendingSeek = 0
  private closed = false

  constructor(receiver: Receiver, log: Logger, pollMs = 1000) {
    super()
    this.receiverId = receiver.id
    this.meta = receiver.meta
    this.sink = (receiver.meta.sink ?? '').split(',').filter(Boolean)
    this.log = log
    this.pollMs = pollMs
  }

  private av(action: string, args: Record<string, string | number> = {}, timeoutMs?: number): Promise<Record<string, string>> {
    return soapCall(this.meta.avUrl!, this.meta.avType!, action, { InstanceID: 0, ...args }, timeoutMs)
  }

  private async rc(action: string, args: Record<string, string | number> = {}): Promise<Record<string, string>> {
    if (!this.meta.rcUrl) throw new FarscreenError('unsupported', 'This device has no remote volume.')
    return soapCall(this.meta.rcUrl, this.meta.rcType!, action, { InstanceID: 0, Channel: 'Master', ...args })
  }

  /** Confirms the renderer answers and reads its volume. */
  async open(): Promise<void> {
    await this.av('GetTransportInfo')
    if (!this.meta.rcUrl) return
    if (this.meta.rcScpd) {
      const max = await httpCall(this.meta.rcScpd, { timeoutMs: 2500 }).then(
        r => {
          const v = findAll(parseXml(r.body), 'stateVariable').find(n => childText(n, 'name') === 'Volume')
          return Number(v && find(v, 'maximum')?.text)
        },
        () => NaN,
      )
      if (max > 0) this.maxVolume = max
    }
    const level = await this.rc('GetVolume').then(r => Number(r.CurrentVolume) / this.maxVolume, () => NaN)
    const muted = await this.rc('GetMute').then(r => /^(1|true)$/i.test(r.CurrentMute ?? ''), () => false)
    // Deferred so the caller of connect() can subscribe first.
    if (Number.isFinite(level)) setTimeout(() => !this.closed && this.emit('volume', Math.min(1, level), muted), 0)
  }

  async load(request: LoadRequest): Promise<void> {
    const generation = this.beginLoad(request)
    const current = (): void => {
      if (generation !== this.generation) throw new FarscreenError('cancelled', 'Replaced by a newer request.')
    }
    const mime = matchMime(this.sink, request.mime) ?? request.mime.split(';')[0]!
    const didl = didlFor(request, mime)
    const set = (metadata: string): Promise<unknown> =>
      this.av('SetAVTransportURI', { CurrentURI: request.url, CurrentURIMetaData: metadata })
    try {
      await set(didl)
    } catch (err) {
      if (!(err instanceof UpnpError)) throw err
      // Busy transports need a Stop first; strict parsers choke on metadata. Try both before giving up.
      this.log.debug(`SetAVTransportURI failed (${err.upnpCode}), retrying`)
      current()
      await this.av('Stop').catch(() => undefined)
      current()
      await set(didl).catch(() => {
        current()
        return set('')
      })
    }
    current()
    await this.retryTransition(() => this.av('Play', { Speed: 1 }))
    current()
    this.schedule(generation)
  }

  private beginLoad(request: LoadRequest | null): number {
    if (this.closed) throw new FarscreenError('closed', 'The connection is closed.')
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    this.request = request
    this.failures = this.stoppedPolls = this.lastPosition = 0
    this.hasPlayed = false
    this.pendingSeek = request?.seekable ? (request.startSec ?? 0) : 0
    if (request) this.status('loading', request.startSec ?? 0, request.durationSec ?? null)
    return ++this.generation
  }

  /** 701 means "still changing state": wait briefly and try again. */
  private async retryTransition(fn: () => Promise<unknown>): Promise<void> {
    for (let attempt = 0; ; attempt++) {
      try {
        await fn()
        return
      } catch (err) {
        if (!(err instanceof UpnpError) || err.upnpCode !== 701 || attempt >= 4) throw err
        await new Promise(r => setTimeout(r, 400))
      }
    }
  }

  play(): Promise<void> {
    return this.retryTransition(() => this.av('Play', { Speed: 1 }))
  }

  pause(): Promise<void> {
    return this.retryTransition(() => this.av('Pause'))
  }

  async seek(positionSec: number): Promise<void> {
    if (!this.request?.seekable) throw new FarscreenError('unsupported', 'This stream cannot be rewound or skipped.')
    await this.retryTransition(() => this.av('Seek', { Unit: 'REL_TIME', Target: formatTime(positionSec) }))
    this.lastPosition = positionSec
  }

  async stop(): Promise<void> {
    this.beginLoad(null)
    await this.av('Stop').catch(err => {
      if (!(err instanceof UpnpError)) throw err
    })
    this.status('idle', 0, null)
  }

  async setVolume(level: number): Promise<void> {
    await this.rc('SetVolume', { DesiredVolume: Math.round(Math.max(0, Math.min(1, level)) * this.maxVolume) })
  }

  async setMuted(muted: boolean): Promise<void> {
    await this.rc('SetMute', { DesiredMute: muted ? 1 : 0 })
  }

  async close(): Promise<void> {
    if (this.closed) return
    const wasLoaded = this.request !== null
    this.finish()
    if (wasLoaded) await this.av('Stop', {}, 2000).catch(() => undefined)
    this.emit('closed', { byReceiver: false, reason: 'closed' })
  }

  private finish(): void {
    this.closed = true
    this.generation++
    this.request = null
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
  }

  private lose(byReceiver: boolean, reason: string): void {
    if (this.closed) return
    this.finish()
    this.emit('closed', { byReceiver, reason })
  }

  private status(state: PlaybackState, positionSec: number, durationSec: number | null, error?: string): void {
    const s: PlaybackStatus = { state, positionSec, durationSec, at: Date.now() }
    if (error) s.error = error
    this.emit('playback', s)
  }

  private schedule(generation: number): void {
    this.timer = setTimeout(() => {
      void this.poll(generation).finally(() => {
        if (generation === this.generation && this.request) this.schedule(generation)
      })
    }, this.pollMs)
  }

  private async poll(generation: number): Promise<void> {
    let transport: string
    let info: Record<string, string>
    try {
      transport = (await this.av('GetTransportInfo')).CurrentTransportState ?? ''
      info = await this.av('GetPositionInfo').catch(err => {
        if (err instanceof UpnpError) return {}
        throw err
      })
      this.failures = 0
    } catch (err) {
      if (generation === this.generation && ++this.failures >= MAX_POLL_FAILURES) this.lose(false, errorMessage(err))
      return
    }
    const request = this.request
    if (generation !== this.generation || !request) return
    const duration = request.live ? null : parseTime(info.TrackDuration) || request.durationSec || null
    const position = parseTime(info.RelTime) ?? this.lastPosition

    if (transport === 'PLAYING' || transport === 'PAUSED_PLAYBACK') {
      this.stoppedPolls = 0
      this.hasPlayed = true
      this.lastPosition = position
      if (this.pendingSeek > 0 && transport === 'PLAYING') {
        const target = this.pendingSeek
        this.pendingSeek = 0
        await this.seek(target).catch(err => this.log.info(`could not resume at ${target}s: ${errorMessage(err)}`))
        return
      }
      this.status(transport === 'PLAYING' ? 'playing' : 'paused', position, duration)
      return
    }
    if (transport === 'TRANSITIONING') {
      this.stoppedPolls = 0
      this.status(this.hasPlayed ? 'buffering' : 'loading', this.lastPosition, duration)
      return
    }
    // Many TVs pass through STOPPED while starting, so give them time before drawing conclusions.
    this.stoppedPolls++
    if (!this.hasPlayed) {
      if (request.kind === 'image') {
        this.status('playing', 0, null)
      } else if (this.stoppedPolls >= 12) {
        this.request = null
        this.status('error', 0, duration, 'The device could not play this.')
      }
      return
    }
    if (this.stoppedPolls < 2) return
    // Without a known length the end cannot be told from a stop pressed on the TV; taking it for
    // the end would play the next file on a TV that the user just stopped.
    const nearEnd = duration !== null && this.lastPosition >= duration - Math.max(5, duration * 0.03)
    if (request.live || !nearEnd) {
      this.lose(true, 'Playback was stopped on the device.')
      return
    }
    this.request = null
    this.status('ended', duration ?? this.lastPosition, duration)
  }
}
