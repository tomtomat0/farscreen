/** Display and window captures, shared by every pipeline that wants the same source. */
import { DESKTOP_FIRST_FRAME_MS } from './budgets.ts'
import { openDisplayMedia, stopStream } from './display-media.ts'
import { LatestFrame } from './frame-source.ts'
import type { ScaledFrames } from './frame-source.ts'
import type { Size } from './geometry.ts'
import { readFrames } from './insertable.ts'
import { EngineError, Serial, log, sleep } from './util.ts'

export interface DesktopUser {
  fps: number
  /** The source is gone for good. */
  onEnded(reason: string): void
}

const NO_WINDOW_PICTURE = 'This window is not showing a picture right now. If it is minimised, restore it and try again.'
const NO_DISPLAY_PICTURE = 'The display is not delivering a picture.'

/** A scaled copy of the capture, shared by the pipelines that need the same size. */
interface Variant {
  size: Size
  frames: LatestFrame
  users: number
  track: MediaStreamTrack | null
}

class DesktopCapture {
  readonly frames = new LatestFrame()
  readonly sourceId: string
  private readonly users = new Set<DesktopUser>()
  private readonly turn = new Serial()
  private readonly variants = new Map<string, Variant>()
  private readonly onClosed: () => void
  private stream: MediaStream | null = null
  private openedFps = 0
  private closed = false

  constructor(sourceId: string, onClosed: () => void) {
    this.sourceId = sourceId
    this.onClosed = onClosed
    this.frames.scaled = size => this.scaled(size)
  }

  private get isDisplay(): boolean {
    return this.sourceId.startsWith('screen:')
  }

  async add(user: DesktopUser): Promise<void> {
    this.users.add(user)
    try {
      await this.turn.run(async () => {
        if (this.closed) throw new EngineError(this.goneText())
        // The rate cannot be raised on an open capture, so a faster consumer means reopening.
        const fps = this.neededFps()
        if (!this.stream || fps > this.openedFps) await this.open(fps)
      })
      const ok = await this.frames.first(DESKTOP_FIRST_FRAME_MS)
      if (this.closed) throw new EngineError(this.goneText())
      if (!ok) throw new EngineError(this.isDisplay ? NO_DISPLAY_PICTURE : NO_WINDOW_PICTURE)
    } catch (err) {
      this.remove(user)
      throw err
    }
  }

  remove(user: DesktopUser): void {
    this.users.delete(user)
    if (this.users.size === 0) this.close()
  }

  private neededFps(): number {
    let fps = 30
    for (const user of this.users) fps = Math.max(fps, user.fps)
    return Math.min(60, fps)
  }

  private async open(fps: number): Promise<void> {
    let stream: MediaStream
    try {
      stream = await openDisplayMedia(
        { sourceId: this.sourceId, audio: 'none' },
        // No size limits here: they would change the shape. Pipelines scale instead.
        { video: { frameRate: { ideal: fps, max: fps } }, audio: false },
      )
    } catch (err) {
      if (err instanceof EngineError) throw err
      log('warn', `capture of ${this.sourceId} failed`, err)
      throw new EngineError(this.goneText())
    }
    if (this.closed) {
      stopStream(stream)
      throw new EngineError('Cancelled.')
    }
    const old = this.stream
    this.stream = stream
    this.openedFps = fps
    stopStream(old)
    const track = stream.getVideoTracks()[0]!
    track.onended = () => {
      if (this.stream === stream) void this.recover()
    }
    void this.read(track, this.frames, () => this.stream === stream)
    for (const variant of this.variants.values()) void this.openVariant(variant)
  }

  private scaled(size: Size): ScaledFrames {
    const key = `${size.width}x${size.height}`
    let variant = this.variants.get(key)
    if (!variant) {
      variant = { size, frames: new LatestFrame(), users: 0, track: null }
      this.variants.set(key, variant)
      void this.openVariant(variant)
    }
    const held = variant
    held.users++
    let released = false
    return {
      frames: held.frames,
      release: () => {
        if (released) return
        released = true
        if (--held.users > 0) return
        if (this.variants.get(key) === held) this.variants.delete(key)
        held.track?.stop()
        held.track = null
        held.frames.clear()
      },
    }
  }

  private async openVariant(variant: Variant): Promise<void> {
    const source = this.stream?.getVideoTracks()[0]
    if (!source) return
    const track = source.clone()
    variant.track?.stop()
    variant.track = track
    try {
      const { width, height } = variant.size
      await track.applyConstraints({ width: { exact: width }, height: { exact: height } })
    } catch (err) {
      // Consumers scale by themselves as long as a variant has no frames.
      log('debug', 'capturer does not scale', err)
      track.stop()
      return
    }
    if (variant.track === track) void this.read(track, variant.frames, () => variant.track === track)
  }

  private async read(track: MediaStreamTrack, into: LatestFrame, wanted: () => boolean): Promise<void> {
    const reader = readFrames(track)
    try {
      for (;;) {
        const { value, done } = await reader.read()
        if (done) return
        if (this.closed || !wanted()) {
          value.close()
          void reader.cancel().catch(() => undefined)
          return
        }
        into.put(value)
      }
    } catch (err) {
      log('debug', `reading ${this.sourceId} stopped`, err)
    }
  }

  /**
   * A window's capture ends when the window closes. A display's capture may also end on a change
   * of resolution or graphics mode, so displays are given some time to come back; receivers keep
   * seeing the last picture meanwhile.
   */
  private async recover(): Promise<void> {
    this.stream = null
    for (const delay of this.isDisplay ? [300, 1000, 2000, 4000] : [200]) {
      await sleep(delay)
      if (this.closed) return
      try {
        await this.turn.run(async () => {
          if (!this.stream && !this.closed) await this.open(this.neededFps())
        })
        log('info', `capture of ${this.sourceId} recovered`)
        return
      } catch {
        // next attempt, or give up below
      }
    }
    if (this.closed) return
    const users = [...this.users]
    this.close()
    for (const user of users) user.onEnded(this.goneText())
  }

  private goneText(): string {
    return this.isDisplay
      ? 'The display is no longer available.'
      : 'The window is no longer available. It may have been closed.'
  }

  private close(): void {
    if (this.closed) return
    this.closed = true
    const stream = this.stream
    this.stream = null
    stopStream(stream)
    for (const variant of this.variants.values()) {
      variant.track?.stop()
      variant.track = null
      variant.frames.clear()
    }
    this.variants.clear()
    this.frames.clear()
    this.onClosed()
  }
}

const captures = new Map<string, DesktopCapture>()

export async function acquireDesktop(sourceId: string, user: DesktopUser): Promise<{ frames: LatestFrame; release(): void }> {
  let capture = captures.get(sourceId)
  if (!capture) {
    const created: DesktopCapture = new DesktopCapture(sourceId, () => {
      if (captures.get(sourceId) === created) captures.delete(sourceId)
    })
    captures.set(sourceId, created)
    capture = created
  }
  const held = capture
  await held.add(user)
  return { frames: held.frames, release: () => held.remove(user) }
}

/** Frames of a source that is being captured right now (for previews). */
export function activeFrames(sourceId: string): LatestFrame | null {
  return captures.get(sourceId)?.frames ?? null
}
