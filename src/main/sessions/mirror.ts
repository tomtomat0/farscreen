/**
 * Real-time screen mirroring delivery (AirPlay): an 'encoded' engine pipeline whose H.264 chunks
 * go straight into the connection's MirrorSink, and, when the plan carries sound and the receiver
 * took it, a 'pcm' pipeline on the same input whose 352-frame blocks go to the sink's writeAudio.
 *
 * The session treats it like the other real-time sinks fed by a pipeline ('pcm' deliveries): the
 * sink below has the PcmSink shape, where flush() (after a source switch or resume) asks for a key
 * frame and restarts the sound, and close() ends the mirroring stream. The two pipelines appear to
 * the session as one handle (mirrorPipeline).
 */
import type { VideoParams } from '../../shared/engine.ts'
import { FarscreenError, errorMessage } from '../../shared/model.ts'
import type { EngineClient, Logger, MirrorSink, PcmSink, PipelineEvents, PipelineHandle, ReceiverConnection } from '../core/types.ts'
import { guard } from './async.ts'
import type { LivePlan } from './plan.ts'

/**
 * Key frames at least this often, so that a receiver that lost data recovers by itself. The data
 * connection is TCP and the sender asks for key frames whenever it drops pictures, so this can be
 * rare: every key frame costs a burst of bits and a visible sharpen-up afterwards.
 */
export const MIRROR_KEY_FRAME_MS = 10_000
/** PCM blocks the mirroring sound takes: 44.1 kHz, one ALAC packet per block. */
export const MIRROR_AUDIO = { sampleRate: 44100, blockFrames: 352 } as const

export interface MirrorContext {
  name: string
  engine: EngineClient
  requestMs: number
  prepareMs: number
  /** Time allowed for a capture pipeline to start. */
  captureStartMs: number
  /** Turns an engine.start failure into the session's error (a vanished window -> 'source-gone'). */
  startError?: (err: unknown) => unknown
  log?: Logger
}

export interface MirrorDelivery {
  kind: 'pcm'
  plan: LivePlan
  pipeline: PipelineHandle
  sink: PcmSink
  media: null
  offs: Array<() => void>
  /** Whether the receiver gets sound with the picture. */
  withSound: boolean
}

/** The picture the receiver agreed to, within what the plan allows. */
export function mirrorVideo(plan: VideoParams, format: MirrorSink['format']): VideoParams {
  return {
    ...plan,
    maxWidth: Math.min(plan.maxWidth, format.width),
    maxHeight: Math.min(plan.maxHeight, format.height),
    maxFps: Math.min(plan.maxFps, format.fps),
    bitrateKbps: Math.min(plan.bitrateKbps, format.maxVideoKbps),
  }
}

/**
 * The pipelines as the session sees them, one handle: in-place updates (quality, frame rate,
 * source) keep the picture within what the receiver agreed to; the sound pipeline follows source
 * changes, pauses and stops. Events are the picture pipeline's, plus a failure of the sound one.
 */
