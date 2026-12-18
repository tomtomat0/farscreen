/**
 * Feeds one consumer's video track at a steady pace. Screen capture only delivers frames when
 * something changes; encoders and receivers need a picture flowing all the time. The pump repeats
 * the newest frame when nothing new arrives, limits the frame rate, scales, adds the underscan
 * border, and on pause keeps repeating one frozen picture.
 */
import { frameSize } from './frame-source.ts'
import type { FrameSource, ScaledFrames } from './frame-source.ts'
import { layoutInside, outputSize, sizeDrifted } from './geometry.ts'
import type { Size } from './geometry.ts'
import { createVideoTrack } from './insertable.ts'
import type { VideoTrackGenerator } from './insertable.ts'
import { log } from './util.ts'

export interface PumpConfig {
  maxWidth: number
  maxHeight: number
  fps: number
  underscanPercent: number
  hint: 'detail' | 'motion'
  /**
   * 'constant': a frame every 1/fps and a fixed size, for recordings. 'live': new pictures leave
   * at once, unchanged ones are repeated slowly, and pictures without a border keep their size
   * (the WebRTC sender scales them).
   */
  pacing: 'constant' | 'live'
}

const LIVE_REPEAT_MS = 125
/** The first repeat comes sooner: encoders use it to sharpen the picture right after a change. */
const LIVE_FIRST_REPEAT_MS = 50
/** Black picture shown while there is no video source. */
const BLANK: Size = { width: 1280, height: 720 }
/** How long the encoder may refuse frames before we stop trusting the GPU. */
const STALL_MS = 700
/** How long a recording waits for a new source's first picture before showing black. */
const FIRST_PICTURE_MS = 1500
/** How long a window must keep its new size before a recording follows it. */
const DRIFT_SETTLE_MS = 1500

/**
 * Builds frames of one picture. Re-stamping a captured or memory-backed VideoFrame is not enough:
 * the copy keeps the original capture time internally and encoders drop it as a duplicate.
 */
interface Still {
  frame(timestamp: number): VideoFrame
}

export class FramePump {
  /** Replaced whenever a 'constant' output gets a new layout, see renewTrack(). */
  track: VideoTrackGenerator
  /** Size of the newest frame handed on; null before the first one. */
  size: Size | null = null
  emitted = 0
  /** `size` changed. */
  onResize: (() => void) | null = null
  /** The source settled on a very different size than a 'constant' output was made for. */
  onDrift: (() => void) | null = null

  private writer: WritableStreamDefaultWriter<VideoFrame>
  private config: PumpConfig
  private source: FrameSource | null = null
  private unsubscribe: (() => void) | null = null
  private locked: Size | null = null
  private driftTo: Size | null = null
  private driftSince = 0
  private driftTimer: ReturnType<typeof setTimeout> | undefined
  private frozen: VideoFrame | null = null
  private paused = false
  private dirty = true
  private pending = 0
  private queue: Promise<void> = Promise.resolve()
  private stalledSince = 0
  private software = false
  private stillVersion = 0
  private due = 0
  private timer: ReturnType<typeof setTimeout> | undefined
  private canvas: OffscreenCanvas | null = null
  private context: OffscreenCanvasRenderingContext2D | null = null
  /** Frames already scaled to `locked` by the capturer. */
  private variant: ScaledFrames | null = null
  private arrivedAt = 0
  private sourceSince = 0
  /** The current picture, ready to be stamped out again and again. */
  private still: Still | null = null
  private lastTimestamp = 0
  private closed = false

  constructor(config: PumpConfig) {
    this.config = config
    const { track, writer } = openTrack(config.hint)
    this.track = track
    this.writer = writer
  }

  start(): void {
    this.due = performance.now()
    this.arm()
  }

  setSource(source: FrameSource | null): void {
    if (this.source !== source) {
      this.dropVariant()
      this.unsubscribe?.()
      this.source = source
      this.sourceSince = performance.now()
      this.unsubscribe = source?.subscribe(this.onFrame) ?? null
    }
    this.forgetDrift()
    this.invalidate()
  }

  configure(config: PumpConfig): void {
    this.config = config
    this.track.contentHint = config.hint
    this.relayout()
  }

  /** Lets a 'constant' output take the size that suits the source now. Its `track` changes. */
  relayout(): void {
    if (this.config.pacing === 'constant' && !this.closed) this.renewTrack()
    this.locked = null
    this.dropVariant()
    this.forgetDrift()
    this.invalidate()
  }

  setPaused(paused: boolean): void {
    if (paused === this.paused || this.closed) return
    this.paused = paused
    this.frozen?.close()
    this.frozen = paused ? this.snapshot() : null
    this.invalidate()
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    clearTimeout(this.timer)
    this.forgetDrift()
    this.dropVariant()
    this.unsubscribe?.()
    this.unsubscribe = null
    this.source = null
    this.frozen?.close()
    this.frozen = null
    this.dropStill()
    this.track.stop()
    void this.writer.close().catch(() => undefined)
    this.canvas = null
    this.context = null
  }

