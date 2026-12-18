/** In-memory stand-ins for everything the session manager talks to. */
import type { EngineCapabilities, PipelineSpec, PlayerAction, RtcSignal } from '../../src/shared/engine.ts'
import { DEFAULT_SETTINGS, FarscreenError } from '../../src/shared/model.ts'
import type { CaptureSource, MediaItem, PlaybackState, Receiver, ReceiverFamily, RepeatMode, Session, Settings } from '../../src/shared/model.ts'
import { AppCommandBus } from '../../src/main/core/command-bus.ts'
import type { Command, CommandOrigin, CommandResult } from '../../src/shared/commands.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { NoticeBoard } from '../../src/main/core/notices.ts'
import { capabilities } from '../../src/main/core/types.ts'
import type {
  ConnectionEvents, EngineClientEvents, LiveFormat, LiveStreamEvents, LiveStreamRequest, LoadRequest, MediaLibraryEvents,
  PipelineEvents, PreparedMedia, ReceiverDriver, RtcChannelEvents, SourcesEvents, StoreEvents, StoredCredential,
} from '../../src/main/core/types.ts'
import { Registry } from '../../src/main/discovery/registry.ts'
import { Sessions } from '../../src/main/sessions/index.ts'
import type { SessionTimeouts } from '../../src/main/sessions/session.ts'

export const tick = (ms = 3): Promise<void> => new Promise(r => setTimeout(r, ms))

export async function until(check: () => boolean, what = 'condition'): Promise<void> {
  for (let i = 0; i < 400; i++) {
    if (check()) return
    await tick(2)
  }
  throw new Error(`timed out waiting for ${what}`)
}

export class FakePipeline extends Emitter<PipelineEvents> {
  id = 'p'
  state = 'running' as const
  mimeType = null
  width = null
  height = null
  stopped = false
  updates: Array<Record<string, unknown>> = []
  paused: boolean[] = []
  actions: PlayerAction[] = []
  signals: RtcSignal[] = []
  spec: PipelineSpec
  constructor(spec: PipelineSpec) { super(); this.spec = spec }
  update(c: Record<string, unknown>): void { this.updates.push(c) }
  setPaused(p: boolean): void { this.paused.push(p) }
  restartRecorder(): void {}
  sendRtcSignal(s: RtcSignal): void { this.signals.push(s) }
  player(a: PlayerAction): void { this.actions.push(a) }
  stop(): void { this.stopped = true }
}

export class FakeStream extends Emitter<LiveStreamEvents> {
  id = 's'
  mime = 'video/mp4'
  transport: 'live-http' | 'hls'
  hasVideo = true
  stopped = false
  updates: unknown[] = []
  paused: boolean[] = []
  actions: PlayerAction[] = []
  urls = 0
  request: LiveStreamRequest
  constructor(r: LiveStreamRequest) { super(); this.request = r; this.transport = r.format.transport }
  urlFor(host: string | null): string { return `http://me/${host}/${++this.urls}` }
  update(c: unknown): void { this.updates.push(c) }
  setPaused(p: boolean): void { this.paused.push(p) }
  player(a: PlayerAction): void { this.actions.push(a) }
  stop(): void { this.stopped = true }
}

export class FakeConnection extends Emitter<ConnectionEvents> {
  receiverId: string
  calls: string[] = []
  loads: LoadRequest[] = []
  closed = false
  channels: FakeChannel[] = []
  sinks: FakeSink[] = []
  /** Set to make the next load fail or hang. */
  onLoad: (r: LoadRequest) => Promise<void> = async () => {}
  constructor(id: string) { super(); this.receiverId = id }
  async load(r: LoadRequest): Promise<void> { this.calls.push('load'); this.loads.push(r); await this.onLoad(r) }
  async play(): Promise<void> { this.calls.push('play') }
  async pause(): Promise<void> { this.calls.push('pause') }
  async seek(s: number): Promise<void> { this.calls.push(`seek ${s}`) }
  async stop(): Promise<void> { this.calls.push('stop') }
  async setVolume(v: number): Promise<void> { await tick(1); this.calls.push(`volume ${v}`) }
  async setMuted(m: boolean): Promise<void> { this.calls.push(`muted ${m}`) }
  async setSubtitle(i: number | null): Promise<void> { this.calls.push(`subtitle ${i}`) }
  async openRtc(o: { sessionId: string; audio: boolean; video: boolean }): Promise<FakeChannel> {
    const c = new FakeChannel(o)
    this.channels.push(c)
    return c
  }
  async openPcm(): Promise<FakeSink> {
    const s = new FakeSink()
    this.sinks.push(s)
    return s
  }
  async close(): Promise<void> { this.closed = true }
  status(state: PlaybackState, positionSec = 0, durationSec: number | null = null): void {
    this.emit('playback', { state, positionSec, durationSec, at: Date.now() })
  }
}

