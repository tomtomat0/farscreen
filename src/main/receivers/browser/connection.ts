/** Control connection to one receiver page, surviving short interruptions and page reloads. */
import { Emitter } from '../../core/emitter.ts'
import { randomId } from '../../core/ids.ts'
import type { ConnectionEvents, LoadRequest, ReceiverConnection, RtcChannel, RtcChannelEvents } from '../../core/types.ts'
import type { RtcSignal } from '../../../shared/engine.ts'
import { FarscreenError } from '../../../shared/model.ts'
import type { PlaybackStatus } from '../../../shared/model.ts'
import type { ReceiverToServer, ServerToReceiver } from '../../../shared/web.ts'

/** Time for the page to react to a load at all. */
const LOAD_TIMEOUT_MS = 12_000

/** What the connection needs from the device that owns it. */
export interface PageLink {
  readonly receiverId: string
  readonly name: string
  readonly connected: boolean
  readonly webrtc: boolean
  volume: { level: number; muted: boolean }
  send(message: ServerToReceiver): void
  /** Turns a URL of our own server into a path, so the page uses the address it reached us at. */
  localUrl(url: string): string
  released(connection: BrowserConnection): void
}

interface ActiveMedia {
  kind: 'media'
  /** Wire id, unique per load: late messages about earlier content never match. */
  id: string
  request: LoadRequest
  subtitle: number | null
  wantPlaying: boolean
  status: PlaybackStatus
  heard: boolean
  pending: { resolve(): void; reject(err: Error): void; timer: ReturnType<typeof setTimeout> } | null
}

interface ActiveRtc {
  kind: 'rtc'
  id: string
  channel: PageRtcChannel
  paused: boolean
}

class PageRtcChannel extends Emitter<RtcChannelEvents> implements RtcChannel {
  private readonly owner: BrowserConnection
  constructor(owner: BrowserConnection) {
    super()
    this.owner = owner
  }
  send(signal: RtcSignal): void {
    this.owner.rtcSend(this, signal)
  }
  setPaused(paused: boolean): void {
    this.owner.rtcPaused(this, paused)
  }
  close(): void {
    this.owner.rtcClose(this)
  }
}

export class BrowserConnection extends Emitter<ConnectionEvents> implements ReceiverConnection {
  readonly receiverId: string
  private readonly link: PageLink
  private readonly resumeMs: number
  private active: ActiveMedia | ActiveRtc | null = null
  private resumeTimer: ReturnType<typeof setTimeout> | null = null
  private ended = false
  /** Volume was changed while the page was away. The page remembers everything else itself. */
  private volumeDue = false

  /** `resumeMs`: a page that kept playing reports so within this time after a reconnect; else it was reloaded. */
  constructor(link: PageLink, resumeMs: number) {
    super()
    this.resumeMs = resumeMs
    this.link = link
    this.receiverId = link.receiverId
  }

  // ---- files ------------------------------------------------------------------------------------