  /**
   * Frames of the old size may still be travelling down the old track. A recorder started on the
   * same track would take its picture size from one of them, so it gets a track without a past.
   */
  private renewTrack(): void {
    this.track.stop()
    void this.writer.close().catch(() => undefined)
    const { track, writer } = openTrack(this.config.hint)
    this.track = track
    this.writer = writer
    this.size = null
  }

  private onFrame = (): void => {
    this.arrivedAt = performance.now()
    if (!this.paused) this.invalidate()
  }

  private invalidate(): void {
    this.dirty = true
    if (this.config.pacing === 'live' && this.due > 0) this.arm()
  }

  private get interval(): number {
    return 1000 / Math.max(1, this.config.fps)
  }

  private arm(): void {
    if (this.closed) return
    clearTimeout(this.timer)
    let offset = 0
    if (this.config.pacing === 'live') {
      // The source often runs at exactly our rate; tolerate its jitter instead of slipping a frame.
      const repeat = this.still ? LIVE_REPEAT_MS : LIVE_FIRST_REPEAT_MS
      offset = this.dirty ? -this.interval / 4 : Math.max(0, repeat - this.interval)
    }
    this.timer = setTimeout(this.tick, Math.max(0, this.due + offset - performance.now()))
  }

  private tick = (): void => {
    if (this.closed) return
    const now = performance.now()
    this.emit(now)
    // Advance from the planned time, so timer lateness does not add up to a lower frame rate.
    const earliest = this.config.pacing === 'live' ? now + this.interval * 0.75 : now - this.interval / 2
    this.due = Math.max(this.due + this.interval, earliest)
    this.arm()
  }

  private emit(now: number): void {
    if (this.pending > 2) {
      // The encoder is behind: skipping beats queueing.
      this.stalledSince ||= now
      if (now - this.stalledSince > STALL_MS) this.leaveGpu()
      return
    }
    this.stalledSince = 0
    const { writer } = this
    const frame = this.paused ? this.frozen : (this.source?.latest ?? null)
    // A recording takes its size from its first frame, so that must not be a black placeholder.
    if (!frame && this.source && !this.locked && this.config.pacing === 'constant' && now - this.sourceSince < FIRST_PICTURE_MS) return
    const timestamp = Math.max(this.lastTimestamp + 1, Math.round(now * 1000))
    let made: VideoFrame | Promise<VideoFrame>
    const wasDirty = this.dirty
    this.dirty = false
    try {
      made = !wasDirty && this.still ? this.still.frame(timestamp) : this.render(frame, timestamp)
    } catch {
      this.dirty = true
      return // the source is being torn down and closed its frame; the next tick recovers
    }
    this.lastTimestamp = timestamp
    this.pending++
    if (made instanceof Promise) made.catch(() => undefined)
    // Copies finish a little later than clones; the queue keeps frames in order.
    this.queue = this.queue
      .then(async () => {
        const output = await made
        if (writer !== this.writer || this.closed) return output.close()
        this.emitted++
        this.noteSize(frameSize(output))
        await writer.write(output).catch(() => output.close())
      })
      .catch(() => undefined)
      .finally(() => this.pending--)
  }

  private noteSize(size: Size): void {
    if (this.size?.width === size.width && this.size.height === size.height) return
    this.size = size
    this.onResize?.()
  }

  private render(frame: VideoFrame | null, timestamp: number): Promise<VideoFrame> {
    const { maxWidth, maxHeight, underscanPercent, pacing } = this.config
    this.dropStill()
    const unscaled = frame !== null && pacing === 'live' && underscanPercent <= 0
    const source = frame ? frameSize(frame) : BLANK
    let output = unscaled ? source : outputSize(source, { width: maxWidth, height: maxHeight })
    if (pacing === 'constant') {
      if (frame) {
        const ideal = output
        output = this.locked ??= ideal
        this.checkDrift(output, ideal)
      } else if (this.locked) output = this.locked
    }
    if (frame && underscanPercent <= 0) {
      if (canCopy(frame, output)) return this.copy(frame, output, timestamp)
      const scaled = pacing === 'constant' && !this.paused ? this.scaledFrame(frame, output) : null
      if (scaled) return this.copy(scaled, output, timestamp)
    }
    return this.draw(frame, source, output, timestamp)
  }

  /** The capturer's own scaled version of `frame`, if it is there already. */
  private scaledFrame(frame: VideoFrame, output: Size): VideoFrame | null {
    this.variant ??= this.source?.scaled?.(output) ?? null
    const scaled = this.variant?.frames.latest
    if (!scaled || !canCopy(scaled, output)) return null
    if (scaled.timestamp < frame.timestamp) {
      // A moment behind is fine, and the next tick looks again. Much longer means that the last
      // picture never came in this size, and receivers must not be left with an older one.
      if (performance.now() - this.arrivedAt > 100) return null
      this.dirty = true
    }
    return scaled
  }

