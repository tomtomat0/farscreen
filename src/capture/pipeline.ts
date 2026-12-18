/** One pipeline: an input lease, a steady video track and audio tap, and one output. */
import type {
  AudioParams, EncodedChunkMeta, EngineEvent, EngineInput, PcmBlockMeta, PipelineSpec, PipelineState, PlayerAction, RecorderChunkMeta,
  RtcSignal, VideoParams,
} from '../shared/engine.ts'
import { AudioTap } from './audio.ts'
import { EncodedOutput } from './encoded-output.ts'
import { FramePump } from './frame-pump.ts'
import type { PumpConfig } from './frame-pump.ts'
import { acquireInput } from './inputs.ts'
import type { InputLease } from './inputs.ts'
import type { Output } from './output.ts'
import { PcmOutput } from './pcm-output.ts'
import { RecorderOutput } from './recorder-output.ts'
import { RtcOutput } from './rtc-output.ts'
import { EngineError, Serial, friendlyError, log } from './util.ts'

export interface PipelineSink {
  event(event: EngineEvent): void
  chunk(pipelineId: string, meta: RecorderChunkMeta, data: Uint8Array): void
  pcm(pipelineId: string, meta: PcmBlockMeta, data: Uint8Array): void
  /** Only needed for 'encoded' outputs. */
  encoded?(pipelineId: string, meta: EncodedChunkMeta, data: Uint8Array): void
}

export interface PipelineChange {
  input?: EngineInput
  video?: VideoParams | null
  audio?: AudioParams | null
}

/** Identifies which input the callbacks of a lease belong to. */
interface Ticket {
  ended: string | null
}

const STATS_MS = 2000

export class Pipeline {
  readonly id: string
  private spec: PipelineSpec
  private readonly sink: PipelineSink
  private readonly onDead: () => void
  private readonly turn = new Serial()
  private lease: InputLease | null = null
  /** Ticket of the lease in use, and of the newest one (differs while switching). */
  private active: Ticket | null = null
  private newest: Ticket | null = null
  private pump: FramePump | null = null
  private tap: AudioTap | null = null
  private output: Output | null = null
  private paused = false
  private running = false
  private closed = false
  private statsTimer: ReturnType<typeof setInterval> | undefined

  constructor(spec: PipelineSpec, sink: PipelineSink, onDead: () => void) {
    this.id = spec.id
    this.spec = spec
    this.sink = sink
    this.onDead = onDead
  }

  start(): void {
    void this.turn.run(async () => {
      try {
        await this.build()
      } catch (err) {
        this.fail(err, 'The stream could not be started.')
      }
    })
  }

  update(change: PipelineChange): void {
    void this.turn.run(async () => {
      if (this.closed) return
      const spec = { ...this.spec }
      if (change.input !== undefined) spec.input = change.input
      if (change.video !== undefined) spec.video = change.video
      if (change.audio !== undefined) spec.audio = change.audio
      try {
        await this.apply(spec)
      } catch (err) {
        // Going on with the old source would show something the user switched away from.
        this.fail(err, 'The source could not be switched.')
      }
    })
  }

  setPaused(paused: boolean): void {
    if (this.closed || paused === this.paused) return
    this.paused = paused
    this.pump?.setPaused(paused)
    this.tap?.setPaused(paused)
    if (this.running) this.announce()
  }

  restartRecorder(): void {
    if (this.output instanceof RecorderOutput) this.output.restart()
  }

  keyFrame(): void {
    if (this.output instanceof EncodedOutput) this.output.requestKeyFrame()
  }

  rtcSignal(signal: RtcSignal): void {
    if (this.output instanceof RtcOutput) this.output.signal(signal)
  }

  /**
   * Waits for a start or switch in progress: main sends the actions for a new file right after
   * the update that brings it, and they must reach that file, not the one being replaced.
   */
  player(action: PlayerAction): void {
    void this.turn.run(async () => {
      if (!this.closed) this.lease?.player?.(action)
    })
  }

  stop(): void {
    if (this.closed) return
    this.closed = true
    clearInterval(this.statsTimer)
    this.output?.close()
    this.pump?.close()
    this.tap?.release()
    this.lease?.release()
    this.output = null
    this.pump = null
    this.tap = null
    this.lease = null
    this.onDead()
  }

  /** Whether this output carries the medium at all. Recordings keep the tracks they were made with. */
  private carries(spec: PipelineSpec, kind: 'video' | 'audio'): boolean {
    const { output } = spec
    if (output.kind === 'pcm') return kind === 'audio'
    if (output.kind === 'recorder') return (kind === 'video' ? output.videoCodec : output.audioCodec) !== null
    return spec[kind] !== null || (kind === 'video' ? this.pump !== null : this.tap !== null)
  }

  private async acquire(spec: PipelineSpec): Promise<{ lease: InputLease; ticket: Ticket }> {
    const ticket: Ticket = { ended: null }
    this.newest = ticket
    const lease = await acquireInput(
      spec.input,
      {
        fps: this.carries(spec, 'video') && spec.video ? spec.video.maxFps : null,
        audio:
          this.carries(spec, 'audio') && (spec.audio || spec.output.kind === 'pcm')
            ? { muteLocal: spec.audio?.muteLocal ?? false }
            : null,
      },
      {
        onEnded: reason => {
          ticket.ended = reason
          if (this.active === ticket && this.newest === ticket) this.end(reason)
        },
        onPlayer: state => {
          if (this.newest === ticket && !this.closed) this.sink.event({ ev: 'player', pipelineId: this.id, state })
        },
      },
    )
    if (this.closed) {
      lease.release()
      throw new EngineError('Cancelled.')
    }
    return { lease, ticket }
  }

