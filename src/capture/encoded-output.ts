/**
 * WebCodecs H.264 output for screen mirroring: realtime-mode VideoEncoder fed by the frame pump
 * ('constant' pacing, so a still screen still produces frames). Sends the avcC configuration
 * whenever it changes or a key frame is requested, then AVCC (length-prefixed) access units.
 */
import type { EncodedChunkMeta, EngineOutput, VideoParams } from '../shared/engine.ts'
import { RECORDER_START_MS } from './budgets.ts'
import { deferred } from './deferred.ts'
import type { FramePump } from './frame-pump.ts'
import { readFrames } from './insertable.ts'
import type { Output, OutputInfo, Stats } from './output.ts'
import { EngineError, log, within } from './util.ts'

type EncodedSpec = Extract<EngineOutput, { kind: 'encoded' }>

export interface EncodedEvents {
  onChunk(meta: EncodedChunkMeta, data: Uint8Array): void
  onFatal(message: string): void
}

/** High, Main and Constrained Baseline at level 4.0 (1080p30); the first one the encoder takes wins. */
const PROFILES = ['avc1.640028', 'avc1.4D0028', 'avc1.42E028']
const FAILED = 'The video encoder could not be started.'
const MAX_FAILURES = 4
/** Frames waiting in the encoder before new ones are dropped instead. */
const MAX_QUEUE = 3

export async function canEncodeH264(): Promise<boolean> {
  if (typeof VideoEncoder === 'undefined') return false
  for (const codec of PROFILES) {
    const { supported } = await VideoEncoder.isConfigSupported({ codec, width: 1280, height: 720, latencyMode: 'realtime', avc: { format: 'avc' } }).catch(
      () => ({ supported: false }),
    )
    if (supported) return true
  }
  return false
}

export class EncodedOutput implements Output {
  private readonly spec: EncodedSpec
  private readonly pump: FramePump
  private readonly events: EncodedEvents
  private readonly started = deferred<void>()
  private video: VideoParams | null
  private encoder: VideoEncoder | null = null
  private codec = PROFILES[0]
  private configured: { width: number; height: number } | null = null
  private reader: ReadableStreamDefaultReader<VideoFrame> | null = null
  private readerTrack: MediaStreamTrack | null = null
  private wantKey = true
  private lastKeyAt = 0
  /** The encoder's current avcC record, and whether it must go out before the next key frame. */
  private config: Uint8Array | null = null
  private resendConfig = true
  private everDelivered = false
  private failures = 0
  private closed = false
  private bytes = 0
  private frames = 0
  private statsAt = 0

  constructor(spec: EncodedSpec, pump: FramePump, video: VideoParams | null, events: EncodedEvents) {
    this.spec = spec
    this.pump = pump
    this.video = video
    this.events = events
    this.started.promise.catch(() => undefined)
    pump.onDrift = () => {
      log('info', 'the source changed its shape, mirroring at the new size')
      pump.relayout()
      this.attach()
    }
  }

  async start(): Promise<void> {
    this.statsAt = performance.now()
    this.attach()
    await within(this.started.promise, RECORDER_START_MS, FAILED)
  }

  /** The next frame is a key frame, with the configuration sent again before it. */
  requestKeyFrame(): void {
    this.wantKey = true
    this.resendConfig = true
  }

  reconfigure(video: VideoParams | null): void {
    this.video = video
    // configure() renewed the pump's track; a bitrate change takes a new encoder configuration.
    this.configured = null
    this.attach()
  }

  info(): OutputInfo {
    return { mimeType: `video/avc; codecs="${this.codec}"`, width: this.configured?.width, height: this.configured?.height }
  }

  async stats(): Promise<Stats | null> {
    const now = performance.now()
    const seconds = (now - this.statsAt) / 1000
    if (seconds <= 0) return null
    const stats: Stats = { bitrateKbps: Math.round((this.bytes * 8) / 1000 / seconds), fps: Math.round(this.frames / seconds) }
    if (this.configured) {
      stats.width = this.configured.width
      stats.height = this.configured.height
    }
    this.statsAt = now
    this.bytes = 0
    this.frames = 0
    return stats
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.pump.onDrift = null
    this.detach()
    this.closeEncoder()
    this.started.reject(new EngineError('Cancelled.'))
  }

  // -- frames in --------------------------------------------------------------------------------

  /** Reads the pump's current track (it is replaced on every new layout). */
  private attach(): void {
    if (this.closed || this.readerTrack === this.pump.track) return
    this.detach()
    const track = this.pump.track
    const reader = readFrames(track)
    this.reader = reader
    this.readerTrack = track
    void this.pull(reader)
  }