  private dropVariant(): void {
    this.variant?.release()
    this.variant = null
  }

  /** Puts a picture into our own memory, from where it can be repeated at no cost. */
  private async copy(frame: VideoFrame, size: Size, timestamp: number): Promise<VideoFrame> {
    const held = frame.clone()
    const version = this.stillVersion
    try {
      const rect = { x: held.visibleRect!.x, y: held.visibleRect!.y, width: size.width, height: size.height }
      const buffer = new Uint8Array(held.allocationSize({ rect }))
      const layout = await held.copyTo(buffer, { rect })
      const init = {
        format: held.format!,
        codedWidth: size.width,
        codedHeight: size.height,
        layout,
        colorSpace: held.colorSpace,
      }
      const still: Still = {
        frame: time => new VideoFrame(buffer, { ...init, timestamp: time }),
      }
      // Otherwise a newer picture is already on its way; this one is still shown once.
      if (version === this.stillVersion) this.still = still
      return still.frame(timestamp)
    } finally {
      held.close()
    }
  }

  private async draw(frame: VideoFrame | null, source: Size, output: Size, timestamp: number): Promise<VideoFrame> {
    if (!this.canvas || !this.context || this.canvas.width !== output.width || this.canvas.height !== output.height) {
      this.canvas = new OffscreenCanvas(output.width, output.height)
      this.context = this.canvas.getContext('2d', { alpha: false, willReadFrequently: this.software })!
    }
    const { context } = this
    context.imageSmoothingQuality = this.software ? 'low' : 'high'
    context.fillStyle = '#000'
    context.fillRect(0, 0, output.width, output.height)
    if (frame) {
      const { x, y, width, height } = layoutInside(source, output, this.config.underscanPercent)
      context.drawImage(frame, x, y, width, height)
    }
    const drawn = new VideoFrame(this.canvas, { timestamp, alpha: 'discard' })
    try {
      return await this.copy(drawn, output, timestamp)
    } finally {
      drawn.close()
    }
  }

  /** Some graphics drivers take seconds to hand a drawn picture back; the CPU is predictable. */
  private leaveGpu(): void {
    this.stalledSince = 0
    if (this.software || !this.canvas) return
    log('warn', 'reading pictures back from the GPU stalls, scaling on the CPU from now on')
    this.software = true
    this.canvas = null
    this.context = null
    this.dirty = true
  }

  private dropStill(): void {
    this.stillVersion++
    this.still = null
  }

  private forgetDrift(): void {
    clearTimeout(this.driftTimer)
    this.driftTo = null
  }

  private checkDrift(current: Size, ideal: Size): void {
    clearTimeout(this.driftTimer)
    if (this.paused || !sizeDrifted(current, ideal)) {
      this.driftTo = null
      return
    }
    const now = performance.now()
    // Every change of size restarts the wait; the timer covers windows that then stay still.
    if (this.driftTo?.width !== ideal.width || this.driftTo.height !== ideal.height) {
      this.driftTo = ideal
      this.driftSince = now
    }
    this.driftTimer = setTimeout(() => {
      this.driftTo = null
      if (!this.closed && !this.paused) this.onDrift?.()
    }, Math.max(0, this.driftSince + DRIFT_SETTLE_MS - now))
  }

  /** Copies the current picture so that holding it does not pin one of the capturer's few buffers. */
  private snapshot(): VideoFrame | null {
    const frame = this.source?.latest
    if (!frame) return null
    try {
      const { width, height } = frameSize(frame)
      const copy = new OffscreenCanvas(width, height)
      copy.getContext('2d', { alpha: false })!.drawImage(frame, 0, 0)
      return new VideoFrame(copy, { timestamp: 0, alpha: 'discard' })
    } catch {
      return null
    }
  }
}

function openTrack(hint: string): { track: VideoTrackGenerator; writer: WritableStreamDefaultWriter<VideoFrame> } {
  const track = createVideoTrack()
  track.contentHint = hint
  const writer = track.writable.getWriter()
  writer.closed.catch(() => undefined)
  return { track, writer }
}

/** Same size as the output, up to the odd line that even sizes cost, in a layout we can copy. */
function canCopy(frame: VideoFrame, output: Size): boolean {
  if (frame.format !== 'I420' && frame.format !== 'NV12') return false
  const { visibleRect, displayWidth, displayHeight } = frame
  if (!visibleRect || visibleRect.width !== displayWidth || visibleRect.height !== displayHeight) return false
  if (output.width % 2 !== 0 || output.height % 2 !== 0) return false
  const dw = displayWidth - output.width
  const dh = displayHeight - output.height
  return dw >= 0 && dw < 2 && dh >= 0 && dh < 2
}