  private async build(): Promise<void> {
    const { spec } = this
    if (this.closed) return
    const { lease, ticket } = await this.acquire(spec)
    this.lease = lease
    this.active = ticket

    if (this.carries(spec, 'audio')) await this.createTap(lease)
    if (this.closed) return
    if (this.carries(spec, 'video')) this.createPump(spec, lease)

    const { output } = spec
    const params = { video: spec.video, audio: spec.audio }
    if (output.kind === 'recorder') {
      this.output = new RecorderOutput(output, { pump: this.pump, audio: this.tap?.toTrack() ?? null }, params, {
        onInit: () => this.running && this.announce(),
        onChunk: (meta, data) => this.sink.chunk(this.id, meta, data),
        onFatal: message => this.fail(new EngineError(message), message),
      })
    } else if (output.kind === 'encoded') {
      if (!this.pump) throw new EngineError('Screen mirroring needs a picture.')
      this.output = new EncodedOutput(output, this.pump, spec.video, {
        onChunk: (meta, data) => this.sink.encoded?.(this.id, meta, data),
        onFatal: message => this.fail(new EngineError(message), message),
      })
    } else if (output.kind === 'pcm') {
      this.output = new PcmOutput(output, this.tap!, {
        onPcm: (meta, data) => this.sink.pcm(this.id, meta, data),
        onFatal: message => this.fail(new EngineError(message), message),
      })
    } else {
      const rtc = new RtcOutput(params, {
        onSignal: signal => this.sink.event({ ev: 'rtcSignal', pipelineId: this.id, signal }),
        onState: state => this.sink.event({ ev: 'rtcState', pipelineId: this.id, state }),
      })
      this.output = rtc
      if (this.pump) rtc.addVideo(this.pump)
      if (this.tap) rtc.addAudio(this.tap.toTrack())
    }
    this.pump?.start()
    await this.output.start()
    if (this.closed) return
    if (ticket.ended !== null) return this.end(ticket.ended)
    this.running = true
    this.announce()
    this.statsTimer = setInterval(() => void this.reportStats(), STATS_MS)
  }

  private async apply(spec: PipelineSpec): Promise<void> {
    const previous = this.lease
    const { lease, ticket } = await this.acquire(spec)
    if (ticket.ended !== null) {
      lease.release()
      return this.end(ticket.ended)
    }
    const hadVideo = this.pump !== null
    const hadAudio = this.tap !== null
    const wantsVideo = this.carries(spec, 'video')
    const wantsAudio = this.carries(spec, 'audio')
    if (wantsAudio && !hadAudio) {
      try {
        await this.createTap(lease)
      } catch (err) {
        lease.release()
        throw err
      }
      if (this.closed) return lease.release()
    }
    this.spec = spec
    this.lease = lease
    this.active = ticket
    if (hadAudio) this.tap?.connect(lease.audio)
    if (hadVideo) {
      this.pump?.configure(pumpConfig(spec))
      this.pump?.setSource(lease.video)
    } else if (wantsVideo) this.createPump(spec, lease)
    previous?.release()

    this.output?.reconfigure(spec.video, spec.audio)
    if (this.output instanceof RtcOutput && (hadVideo !== wantsVideo || hadAudio !== wantsAudio)) {
      if (!hadVideo && this.pump) {
        this.output.addVideo(this.pump)
        this.pump.start()
      }
      if (!hadAudio && this.tap) this.output.addAudio(this.tap.toTrack())
      this.output.renegotiate()
    }
    if (this.running) this.announce()
  }

  private async createTap(lease: InputLease): Promise<void> {
    const tap = await AudioTap.create()
    if (this.closed) return tap.release()
    this.tap = tap
    tap.connect(lease.audio)
    if (this.paused) tap.setPaused(true)
  }

  private createPump(spec: PipelineSpec, lease: InputLease): void {
    this.pump = new FramePump(pumpConfig(spec))
    this.pump.setSource(lease.video)
    if (this.paused) this.pump.setPaused(true)
  }

  private announce(): void {
    this.state(this.paused ? 'paused' : 'running', this.output?.info())
  }

  private state(state: PipelineState, extra: { error?: string; mimeType?: string; width?: number; height?: number } = {}): void {
    this.sink.event({ ev: 'pipeline', pipelineId: this.id, state, ...extra })
  }

  private end(reason: string): void {
    if (this.closed) return
    this.state('ended', { error: reason })
    this.stop()
  }

  private fail(err: unknown, fallback: string): void {
    if (this.closed) return
    log('warn', `pipeline ${this.id} failed`, err)
    this.state('error', { error: friendlyError(err, fallback) })
    this.stop()
  }

  private async reportStats(): Promise<void> {
    const stats = await this.output?.stats().catch(() => null)
    if (stats && !this.closed) this.sink.event({ ev: 'stats', pipelineId: this.id, ...stats })
  }
}

function pumpConfig(spec: PipelineSpec): PumpConfig {
  const { video } = spec
  return {
    maxWidth: video?.maxWidth ?? 1280,
    maxHeight: video?.maxHeight ?? 720,
    fps: video?.maxFps ?? 10,
    underscanPercent: video?.underscanPercent ?? 0,
    hint: video?.hint ?? 'detail',
    // Encoders need one picture size and a steady frame rate.
    pacing: spec.output.kind === 'recorder' || spec.output.kind === 'encoded' ? 'constant' : 'live',
  }
}