  async load(request: LoadRequest): Promise<void> {
    this.assertUsable()
    this.drop('cancelled', 'Something else was started instead.')
    const media: ActiveMedia = {
      kind: 'media',
      id: randomId(9),
      request,
      subtitle: request.activeSubtitle ?? null,
      wantPlaying: true,
      status: {
        state: 'loading',
        positionSec: request.seekable ? (request.startSec ?? 0) : 0,
        durationSec: request.durationSec ?? null,
        at: Date.now(),
      },
      heard: false,
      pending: null,
    }
    this.active = media
    const accepted = new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => {
        // Heard from the page: it is merely slow to fetch the first seconds.
        if (media.heard) this.settle(media)
        else this.settle(media, new FarscreenError('unreachable', `${this.link.name} did not answer.`))
      }, LOAD_TIMEOUT_MS)
      media.pending = { resolve, reject, timer }
    })
    this.sendLoad(media)
    return accepted
  }

  async play(): Promise<void> {
    const media = this.media()
    media.wantPlaying = true
    this.link.send({ t: 'media.play', sessionId: media.id })
  }

  async pause(): Promise<void> {
    const media = this.media()
    media.status = { ...media.status, positionSec: position(media.status), at: Date.now() }
    media.wantPlaying = false
    this.link.send({ t: 'media.pause', sessionId: media.id })
  }

  async seek(positionSec: number): Promise<void> {
    const media = this.media()
    if (!media.request.seekable || media.request.live) {
      throw new FarscreenError('unsupported', 'This stream cannot be moved to another position.')
    }
    const target = Math.max(0, positionSec)
    media.status = { ...media.status, positionSec: target, at: Date.now() }
    this.link.send({ t: 'media.seek', sessionId: media.id, positionSec: target })
  }

  async stop(): Promise<void> {
    if (this.active?.kind !== 'media') return
    const { id } = this.active
    this.drop('cancelled', 'Playback was stopped.')
    this.link.send({ t: 'media.stop', sessionId: id })
  }

  async setSubtitle(index: number | null): Promise<void> {
    const media = this.media()
    if (index !== null && !media.request.subtitles?.[index]) throw new FarscreenError('invalid', 'That subtitle does not exist.')
    media.subtitle = index
    this.link.send({ t: 'media.subtitle', sessionId: media.id, index })
  }

  async setVolume(level: number): Promise<void> {
    this.assertUsable()
    this.changeVolume({ ...this.link.volume, level: Math.min(1, Math.max(0, level)) })
  }

  async setMuted(muted: boolean): Promise<void> {
    this.assertUsable()
    this.changeVolume({ ...this.link.volume, muted })
  }

  // ---- live ---------------------------------------------------------------------------------------

  async openRtc(options: { sessionId: string; audio: boolean; video: boolean }): Promise<RtcChannel> {
    this.assertUsable()
    if (!this.link.webrtc) throw new FarscreenError('unsupported', `The browser on ${this.link.name} cannot show live video.`)
    if (!this.link.connected) throw new FarscreenError('unreachable', `${this.link.name} is not connected right now.`)
    this.drop('cancelled', 'Something else was started instead.')
    const channel = new PageRtcChannel(this)
    // The caller may reuse its session id for a second peer connection, so the page gets a fresh one.
    this.active = { kind: 'rtc', id: randomId(9), channel, paused: false }
    this.link.send({ t: 'rtc.start', sessionId: this.active.id, audio: options.audio, video: options.video })
    return channel
  }

  rtcSend(channel: PageRtcChannel, signal: RtcSignal): void {
    const rtc = this.rtc(channel)
    if (rtc) this.link.send({ t: 'rtc.signal', sessionId: rtc.id, signal })
  }

  rtcPaused(channel: PageRtcChannel, paused: boolean): void {
    const rtc = this.rtc(channel)
    if (!rtc) return
    rtc.paused = paused
    this.link.send({ t: 'paused', sessionId: rtc.id, paused })
  }

  rtcClose(channel: PageRtcChannel): void {
    const rtc = this.rtc(channel)
    if (!rtc) return // replaced already: the page must not stop the newer content
    this.active = null
    this.link.send({ t: 'rtc.stop', sessionId: rtc.id })
  }

  private rtc(channel: PageRtcChannel): ActiveRtc | null {
    return this.active?.kind === 'rtc' && this.active.channel === channel ? this.active : null
  }

  // ---- called by the device -----------------------------------------------------------------------

  handle(message: ReceiverToServer): void {
    if (this.ended) return
    if (message.t === 'volume') {
      this.emit('volume', message.level, message.muted)
      return
    }
    if (!('sessionId' in message) || !this.active || message.sessionId !== this.active.id) return
    if (message.t === 'leave') {
      this.finish(true, 'Stopped on the receiving screen.')
      this.link.send({ t: 'idle' })
      return
    }
    const resumed = this.resumeTimer !== null
    this.stopResumeTimer()
    if (this.active.kind === 'rtc') {
      const { channel, paused, id } = this.active
      if (message.t === 'rtc.signal') channel.emit('signal', message.signal)
      if (message.t === 'rtc.state') channel.emit('state', message.state)
      if (resumed) this.link.send({ t: 'paused', sessionId: id, paused })
    } else if (message.t === 'media.state') {
      this.mediaState(this.active, message, resumed)
    }
  }

  /** The socket dropped; the page may come back within the grace period. */
  interrupted(): void {
    this.stopResumeTimer()
    if (this.ended || this.active?.kind !== 'media' || this.active.pending) return
    const { status } = this.active
    if (status.state !== 'playing') return // keeps 'paused' and 'ended' as they are
    this.active.status = { ...status, positionSec: position(status), state: 'buffering', at: Date.now() }
    this.emit('playback', { ...this.active.status })
  }

  /**
   * The page is back: sends a volume change it missed. Called before the welcome, because the page
   * reports its own volume on welcome and that report must not undo the change.
   */
  sendDueVolume(): void {
    if (this.ended || !this.volumeDue) return
    this.changeVolume(this.link.volume)
  }

  /** The page is back, either the same one (it goes on by itself) or freshly loaded. */
  reattached(): void {
    if (this.ended) return
    this.sendDueVolume() // normally done already
    if (!this.active) {
      this.link.send({ t: 'idle' })
      return
    }
    this.stopResumeTimer()
    this.resumeTimer = setTimeout(() => {
      this.resumeTimer = null
      this.restore()
    }, this.resumeMs)
  }

  /** The grace period is over. */
  lost(): void {
    this.finish(true, `${this.link.name} closed the Farscreen page or went offline.`)
  }

  async close(): Promise<void> {
    if (this.ended) return
    const { active } = this
    if (active) this.link.send({ t: active.kind === 'rtc' ? 'rtc.stop' : 'media.stop', sessionId: active.id })
    this.link.send({ t: 'idle' })
    this.finish(false, 'Disconnected.')
  }

  // ---- internals ------------------------------------------------------------------------------------

  private changeVolume(volume: PageLink['volume']): void {
    this.link.volume = volume
    this.volumeDue = !this.link.connected
    this.link.send({ t: 'volume', ...volume })
  }

  private restore(): void {
    const { active } = this
    if (active?.kind === 'rtc') {
      // The peer connection died with the old page; the session opens a new channel.
      this.active = null
      this.link.send({ t: 'idle' })
      active.channel.emit('state', 'failed')
    } else if (active) {
      if (active.status.state === 'ended' || active.status.state === 'error') this.link.send({ t: 'idle' })
      else this.sendLoad(active)
    }
  }

  private sendLoad(media: ActiveMedia): void {
    const { request } = media
    this.link.send({
      t: 'media.load',
      sessionId: media.id,
      url: this.link.localUrl(request.url),
      mime: request.mime,
      kind: request.kind,
      title: request.title,
      startSec: request.seekable && !request.live ? media.status.positionSec : 0,
      autoplay: media.wantPlaying,
      subtitles: (request.subtitles ?? []).map(s => ({
        url: this.link.localUrl(s.url),
        label: s.label,
        ...(s.language === undefined ? {} : { language: s.language }),
      })),
      activeSubtitle: media.subtitle,
    })
  }

  private mediaState(media: ActiveMedia, m: Extract<ReceiverToServer, { t: 'media.state' }>, resumed: boolean): void {
    media.heard = true
    const status: PlaybackStatus = {
      state: m.state,
      positionSec: m.positionSec,
      durationSec: media.request.live ? null : (m.durationSec ?? media.request.durationSec ?? null),
      at: Date.now(),
    }
    if (m.state === 'error') {
      const error = m.error || `${this.link.name} could not play this file.`
      if (media.pending) {
        this.active = null
        this.settle(media, new FarscreenError('rejected', error))
        return
      }
      status.error = error
    }
    media.status = status
    if (resumed && m.state === 'playing' && !media.wantPlaying) {
      this.link.send({ t: 'media.pause', sessionId: media.id }) // asked for while the page was away
    } else if (resumed && m.state === 'paused' && media.wantPlaying) {
      this.link.send({ t: 'media.play', sessionId: media.id })
    } else if (m.state === 'playing' || m.state === 'paused') {
      media.wantPlaying = m.state === 'playing' // the person may use the buttons on the page
    }
    this.emit('playback', { ...status })
    if (m.state !== 'loading' && m.state !== 'idle') this.settle(media)
  }

  private settle(media: ActiveMedia, error?: Error): void {
    const { pending } = media
    if (!pending) return
    media.pending = null
    clearTimeout(pending.timer)
    if (error) pending.reject(error)
    else pending.resolve()
  }

  /** Forgets the active content without telling the page. */
  private drop(code: 'cancelled' | 'closed', reason: string): void {
    const { active } = this
    this.active = null
    this.stopResumeTimer()
    if (active?.kind === 'media') this.settle(active, new FarscreenError(code, reason))
  }

  private finish(byReceiver: boolean, reason: string): void {
    if (this.ended) return
    this.ended = true
    this.drop(byReceiver ? 'closed' : 'cancelled', reason)
    this.link.released(this)
    this.emit('closed', { byReceiver, reason })
  }

  private stopResumeTimer(): void {
    if (this.resumeTimer) clearTimeout(this.resumeTimer)
    this.resumeTimer = null
  }

  private assertUsable(): void {
    if (this.ended) throw new FarscreenError('closed', `The connection to ${this.link.name} is closed.`)
  }

  private media(): ActiveMedia {
    this.assertUsable()
    if (this.active?.kind !== 'media') throw new FarscreenError('invalid', 'Nothing is playing.')
    return this.active
  }
}

/** Position now, extrapolated while playing. */
function position(status: PlaybackStatus): number {
  if (status.state !== 'playing') return status.positionSec
  const p = status.positionSec + Math.max(0, Date.now() - status.at) / 1000
  return status.durationSec === null ? p : Math.min(p, status.durationSec)
}