export class FakeChannel extends Emitter<RtcChannelEvents> {
  sent: RtcSignal[] = []
  closed = false
  paused: boolean[] = []
  options: { sessionId: string; audio: boolean; video: boolean }
  constructor(o: { sessionId: string; audio: boolean; video: boolean }) { super(); this.options = o }
  send(s: RtcSignal): void { this.sent.push(s) }
  setPaused(p: boolean): void { this.paused.push(p) }
  close(): void { this.closed = true }
}

export class FakeSink {
  written = 0
  flushed = 0
  closed = false
  write(): void { this.written++ }
  flush(): void { this.flushed++ }
  async close(): Promise<void> { this.closed = true }
}

export const MP4: LiveFormat = { transport: 'live-http', container: 'mp4', videoCodec: 'h264', audioCodec: 'aac' }
const FORMATS: Record<ReceiverFamily, LiveFormat[]> = {
  browser: [{ transport: 'webrtc' }],
  cast: [MP4],
  dlna: [{ ...MP4, container: 'mpegts' } as LiveFormat],
  airplay: [{ transport: 'pcm', sampleRate: 44100, blockFrames: 352 }],
}

export interface FakeDriver extends ReceiverDriver {
  connections: FakeConnection[]
  /** Replaceable behaviour of connect(). */
  onConnect: (r: Receiver, c: StoredCredential | null) => Promise<void>
}

function makeDriver(family: ReceiverFamily): FakeDriver {
  const d: FakeDriver = {
    family,
    connections: [],
    onConnect: async () => {},
    liveFormats: (_r, want) => FORMATS[family].map(f =>
      f.transport === 'live-http' ? { ...f, videoCodec: want.video ? 'h264' : null, audioCodec: want.audio ? 'aac' : null } : f),
    mediaSupport: () => ({ mode: 'direct', mime: 'video/mp4' }),
    connect: async (r, c) => {
      await d.onConnect(r, c)
      const conn = new FakeConnection(r.id)
      d.connections.push(conn)
      return conn
    },
  }
  return d
}

export const item = (id: string, extra: Partial<MediaItem> = {}): MediaItem => ({
  id, path: `C:/${id}.mp4`, name: `${id}.mp4`, title: id, kind: 'video', sizeBytes: 1, mime: 'video/mp4', durationSec: 100, subtitles: [], ...extra,
})

export class FakeMedia extends Emitter<MediaLibraryEvents> {
  items: MediaItem[] = []
  currentId: string | null = null
  repeat: RepeatMode = 'off'
  shuffle = false
  subtitleId: string | null = null
  tools = { ffmpegPath: null, ffmpegVersion: null, ffprobePath: null }
  prepared: Array<{ id: string; receiver: string; startSec: number; disposed: boolean }> = []
  /** Override per test: how items are delivered. */
  how: (i: MediaItem, r: Receiver, startSec: number) => Partial<PreparedMedia> = () => ({})
  get(id: string): MediaItem | undefined { return this.items.find(i => i.id === id) }
  setCurrent(id: string | null): void { this.currentId = id; this.emit('change') }
  setSubtitle(id: string | null): void { this.subtitleId = id }
  remove(id: string): void { this.items = this.items.filter(i => i.id !== id); this.emit('change') }
  nextItem(): MediaItem | null {
    if (this.repeat === 'one') return this.get(this.currentId!) ?? null
    return this.items[this.items.findIndex(i => i.id === this.currentId) + 1] ?? null
  }
  previousItem(): MediaItem | null { return this.items[this.items.findIndex(i => i.id === this.currentId) - 1] ?? null }
  async prepare(i: MediaItem, r: Receiver, _d: ReceiverDriver, startSec: number): Promise<PreparedMedia> {
    const entry = { id: i.id, receiver: r.id, startSec, disposed: false }
    this.prepared.push(entry)
    await tick(1)
    const base = {
      mode: 'url', converted: false, dispose: () => { entry.disposed = true },
      request: { url: `http://me/${i.id}`, mime: i.mime, kind: i.kind, live: false, title: i.title, startSec, seekable: true },
    }
    return { ...base, ...this.how(i, r, startSec) } as PreparedMedia
  }
}