export function mirrorPipeline(video: PipelineHandle, audio: PipelineHandle | null, format: MirrorSink['format']): PipelineHandle {
  const listen = <K extends keyof PipelineEvents>(event: K, listener: (...args: PipelineEvents[K]) => void): (() => void) => {
    const offs = [video.on(event, listener)]
    if (audio && event === 'state') {
      offs.push(audio.on('state', (state, error) => {
        if (state === 'error') (listener as (...args: PipelineEvents['state']) => void)(state, error)
      }))
    }
    return () => {
      for (const off of offs) off()
    }
  }
  const subscriptions = new Map<unknown, () => void>()
  return {
    get id() { return video.id },
    get spec() { return video.spec },
    get state() { return video.state },
    get mimeType() { return video.mimeType },
    get width() { return video.width },
    get height() { return video.height },
    update(change) {
      video.update({ ...change, video: change.video ? mirrorVideo(change.video, format) : change.video, audio: null })
      if (audio) {
        const next: Parameters<PipelineHandle['update']>[0] = {}
        if (change.input) next.input = change.input
        if (change.audio) next.audio = change.audio
        if (next.input || next.audio) audio.update(next)
      }
    },
    setPaused(paused) {
      video.setPaused(paused)
      audio?.setPaused(paused)
    },
    restartRecorder: () => undefined,
    requestKeyFrame: () => video.requestKeyFrame?.(),
    sendRtcSignal: () => undefined,
    player: action => video.player(action),
    stop() {
      video.stop()
      audio?.stop()
    },
    on(event, listener) {
      const off = listen(event, listener)
      subscriptions.set(listener, off)
      return () => {
        off()
        subscriptions.delete(listener)
      }
    },
    once(event, listener) {
      let off: () => void = () => undefined
      off = listen(event, ((...args: never[]) => {
        off()
        ;(listener as (...a: never[]) => void)(...args)
      }) as typeof listener)
      return off
    },
    off(_event, listener) {
      subscriptions.get(listener)?.()
      subscriptions.delete(listener)
    },
  }
}

export async function openMirror(conn: ReceiverConnection, plan: LivePlan, signal: AbortSignal, ctx: MirrorContext): Promise<MirrorDelivery> {
  if (!conn.openMirror || !plan.video) throw new FarscreenError('unsupported', `${ctx.name} cannot receive a mirrored screen.`)
  const video = plan.video
  const wantSound = plan.audio !== null && plan.format.transport === 'airplay-mirror' && plan.format.audioCodec === 'alac'
  const want = { width: video.maxWidth, height: video.maxHeight, fps: video.maxFps, maxVideoKbps: video.bitrateKbps }
  const mirror = await guard(conn.openMirror(want, { audio: wantSound }), {
    signal, ms: ctx.prepareMs, discard: m => void m.close(),
    timeout: () => new FarscreenError('unreachable', `${ctx.name} did not start screen mirroring in time.`),
  })
  const started: PipelineHandle[] = []
  const start = (spec: Parameters<EngineClient['start']>[0]): Promise<PipelineHandle> =>
    guard(ctx.engine.start(spec), {
      signal, ms: ctx.captureStartMs, discard: p => p.stop(),
      timeout: () => new FarscreenError('internal', 'The capture did not start.'),
    }).then(p => {
      started.push(p)
      return p
    }, err => {
      throw ctx.startError ? ctx.startError(err) : err
    })
  try {
    const picture = await start({
      id: '', input: plan.input, video: mirrorVideo(video, mirror.format), audio: null,
      output: { kind: 'encoded', videoCodec: 'h264', keyFrameIntervalMs: MIRROR_KEY_FRAME_MS },
    })
    let sound: PipelineHandle | null = null
    if (wantSound && mirror.audio && mirror.writeAudio && plan.audio) {
      try {
        sound = await start({ id: '', input: plan.input, video: null, audio: plan.audio, output: { kind: 'pcm', ...MIRROR_AUDIO } })
      } catch (err) {
        signal.throwIfAborted()
        // A picture without sound is still worth showing.
        ctx.log?.warn(`mirroring without sound: ${errorMessage(err)}`)
      }
    }
    const keyFrame = (): void => picture.requestKeyFrame?.()
    const sink: PcmSink = {
      write: () => undefined,
      flush: () => {
        keyFrame()
        mirror.flushAudio?.()
      },
      close: () => mirror.close(),
    }
    const offs = [picture.on('encoded', (meta, data) => mirror.write(meta, data)), mirror.on('keyFrame', keyFrame)]
    if (sound) offs.push(sound.on('pcm', (meta, data) => mirror.writeAudio?.(data, meta)))
    const pipeline = mirrorPipeline(picture, sound, mirror.format)
    return { kind: 'pcm', plan, pipeline, sink, media: null, offs, withSound: sound !== null }
  } catch (err) {
    for (const p of started) p.stop()
    void mirror.close()
    throw err
  }
}
