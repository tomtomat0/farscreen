/**
 * Media files played by a hidden <video> element, shared by pipelines with the same URL. A new
 * player waits on its first picture until main sends 'play': main only does so once the receiver
 * is ready, and seeks first when the file is to continue somewhere else.
 */
import type { PlayerAction, PlayerState } from '../shared/engine.ts'
import { audioHub } from './audio.ts'
import { PLAYER_FIRST_FRAME_MS, PLAYER_OPEN_MS } from './budgets.ts'
import { LatestFrame } from './frame-source.ts'
import { EngineError, log, within } from './util.ts'

export interface PlayerUser {
  onPlayer(state: PlayerState): void
}

const REPORT_MS = 500

class MediaPlayer {
  readonly frames = new LatestFrame()
  readonly audio: GainNode
  private readonly video: HTMLVideoElement
  private readonly users = new Set<PlayerUser>()
  private readonly ready: Promise<void>
  private readonly timer: ReturnType<typeof setInterval>
  private readonly onClosed: () => void
  private closed = false
  private failed: string | null = null
  private last = ''
  private readonly hasVideo: boolean

  constructor(url: string, hasVideo: boolean, onClosed: () => void) {
    this.onClosed = onClosed
    this.hasVideo = hasVideo
    const video = document.createElement('video')
    this.video = video
    video.crossOrigin = 'anonymous' // otherwise frames and audio would be unreadable
    video.preload = 'auto'
    const ctx = audioHub.ctx
    this.audio = new GainNode(ctx, { channelCount: 2, channelCountMode: 'explicit' })
    // Routed into the graph only, so nothing is heard on this computer.
    new MediaElementAudioSourceNode(ctx, { mediaElement: video }).connect(this.audio)

    for (const event of ['play', 'playing', 'pause', 'waiting', 'seeked', 'ended', 'durationchange'] as const) {
      video.addEventListener(event, () => this.report())
    }
    this.ready = new Promise<void>((resolve, reject) => {
      video.addEventListener(hasVideo ? 'loadeddata' : 'loadedmetadata', () => resolve(), { once: true })
      video.addEventListener('error', () => {
        if (this.closed) return
        this.failed = describe(video.error)
        log('warn', `player error ${video.error?.code}: ${video.error?.message}`)
        this.report()
        reject(new EngineError(this.failed))
      })
    })
    this.ready.catch(() => undefined)
    if (hasVideo) {
      // A paused element presents no frames, so its picture is taken by hand.
      video.addEventListener('loadeddata', () => this.grab(), { once: true })
      video.addEventListener('seeked', () => {
        if (video.paused) this.grab()
      })
      this.watchFrames()
    }
    video.src = url // preload: loading begins, playing does not
    this.timer = setInterval(() => {
      if (!video.paused) this.report()
    }, REPORT_MS)
  }

  async add(user: PlayerUser): Promise<void> {
    this.users.add(user)
    try {
      await within(this.ready, PLAYER_OPEN_MS, 'The file took too long to open.')
      if (this.hasVideo) await this.frames.first(PLAYER_FIRST_FRAME_MS) // usually just a few milliseconds more
      if (this.closed) throw new EngineError('Cancelled.')
    } catch (err) {
      this.remove(user)
      throw err
    }
    user.onPlayer(this.state())
  }

  remove(user: PlayerUser): void {
    this.users.delete(user)
    if (this.users.size > 0 || this.closed) return
    this.closed = true
    clearInterval(this.timer)
    this.video.pause()
    this.video.removeAttribute('src')
    this.video.load() // releases the decoder and the HTTP connection
    this.audio.disconnect()
    this.frames.clear()
    this.onClosed()
  }

  act(action: PlayerAction): void {
    const video = this.video
    if (action.action === 'pause') video.pause()
    else if (action.action === 'play') void video.play().catch(err => log('debug', 'play() refused', err))
    else {
      // Only seeks: whether it then plays is main's decision ('play' follows when the queue runs).
      const end = Number.isFinite(video.duration) ? video.duration : Number.MAX_SAFE_INTEGER
      video.currentTime = Math.min(end, Math.max(0, action.positionSec))
    }
    this.report()
  }

  private state(): PlayerState {
    const video = this.video
    const base = { positionSec: video.currentTime, durationSec: Number.isFinite(video.duration) ? video.duration : null }
    if (this.failed) return { ...base, state: 'error', error: this.failed }
    if (video.readyState < HTMLMediaElement.HAVE_METADATA) return { ...base, state: 'loading' }
    if (video.ended) return { ...base, state: 'ended' }
    if (video.paused) return { ...base, state: 'paused' }
    if (video.seeking || video.readyState < HTMLMediaElement.HAVE_FUTURE_DATA) return { ...base, state: 'buffering' }
    return { ...base, state: 'playing' }
  }

  private report(): void {
    if (this.closed) return
    const state = this.state()
    const key = JSON.stringify(state)
    if (key === this.last) return
    this.last = key
    for (const user of [...this.users]) user.onPlayer(state)
  }

  private grab(): void {
    if (this.closed) return
    try {
      this.frames.put(new VideoFrame(this.video, { timestamp: performance.now() * 1000 }))
    } catch (err) {
      log('debug', 'video frame not readable', err)
    }
  }

  private watchFrames(): void {
    const onFrame = (): void => {
      if (this.closed) return
      this.grab()
      this.video.requestVideoFrameCallback(onFrame)
    }
    this.video.requestVideoFrameCallback(onFrame)
  }
}

function describe(error: MediaError | null): string {
  if (error?.code === MediaError.MEDIA_ERR_NETWORK) return 'Reading the file was interrupted.'
  if (error?.code === MediaError.MEDIA_ERR_DECODE) return 'The file is damaged or uses a format that cannot be played.'
  return 'This file format cannot be played here.'
}

const players = new Map<string, MediaPlayer>()

export async function acquirePlayer(
  url: string,
  hasVideo: boolean,
  user: PlayerUser,
): Promise<{ frames: LatestFrame; audio: AudioNode; act(action: PlayerAction): void; release(): void }> {
  const key = `${hasVideo ? 'av' : 'a'} ${url}`
  let player = players.get(key)
  if (!player) {
    const created: MediaPlayer = new MediaPlayer(url, hasVideo, () => {
      if (players.get(key) === created) players.delete(key)
    })
    players.set(key, created)
    player = created
  }
  const held = player
  await held.add(user)
  return { frames: held.frames, audio: held.audio, act: action => held.act(action), release: () => held.remove(user) }
}
