/** Main-process handle of one engine pipeline. No Electron here, so it is unit-tested directly. */
import type {
  AudioParams, EngineEvent, EngineInput, EngineRequest, PipelineSpec, PipelineState, PlayerAction, RtcSignal, VideoParams,
} from '../../shared/engine.ts'
import { FarscreenError } from '../../shared/model.ts'
import { deferred } from '../../capture/deferred.ts'
import { Emitter } from '../core/emitter.ts'
import type { Unsubscribe } from '../core/emitter.ts'
import type { PipelineEvents, PipelineHandle } from '../core/types.ts'
import { displayOf } from './display-ids.ts'

type PipelineEvent = Extract<EngineEvent, { ev: 'pipeline' }>
type EventName = keyof PipelineEvents

/**
 * The engine produces the first chunks, offers and so on before start() has resolved and the
 * consumer could subscribe. These events wait for their first listener.
 */
const HELD: ReadonlySet<EventName> = new Set<EventName>(['state', 'chunk', 'pcm', 'encoded', 'rtcSignal', 'rtcState', 'player'])
const MAX_HELD_BYTES = 24 * 1024 * 1024
const MAX_HELD_EVENTS = 500

export class EnginePipeline extends Emitter<PipelineEvents> implements PipelineHandle {
  readonly id: string
  state: PipelineState = 'starting'
  mimeType: string | null = null
  width: number | null = null
  height: number | null = null
  /** Settles when the engine reports the first 'running', or the pipeline dies before that. */
  readonly started = deferred<void>()
  /** For a screen input: the display its id stood for when this pipeline chose it. */
  display: string | undefined

  private current: PipelineSpec
  private readonly post: (request: EngineRequest) => void
  private readonly onDead: () => void
  private dead = false
  private readonly subscribed = new Set<EventName>()
  private readonly held = new Map<EventName, unknown[][]>()
  private heldBytes = 0
  private overflowed = false

  constructor(spec: PipelineSpec, post: (request: EngineRequest) => void, onDead: () => void) {
    super()
    this.id = spec.id
    this.current = spec
    this.post = post
    this.onDead = onDead
    this.display = screenDisplay(spec.input)
    this.started.promise.catch(() => undefined)
  }

  get spec(): PipelineSpec {
    return this.current
  }

  // -- consumer side ----------------------------------------------------------------------------

  override on<K extends keyof PipelineEvents>(event: K, listener: (...args: PipelineEvents[K]) => void): Unsubscribe {
    const off = super.on(event, listener)
    if (!this.subscribed.has(event)) {
      this.subscribed.add(event)
      // Deferred, so that a consumer can attach all its listeners before anything fires.
      if (this.held.has(event)) queueMicrotask(() => this.flush(event))
      // The backlog was thrown away: a recording is useless without its beginning, so ask for one.
      if (event === 'chunk' && this.overflowed) this.restartRecorder()
      // Same for encoded video: a decoder needs the configuration and a key frame first.
      if (event === 'encoded' && this.overflowed) this.requestKeyFrame()
    }
    return off
  }

  update(change: { input?: EngineInput; video?: VideoParams | null; audio?: AudioParams | null }): void {
    if (this.dead) return
    const next = { ...this.current }
    if (change.input !== undefined && !sameDesktop(change.input, next.input)) this.display = screenDisplay(change.input)
    if (change.input !== undefined) next.input = change.input
    if (change.video !== undefined) next.video = change.video
    if (change.audio !== undefined) next.audio = change.audio
    this.current = next
    this.post({ op: 'update', pipelineId: this.id, ...change })
  }

  setPaused(paused: boolean): void {
    if (!this.dead) this.post({ op: 'setPaused', pipelineId: this.id, paused })
  }

  restartRecorder(): void {
    if (!this.dead && this.current.output.kind === 'recorder') this.post({ op: 'restartRecorder', pipelineId: this.id })
  }

  requestKeyFrame(): void {
    if (!this.dead && this.current.output.kind === 'encoded') this.post({ op: 'keyFrame', pipelineId: this.id })
  }

  sendRtcSignal(signal: RtcSignal): void {
    if (!this.dead) this.post({ op: 'rtcSignal', pipelineId: this.id, signal })
  }

  player(action: PlayerAction): void {
    if (!this.dead) this.post({ op: 'player', pipelineId: this.id, action })
  }

  /** Our own stop is silent: 'ended' is only emitted when the source went away. */
  stop(): void {
    if (this.dead) return
    this.post({ op: 'stop', pipelineId: this.id })
    this.state = 'ended'
    this.held.clear()
    this.die(new FarscreenError('cancelled', 'Sending was stopped.'))
  }

  // -- engine side ------------------------------------------------------------------------------

  onPipelineEvent(event: PipelineEvent): void {
    if (this.dead) return
    if (event.mimeType !== undefined) this.mimeType = event.mimeType
    if (event.width !== undefined) this.width = event.width
    if (event.height !== undefined) this.height = event.height
    const { state } = event
    if (state === 'ended' || state === 'error') return this.fail(state, event.error)
    if (state === 'starting' || state === this.state) return
    const first = this.state === 'starting'
    this.state = state
    if (first) this.started.resolve()
    else this.deliver('state', state)
  }

  fail(state: 'ended' | 'error', message = 'The capture stopped unexpectedly.'): void {
    if (this.dead) return
    const wasStarting = this.state === 'starting'
    this.state = state
    // Like a stream that loses its source while attaching: the source is gone, nothing broke.
    this.die(new FarscreenError(state === 'ended' ? 'closed' : 'internal', message))
    // A pipeline that never ran is reported through the rejected start() instead.
    if (!wasStarting) this.deliver('state', state, message)
  }

  deliver<K extends keyof PipelineEvents>(event: K, ...args: PipelineEvents[K]): void {
    if (this.subscribed.has(event) && !this.held.has(event)) return this.emit(event, ...args)
    if (!HELD.has(event)) return
    const bulk = event === 'chunk' || event === 'pcm' || event === 'encoded'
    if (bulk && this.overflowed) return
    const list = this.held.get(event) ?? []
    if (bulk) {
      this.heldBytes += (args[1] as Buffer).byteLength
      if (this.heldBytes > MAX_HELD_BYTES || list.length >= MAX_HELD_EVENTS) {
        this.overflowed = true
        this.held.delete(event)
        return
      }
    } else if (list.length >= MAX_HELD_EVENTS) list.shift()
    list.push(args)
    this.held.set(event, list)
  }

  private flush(event: EventName): void {
    const list = this.held.get(event) ?? []
    this.held.delete(event)
    for (const args of list) this.emit(event, ...(args as PipelineEvents[EventName]))
  }

  private die(reason: FarscreenError): void {
    this.dead = true
    this.started.reject(reason)
    this.onDead()
  }
}

function screenDisplay(input: EngineInput): string | undefined {
  return input.kind === 'desktop' && input.sourceId.startsWith('screen:') ? displayOf(input.sourceId) : undefined
}

function sameDesktop(a: EngineInput, b: EngineInput): boolean {
  return a.kind === 'desktop' && b.kind === 'desktop' && a.sourceId === b.sourceId
}
