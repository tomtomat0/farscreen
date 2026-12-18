/**
 * Engine client logic without Electron: window lifecycle, request/response matching, recovery.
 * The actual window is behind `OpenEngine` (see index.ts), which tests replace with a fake.
 */
import type {
  EncodedChunkMeta, EngineCapabilities, EngineEvent, EngineRequest, PcmBlockMeta, PipelineSpec, RecorderChunkMeta,
} from '../../shared/engine.ts'
import { FarscreenError } from '../../shared/model.ts'
import { ENGINE_START_BUDGET_MS } from '../../capture/budgets.ts'
import { deferred } from '../../capture/deferred.ts'
import type { Deferred } from '../../capture/deferred.ts'
import { Emitter } from '../core/emitter.ts'
import { randomId, withTimeout } from '../core/ids.ts'
import type { EngineClient, EngineClientEvents, Logger, PipelineHandle } from '../core/types.ts'
import { EnginePipeline } from './pipeline-handle.ts'

export interface EnginePort {
  post(request: EngineRequest): void
  /** Idempotent. */
  destroy(): void
}

export interface EnginePortEvents {
  onEvent(event: EngineEvent): void
  onChunk(pipelineId: string, meta: RecorderChunkMeta, data: Uint8Array): void
  onPcm(pipelineId: string, meta: PcmBlockMeta, data: Uint8Array): void
  /** Encoded video of 'encoded' pipelines. */
  onEncoded?(pipelineId: string, meta: EncodedChunkMeta, data: Uint8Array): void
  /** Crashed, reloaded, hung or closed. */
  onGone(reason: string): void
}

/** Creates the engine window. May throw. */
export type OpenEngine = (events: EnginePortEvents) => EnginePort

export interface ClientTimeouts {
  bootMs: number
  startMs: number
  pingMs: number
}

/** A start is given longer than the engine's own limits, so that its precise message is what users see. */
export const DEFAULT_TIMEOUTS: ClientTimeouts = { bootMs: 20_000, startMs: ENGINE_START_BUDGET_MS + 5000, pingMs: 5000 }

/** One life of the engine window. */
interface Incarnation {
  port: EnginePort | null
  ready: Deferred<EngineCapabilities>
}

const shuttingDown = (): FarscreenError => new FarscreenError('cancelled', 'Farscreen is shutting down.')

export class EngineClientCore extends Emitter<EngineClientEvents> implements EngineClient {
  capabilities: EngineCapabilities | null = null
  private readonly open: OpenEngine
  private readonly log: Logger
  private readonly timeouts: ClientTimeouts
  private engine: Incarnation | null = null
  private readonly pipelines = new Map<string, EnginePipeline>()
  private readonly previews = new Map<string, { jpeg: Buffer; version: number }>()
  private previewVersion = 0
  private previewRequest: Extract<EngineRequest, { op: 'previews' }> = {
    op: 'previews', sourceIds: [], intervalMs: 1000, maxWidth: 480,
  }
  private pong: (() => void) | null = null
  private disposed = false

  constructor(open: OpenEngine, log: Logger, timeouts: Partial<ClientTimeouts> = {}) {
    super()
    this.open = open
    this.log = log
    this.timeouts = { ...DEFAULT_TIMEOUTS, ...timeouts }
  }

  async whenReady(): Promise<EngineCapabilities> {
    if (this.disposed) throw shuttingDown()
    return (this.engine ?? this.boot()).ready.promise
  }

  async start(spec: PipelineSpec): Promise<PipelineHandle> {
    await this.whenReady()
    if (this.disposed) throw shuttingDown()
    const id = spec.id || randomId(9)
    if (this.pipelines.has(id)) throw new FarscreenError('invalid', 'This stream is already running.')
    const pipeline = new EnginePipeline(
      { ...spec, id },
      request => this.post(request),
      () => {
        if (this.pipelines.get(id) === pipeline) this.pipelines.delete(id)
      },
    )
    this.pipelines.set(id, pipeline)
    this.post({ op: 'start', spec: pipeline.spec })
    try {
      await withTimeout(
        pipeline.started.promise,
        this.timeouts.startMs,
        () => new FarscreenError('internal', 'The capture did not start in time. Try again.'),
      )
      return pipeline
    } catch (err) {
      if (this.pipelines.get(id) === pipeline) {
        pipeline.stop()
        void this.checkAlive()
      }
      throw err
    }
  }

  /** Displays that running captures of `sourceId` were started on (see display-ids.ts). */
  pinnedDisplays(sourceId: string): string[] {
    const pins = new Set<string>()
    for (const pipeline of this.pipelines.values()) {
      const { input } = pipeline.spec
      if (input.kind === 'desktop' && input.sourceId === sourceId && pipeline.display !== undefined) pins.add(pipeline.display)
    }
    return [...pins]
  }

