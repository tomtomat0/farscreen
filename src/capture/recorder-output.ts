/** MediaRecorder output: an endless fragmented MP4 or WebM stream, restartable at any time. */
import type { AudioParams, EngineOutput, RecorderChunkMeta, VideoParams } from '../shared/engine.ts'
import { RECORDER_START_MS } from './budgets.ts'
import { ChunkOrder } from './chunk-order.ts'
import { deferred } from './deferred.ts'
import { audioBitsPerSecond, mimeCandidates } from './formats.ts'
import type { FramePump } from './frame-pump.ts'
import type { Output, OutputInfo, Stats } from './output.ts'
import { EngineError, log, within } from './util.ts'

type RecorderSpec = Extract<EngineOutput, { kind: 'recorder' }>

export interface RecorderEvents {
  /** A new recorder run delivered its first bytes; `info()` is accurate from here on. */
  onInit(): void
  onChunk(meta: RecorderChunkMeta, data: Uint8Array): void
  onFatal(message: string): void
}

const FAILURE_WINDOW_MS = 30_000
const MAX_FAILURES = 4
const ENCODER_FAILED = 'The encoder stopped working. Try a lower quality setting.'

export class RecorderOutput implements Output {
  private readonly spec: RecorderSpec
  private readonly pump: FramePump | null
  private readonly audioTrack: MediaStreamTrack | null
  private readonly events: RecorderEvents
  private readonly order: ChunkOrder
  private readonly candidates: string[]
  private readonly started = deferred<void>()
  private video: VideoParams | null
  private audio: AudioParams | null
  private recorder: MediaRecorder | null = null
  private mimeType: string | undefined
  private awaitingInit = false
  private everDelivered = false
  private lastActivity = 0
  private failures: number[] = []
  private watchdog: ReturnType<typeof setInterval> | undefined
  private retry: ReturnType<typeof setTimeout> | undefined
  private closed = false
  private bytes = 0
  private statsAt = 0
  private statsFrames = 0

  constructor(
    spec: RecorderSpec,
    tracks: { pump: FramePump | null; audio: MediaStreamTrack | null },
    params: { video: VideoParams | null; audio: AudioParams | null },
    events: RecorderEvents,
  ) {
    this.spec = spec
    this.pump = tracks.pump
    this.video = params.video
    this.audio = params.audio
    this.events = events
    this.audioTrack = tracks.audio
    this.candidates = mimeCandidates(spec.container, spec.videoCodec, spec.audioCodec).filter(m =>
      MediaRecorder.isTypeSupported(m),
    )
    this.started.promise.catch(() => undefined)
    this.order = new ChunkOrder((meta, data) => {
      this.bytes += data.byteLength
      if (meta.init) {
        this.awaitingInit = false
        this.everDelivered = true
        this.events.onInit()
      }
      this.events.onChunk(meta, data)
      this.started.resolve()
    })
    if (this.pump) {
      this.pump.onDrift = () => {
        log('info', 'window size changed, restarting the recording at the new size')
        this.run(true)
      }
    }
  }

  async start(): Promise<void> {
    if (this.candidates.length === 0) throw new EngineError('This computer cannot encode the format the receiver needs.')
    this.statsAt = performance.now()
    this.run(false)
    this.watchdog = setInterval(() => this.checkAlive(), 1000)
    await within(this.started.promise, RECORDER_START_MS, ENCODER_FAILED)
  }

  /** A client attached and needs an init segment. Calls in quick succession share one restart. */
  restart(): void {
    if (this.closed || this.awaitingInit) return
    this.run(false)
  }

  reconfigure(video: VideoParams | null, audio: AudioParams | null): void {
    this.video = video
    this.audio = audio
    this.run(false)
  }

  info(): OutputInfo {
    return { mimeType: this.mimeType, width: this.pump?.size?.width, height: this.pump?.size?.height }
  }

  async stats(): Promise<Stats | null> {
    const now = performance.now()
    const seconds = (now - this.statsAt) / 1000
    if (seconds <= 0) return null
    const frames = this.pump?.emitted ?? 0
    const stats: Stats = { bitrateKbps: Math.round((this.bytes * 8) / 1000 / seconds) }
    if (this.pump?.size) {
      stats.width = this.pump.size.width
      stats.height = this.pump.size.height
      stats.fps = Math.round((frames - this.statsFrames) / seconds)
    }
    this.statsAt = now
    this.statsFrames = frames
    this.bytes = 0
    return stats
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    clearInterval(this.watchdog)
    clearTimeout(this.retry)
    this.order.close()
    this.detach()
    if (this.pump) this.pump.onDrift = null
    this.started.reject(new EngineError('Cancelled.'))
  }

  /** Drops the running recorder without waiting for its last data, which nobody wants any more. */
  private detach(): void {
    const old = this.recorder
    this.recorder = null
    if (!old) return
    old.ondataavailable = old.onstop = old.onerror = old.onstart = null
    if (old.state !== 'inactive') old.stop()
  }

  private run(relayout: boolean): void {
    if (this.closed) return
    clearTimeout(this.retry)
    this.detach()
    if (relayout) this.pump?.relayout()
    const generation = this.order.begin()
    this.awaitingInit = true
    this.lastActivity = performance.now()
    const options: MediaRecorderOptions & { videoKeyFrameIntervalDuration?: number } = { mimeType: this.candidates[0] }
    if (this.spec.videoCodec) {
      options.videoBitsPerSecond = (this.video?.bitrateKbps ?? 300) * 1000
      options.videoKeyFrameIntervalDuration = this.spec.keyFrameIntervalMs
    }
    if (this.spec.audioCodec) {
      options.audioBitsPerSecond = audioBitsPerSecond(this.spec.audioCodec, this.audio?.bitrateKbps ?? 96)
    }
    try {
      // The pump hands out a new track for every layout.
      const tracks = [this.pump?.track, this.audioTrack].filter(t => t != null)
      const recorder = new MediaRecorder(new MediaStream(tracks), options)
      this.recorder = recorder
      recorder.ondataavailable = event => {
        this.lastActivity = performance.now()
        if (event.data.size === 0) return
        this.mimeType = recorder.mimeType || options.mimeType
        this.order.push(generation, () => event.data.arrayBuffer())
      }
      recorder.onerror = event => this.fail((event as Event & { error?: unknown }).error ?? 'recorder error')
      recorder.onstop = () => this.fail('recorder stopped by itself')
      recorder.start(this.spec.timesliceMs)
    } catch (err) {
      this.fail(err)
    }
  }

  private checkAlive(): void {
    if (!this.recorder) return
    const limit = Math.max(6000, this.spec.keyFrameIntervalMs * 4, this.spec.timesliceMs * 4)
    if (performance.now() - this.lastActivity > limit) this.fail('recorder delivers no data')
  }

  private fail(err: unknown): void {
    if (this.closed) return
    log('warn', `recorder (${this.candidates[0]}) failed`, err)
    this.detach()
    const now = performance.now()
    this.failures = this.failures.filter(t => now - t < FAILURE_WINDOW_MS)
    this.failures.push(now)
    // An encoder that never worked may accept another profile of the same codec.
    if (!this.everDelivered && this.candidates.length > 1) this.candidates.shift()
    else if (this.failures.length >= MAX_FAILURES) {
      this.started.reject(new EngineError(ENCODER_FAILED))
      if (this.everDelivered) this.events.onFatal(ENCODER_FAILED)
      return
    }
    this.retry = setTimeout(() => this.run(false), 250)
  }
}