  private detach(): void {
    const reader = this.reader
    this.reader = null
    this.readerTrack = null
    void reader?.cancel().catch(() => undefined)
  }

  private async pull(reader: ReadableStreamDefaultReader<VideoFrame>): Promise<void> {
    while (this.reader === reader && !this.closed) {
      const { value: frame, done } = await reader.read().catch(() => ({ value: undefined, done: true }))
      if (done || !frame) return
      try {
        if (this.reader === reader) this.encode(frame)
      } catch (err) {
        this.fail(err)
      } finally {
        frame.close()
      }
    }
  }

  private encode(frame: VideoFrame): void {
    const width = frame.displayWidth & ~1
    const height = frame.displayHeight & ~1
    if (!this.encoder || this.encoder.state !== 'configured' || this.configured?.width !== width || this.configured.height !== height) {
      this.configure(width, height)
    }
    const encoder = this.encoder!
    if (encoder.encodeQueueSize > MAX_QUEUE) {
      // Behind: skip this picture and make the next one stand on its own.
      this.wantKey = true
      return
    }
    const now = performance.now()
    const keyFrame = this.wantKey || now - this.lastKeyAt >= this.spec.keyFrameIntervalMs
    if (keyFrame) {
      this.wantKey = false
      this.lastKeyAt = now
    }
    encoder.encode(frame, { keyFrame })
  }

  // -- encoder ------------------------------------------------------------------------------------

  private configure(width: number, height: number): void {
    this.closeEncoder()
    const fps = this.video?.maxFps ?? 30
    const encoder = new VideoEncoder({
      output: (chunk, metadata) => this.onOutput(chunk, metadata, encoder),
      error: err => this.fail(err),
    })
    encoder.configure({
      codec: this.codec,
      width,
      height,
      bitrate: (this.video?.bitrateKbps ?? 2000) * 1000,
      framerate: fps,
      latencyMode: 'realtime',
      bitrateMode: 'variable',
      avc: { format: 'avc' },
      hardwareAcceleration: 'no-preference',
    })
    this.encoder = encoder
    this.configured = { width, height }
    this.wantKey = true
    this.config = null
    this.resendConfig = true
  }

  private closeEncoder(): void {
    const encoder = this.encoder
    this.encoder = null
    if (encoder && encoder.state !== 'closed') encoder.close()
  }

  private onOutput(chunk: EncodedVideoChunk, metadata: EncodedVideoChunkMetadata | undefined, encoder: VideoEncoder): void {
    if (this.closed || encoder !== this.encoder || !this.configured) return
    const { width, height } = this.configured
    const captureMs = performance.timeOrigin + chunk.timestamp / 1000
    const encodedMs = performance.timeOrigin + performance.now()
    const description = metadata?.decoderConfig?.description
    if (description) {
      const next = toBytes(description)
      if (!this.config || !sameBytes(this.config, next)) this.resendConfig = true
      this.config = next
    }
    if (!this.config) return // nothing a receiver could decode yet
    if (chunk.type === 'key' && this.resendConfig) {
      this.resendConfig = false
      this.events.onChunk({ kind: 'config', key: true, captureMs, encodedMs, width, height }, this.config.slice())
    }
    const data = new Uint8Array(chunk.byteLength)
    chunk.copyTo(data)
    this.bytes += data.byteLength
    this.frames++
    this.events.onChunk({ kind: 'video', key: chunk.type === 'key', captureMs, encodedMs, width, height }, data)
    this.everDelivered = true
    this.started.resolve()
  }

  private fail(err: unknown): void {
    if (this.closed) return
    log('warn', `video encoder (${this.codec}) failed`, err)
    this.closeEncoder()
    this.configured = null
    this.failures++
    // An encoder that never worked may accept another profile.
    if (!this.everDelivered && PROFILES.indexOf(this.codec) < PROFILES.length - 1) this.codec = PROFILES[PROFILES.indexOf(this.codec) + 1]
    if (this.failures >= MAX_FAILURES) {
      this.started.reject(new EngineError(FAILED))
      this.events.onFatal('The video encoder stopped working. Try a lower quality setting.')
    }
  }
}

function sameBytes(a: Uint8Array, b: Uint8Array): boolean {
  return a.length === b.length && a.every((v, i) => v === b[i])
}

function toBytes(source: AllowSharedBufferSource): Uint8Array {
  if (source instanceof ArrayBuffer) return new Uint8Array(source.slice(0))
  if (ArrayBuffer.isView(source)) return new Uint8Array(source.buffer.slice(source.byteOffset, source.byteOffset + source.byteLength) as ArrayBuffer)
  return new Uint8Array(source as ArrayBufferLike).slice()
}