  setPreviewSources(sourceIds: string[], intervalMs: number, maxWidth: number): void {
    this.previewRequest = { op: 'previews', sourceIds: [...sourceIds], intervalMs, maxWidth }
    for (const id of [...this.previews.keys()]) if (!sourceIds.includes(id)) this.previews.delete(id)
    // Never worth creating the engine for: without a capture there is nothing to preview.
    if (this.capabilities) this.post(this.previewRequest)
  }

  getPreview(sourceId: string): { jpeg: Buffer; version: number } | null {
    return this.previews.get(sourceId) ?? null
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    for (const pipeline of [...this.pipelines.values()]) pipeline.stop()
    const engine = this.engine
    this.engine = null
    this.capabilities = null
    this.previews.clear()
    engine?.ready.reject(shuttingDown())
    engine?.port?.destroy()
    this.removeAllListeners()
  }

  private boot(): Incarnation {
    const engine: Incarnation = { port: null, ready: deferred<EngineCapabilities>() }
    engine.ready.promise.catch(() => undefined)
    this.engine = engine
    const timer = setTimeout(() => this.lose(engine, 'did not become ready in time'), this.timeouts.bootMs)
    engine.ready.promise.then(
      () => clearTimeout(timer),
      () => clearTimeout(timer),
    )
    // Messages of an earlier window may still be in flight when its successor exists.
    const current = (): boolean => this.engine === engine
    try {
      engine.port = this.open({
        onEvent: event => {
          if (current()) this.onEvent(engine, event)
        },
        onChunk: (id, meta, data) => {
          if (current()) this.pipelines.get(id)?.deliver('chunk', meta, toBuffer(data))
        },
        onPcm: (id, meta, data) => {
          if (current()) this.pipelines.get(id)?.deliver('pcm', meta, toBuffer(data))
        },
        onEncoded: (id, meta, data) => {
          if (current()) this.pipelines.get(id)?.deliver('encoded', meta, toBuffer(data))
        },
        onGone: reason => this.lose(engine, reason),
      })
    } catch (err) {
      this.log.error('could not create the capture window', err)
      this.lose(engine, 'could not be created')
    }
    return engine
  }

  private post(request: EngineRequest): void {
    this.engine?.port?.post(request)
  }

  /** The engine is gone: fail everything it was doing. The next use creates a new one. */
  private lose(engine: Incarnation, reason: string): void {
    if (this.engine !== engine) return
    this.log.error(`capture engine lost: ${reason}`)
    const wasReady = this.capabilities !== null
    this.engine = null
    this.capabilities = null
    this.previews.clear()
    engine.ready.reject(new FarscreenError('internal', 'The capture engine could not be started.'))
    engine.port?.destroy()
    for (const pipeline of [...this.pipelines.values()]) {
      pipeline.fail('error', 'The capture engine stopped unexpectedly. Start sending again.')
    }
    if (wasReady) this.emit('lost')
  }

  /** A start that timed out may mean that the engine hangs, and a hung engine never recovers. */
  private async checkAlive(): Promise<void> {
    const engine = this.engine
    if (!engine || !this.capabilities || this.pong) return
    const answered = await new Promise<boolean>(resolve => {
      const timer = setTimeout(() => resolve(false), this.timeouts.pingMs)
      this.pong = () => {
        clearTimeout(timer)
        resolve(true)
      }
      this.post({ op: 'capabilities' })
    })
    this.pong = null
    if (!answered) this.lose(engine, 'does not respond')
  }

  private onEvent(engine: Incarnation, event: EngineEvent): void {
    switch (event.ev) {
      case 'ready': {
        this.pong?.()
        const first = this.capabilities === null
        this.capabilities = event.capabilities
        if (!first) return
        engine.ready.resolve(event.capabilities)
        if (this.previewRequest.sourceIds.length > 0) this.post(this.previewRequest)
        this.emit('ready', event.capabilities)
        return
      }
      case 'log':
        this.log[event.level](event.message)
        return
      case 'preview': {
        if (!this.previewRequest.sourceIds.includes(event.sourceId)) return
        const jpeg = Buffer.from(event.jpegBase64, 'base64')
        this.previews.set(event.sourceId, { jpeg, version: ++this.previewVersion })
        this.emit('preview', event.sourceId, jpeg, event.width, event.height)
        return
      }
      case 'pipeline':
        this.pipelines.get(event.pipelineId)?.onPipelineEvent(event)
        return
      case 'rtcSignal':
        this.pipelines.get(event.pipelineId)?.deliver('rtcSignal', event.signal)
        return
      case 'rtcState':
        this.pipelines.get(event.pipelineId)?.deliver('rtcState', event.state)
        return
      case 'player':
        this.pipelines.get(event.pipelineId)?.deliver('player', event.state)
        return
      case 'stats': {
        const { ev: _ev, pipelineId, ...stats } = event
        this.pipelines.get(pipelineId)?.deliver('stats', stats)
        return
      }
    }
  }
}

function toBuffer(data: Uint8Array): Buffer {
  return Buffer.from(data.buffer, data.byteOffset, data.byteLength)
}
