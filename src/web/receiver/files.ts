/** Plays a file (video, audio or picture) and reports its progress. */
import type { PlaybackState } from '../../shared/model.ts'
import type { ServerToReceiver } from '../../shared/web.ts'

export type MediaLoad = Extract<ServerToReceiver, { t: 'media.load' }>

export interface FileHandlers {
  state(state: PlaybackState, positionSec: number, durationSec: number | null, error?: string): void
  /** Start the <video>; the page deals with browsers that refuse to play unasked. */
  play(): void
}

const VIDEO_EVENTS = [
  'loadedmetadata', 'canplay', 'playing', 'pause', 'waiting', 'seeked', 'ended', 'error', 'durationchange',
] as const

export class FilePlayer {
  readonly load: MediaLoad
  state: PlaybackState = 'loading'
  private readonly video: HTMLVideoElement
  private readonly image: HTMLImageElement
  private readonly handlers: FileHandlers
  private readonly timer: number
  private error = ''
  private started = false
  private closed = false
  private readonly onVideo = (e: Event): void => this.videoEvent(e.type)

  constructor(load: MediaLoad, video: HTMLVideoElement, image: HTMLImageElement, handlers: FileHandlers) {
    this.load = load
    this.video = video
    this.image = image
    this.handlers = handlers
    this.timer = window.setInterval(() => {
      if (this.state === 'playing' || this.state === 'buffering' || this.state === 'loading') this.report()
    }, 1000)
    if (load.kind === 'image') this.showImage()
    else this.startVideo()
    this.report()
  }

  get seekable(): boolean {
    return this.load.kind !== 'image' && isFinite(this.video.duration) && this.video.duration > 0
  }

  play(): void {
    if (this.load.kind === 'image') return this.change('playing')
    this.handlers.play()
  }

  pause(): void {
    if (this.load.kind === 'image') this.change('paused')
    else this.video.pause()
  }

  seek(positionSec: number): void {
    if (this.load.kind === 'image') return
    try {
      const end = isFinite(this.video.duration) ? this.video.duration : positionSec
      this.video.currentTime = Math.max(0, Math.min(positionSec, end))
    } catch {
      // not seekable yet
    }
    this.report()
  }

  subtitle(index: number | null): void {
    const tracks = this.video.textTracks
    for (let i = 0; i < tracks.length; i++) tracks[i]!.mode = i === index ? 'showing' : 'disabled'
  }

  /** Tells the computer the current state again (after a reconnect). */
  report(): void {
    if (this.closed) return
    const v = this.video
    const isImage = this.load.kind === 'image'
    const duration = !isImage && isFinite(v.duration) && v.duration > 0 ? v.duration : null
    const position = isImage ? 0 : this.started ? v.currentTime || 0 : this.load.startSec
    this.handlers.state(this.state, position, duration, this.state === 'error' ? this.error : undefined)
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    window.clearInterval(this.timer)
    if (this.load.kind === 'image') {
      this.image.onload = this.image.onerror = null
      this.image.removeAttribute('src')
      return
    }
    for (const name of VIDEO_EVENTS) this.video.removeEventListener(name, this.onVideo)
    while (this.video.firstChild) this.video.removeChild(this.video.firstChild)
    this.video.pause()
    this.video.removeAttribute('src')
    this.video.load() // frees the decoder and the download
  }

  private showImage(): void {
    this.image.onload = () => this.change('playing')
    this.image.onerror = () => this.fail('This picture could not be shown.')
    this.image.alt = this.load.title
    this.image.src = this.load.url
  }

  private startVideo(): void {
    const load = this.load
    const video = this.video
    for (const name of VIDEO_EVENTS) video.addEventListener(name, this.onVideo)
    if (/^https?:/.test(load.url)) video.crossOrigin = 'anonymous'
    else video.removeAttribute('crossorigin')
    load.subtitles.forEach((s, i) => {
      const track = document.createElement('track')
      track.kind = 'subtitles'
      track.label = s.label
      if (s.language) track.srclang = s.language
      track.src = s.url
      if (i === load.activeSubtitle) track.default = true
      video.appendChild(track)
    })
    video.preload = 'auto'
    video.src = load.url
    this.subtitle(load.activeSubtitle)
  }

  private videoEvent(type: string): void {
    if (this.closed) return
    const v = this.video
    switch (type) {
      case 'loadedmetadata':
        if (this.load.startSec > 0 && (!isFinite(v.duration) || this.load.startSec < v.duration)) {
          try {
            v.currentTime = this.load.startSec
          } catch {
            // starts from the beginning instead
          }
        }
        this.started = true
        this.subtitle(this.load.activeSubtitle)
        if (this.load.autoplay) this.handlers.play()
        else this.change('paused')
        return
      case 'playing':
        return this.change('playing')
      case 'waiting':
        return this.change(this.state === 'loading' ? 'loading' : 'buffering')
      case 'canplay':
        if (this.state === 'buffering' && !v.paused) this.change('playing')
        return
      case 'pause':
        if (!v.ended && this.state !== 'error') this.change('paused')
        return
      case 'ended':
        return this.change('ended')
      case 'error':
        return this.fail(describe(v.error))
      default:
        this.report()
    }
  }

  private fail(message: string): void {
    this.error = message
    this.change('error')
  }

  private change(state: PlaybackState): void {
    this.state = state
    this.report()
  }
}

function describe(error: MediaError | null): string {
  if (error && error.code === 2) return 'The connection broke while loading the file.'
  if (error && (error.code === 3 || error.code === 4)) return 'This screen cannot play this file format.'
  return 'The file could not be played.'
}