export const CAPS: EngineCapabilities = {
  systemAudio: true, rtcVideoCodecs: ['H264'],
  recorderFormats: [{ container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', mimeType: 'video/mp4' }],
}

export const FAST: Partial<SessionTimeouts> = {
  connectMs: 300, requestMs: 200, prepareMs: 200, engineReadyMs: 200, captureStartMs: 200, rtcConnectMs: 150, rtcDisconnectedMs: 20, closeMs: 60, fetchMs: 40, healthyMs: 20, backoffMs: [5, 5, 5],
}

export const SCREEN = { kind: 'display', sourceId: 'screen:0:0' } as const
export const WINDOW = { kind: 'window', sourceId: 'window:7:0' } as const

export class World {
  settings: Settings = { ...DEFAULT_SETTINGS }
  store = Object.assign(new Emitter<StoreEvents>(), {
    credentials: new Map<string, StoredCredential>(),
    values: new Map<string, unknown>(),
  })
  registry: Registry
  drivers: Record<ReceiverFamily, FakeDriver> = {
    browser: makeDriver('browser'), cast: makeDriver('cast'), dlna: makeDriver('dlna'), airplay: makeDriver('airplay'),
  }
  media = new FakeMedia()
  pipelines: FakePipeline[] = []
  streams: FakeStream[] = []
  engineStart: (p: FakePipeline) => Promise<void> = async () => {}
  sourceList: CaptureSource[] = [
    { kind: 'display', sourceId: SCREEN.sourceId, name: 'Screen', primary: true, thumbVersion: 0 },
    { kind: 'window', sourceId: WINDOW.sourceId, name: 'Notes', thumbVersion: 0 },
  ]
  sources = new Emitter<SourcesEvents>()
  notices = new NoticeBoard(() => {})
  manager: Sessions
  private bus: AppCommandBus

  constructor(timeouts: Partial<SessionTimeouts> = {}) {
    const self = this
    const store = Object.assign(this.store, {
      get settings() { return self.settings },
      getCredential: (id: string) => this.store.credentials.get(id) ?? null,
      setCredential: (id: string, c: StoredCredential | null) => void (c ? this.store.credentials.set(id, c) : this.store.credentials.delete(id)),
      getValue: (k: string, f: unknown) => this.store.values.get(k) ?? f,
      setValue: (k: string, v: unknown) => void this.store.values.set(k, v),
    })
    Object.defineProperty(store, 'settings', { get: () => this.settings })
    this.registry = new Registry(store, 10_000)
    this.bus = new AppCommandBus(nullLogger, () => this.settings)
    const engine = Object.assign(new Emitter<EngineClientEvents>(), {
      capabilities: CAPS,
      whenReady: async () => CAPS,
      start: async (spec: PipelineSpec) => {
        const p = new FakePipeline(spec)
        this.pipelines.push(p)
        await this.engineStart(p)
        return p
      },
    })
    this.manager = new Sessions({
      app: { deviceName: () => 'My PC' }, log: nullLogger, store, bus: this.bus, notices: this.notices, engine,
      state: { provide() {}, invalidate() {} },
      registry: this.registry, media: this.media,
      drivers: { get: (f: ReceiverFamily) => this.drivers[f], all: () => Object.values(this.drivers) },
      sources: Object.assign(this.sources, { list: () => this.sourceList, refresh: async () => this.sourceList }),
      live: {
        create: async (r: LiveStreamRequest) => {
          const s = new FakeStream(r)
          this.streams.push(s)
          await tick(1)
          return s
        },
        pickFormat: (f: LiveFormat[]) => f[0] ?? null,
      },
    } as never, { ...FAST, ...timeouts })
  }

  add(id: string, family: ReceiverFamily, extra: Partial<Receiver> = {}): string {
    const video = family !== 'airplay'
    this.registry.upsert({
      id, family, name: id, kind: 'tv', host: `10.0.0.${id.length}`, port: 1, auth: 'none', meta: {},
      capabilities: capabilities({ liveVideo: video, liveAudio: true, mediaVideo: video, mediaAudio: true, volume: true }), ...extra,
    }, 'mdns')
    return id
  }

  run(command: Command, origin: CommandOrigin = 'panel'): Promise<CommandResult> {
    return this.bus.execute(command, origin)
  }

  /** Connects and fails the test when that did not work. */
  async connect(receiverId: string, source?: Session['source']): Promise<void> {
    const r = await this.run({ type: 'receiver.connect', receiverId, source })
    if (!r.ok) throw new Error(`connect failed: ${r.error}`)
  }

  session(id: string): Session | undefined {
    return this.manager.list().find(s => s.receiverId === id)
  }

  conn(family: ReceiverFamily): FakeConnection {
    const list = this.drivers[family].connections
    return list[list.length - 1]
  }

  changeSettings(patch: Partial<Settings>): void {
    this.settings = { ...this.settings, ...patch }
    this.store.emit('settings', this.settings, Object.keys(patch) as Array<keyof Settings>)
  }
}

export { FarscreenError }
