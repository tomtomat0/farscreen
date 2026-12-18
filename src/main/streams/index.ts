/**
 * Live streams over HTTP: one engine recorder pipeline per stream, repackaged where necessary and
 * served either as an endless response (/live/<id>/…) or as live HLS (/hls/<id>/…).
 */
import type { IncomingMessage, ServerResponse } from 'node:http'
import type { AudioParams, EngineCapabilities, EngineInput, PlayerAction, RecorderChunkMeta, VideoParams } from '../../shared/engine.ts'
import { FarscreenError, errorMessage } from '../../shared/model.ts'
import { Emitter } from '../core/emitter.ts'
import { randomId } from '../core/ids.ts'
import type {
  Disposable, LiveFormat, LiveStream, LiveStreamEvents, LiveStreamRequest, LiveStreamService, Logger, PipelineHandle,
} from '../core/types.ts'
import type { CreateLiveStreamService } from '../core/wiring.ts'
import { parseInit } from './fmp4.ts'
import { HlsWindow } from './hls.ts'
import { Broadcaster, commonHeaders, handleMethod, peerAddress } from './live-http.ts'
import { Mp4Packetizer, TsPacketizer, WebmPacketizer } from './packets.ts'
import type { Packetizer } from './packets.ts'

export interface LiveStreamOptions {
  /** How long to wait for the recorder's first chunk. */
  initTimeoutMs: number
  /** How long a playlist request may wait for the first segments. */
  playlistWaitMs: number
  /** Segments that must exist before the playlist is handed out. */
  minSegments: number
}

export const LIVE_STREAM_DEFAULTS: LiveStreamOptions = { initTimeoutMs: 15000, playlistWaitMs: 12000, minSegments: 2 }
const HLS_CLIENT_TTL_MS = 15000
/** The recorder is restarted after a damaged chunk, but not endlessly. */
const MAX_REPAIRS = 3

type StreamFormat = LiveStreamRequest['format']

/** MediaRecorder's mimeType -> the quoted form receivers expect. */
export function announceMime(recorderMime: string | null, fallback: string): string {
  const m = /^\s*([^;\s]+)\s*(?:;\s*codecs\s*=\s*"?([^"]*)"?)?/i.exec(recorderMime ?? '')
  if (!m || !m[2]) return m?.[1] ?? fallback
  const codecs = m[2].split(',').map(c => c.trim()).filter(Boolean).join(', ')
  return `${m[1].toLowerCase()}; codecs="${codecs}"`
}

function makePacketizer(format: StreamFormat): Packetizer {
  if (format.transport === 'hls') return format.segments === 'mpegts' ? new TsPacketizer() : new Mp4Packetizer(false)
  if (format.container === 'mpegts') return new TsPacketizer()
  return format.container === 'webm' ? new WebmPacketizer() : new Mp4Packetizer(true)
}

class LiveStreamImpl extends Emitter<LiveStreamEvents> implements LiveStream {
  readonly id = randomId()
  readonly transport: 'live-http' | 'hls'
  readonly hasVideo: boolean
  mime: string

  private readonly format: StreamFormat
  private readonly base: string
  private readonly http: { baseUrlFor(remoteHost: string | null): string }
  private readonly log: Logger
  private readonly options: LiveStreamOptions
  private readonly onStopped: () => void
  private readonly packetizer: Packetizer
  private readonly hls: HlsWindow | null = null
  private readonly broadcaster: Broadcaster | null = null
  private handle: PipelineHandle | null = null
  private route: Disposable | null = null
  private offs: Array<() => void> = []
  private dead = false
  private urlCount = 0
  private repairs: number[] = []
  /** Recorder generation that turned out damaged; its remaining chunks are ignored. */
  private brokenGeneration = -1
  private readonly mimeFallback: string
  private hlsClients = new Map<string, number>()
  /** Receivers that were handed the playlist URL and have not asked for anything since. */
  private hlsExpected = new Set<string>()
  private hlsTimer: ReturnType<typeof setInterval> | null = null
  private waiters = new Set<() => void>()

  constructor(
    request: LiveStreamRequest,
    deps: {
      http: { baseUrlFor(remoteHost: string | null): string; route(prefix: string, handler: (req: IncomingMessage, res: ServerResponse, url: URL) => void | Promise<void>): Disposable }
      log: Logger
      options: LiveStreamOptions
      onStopped: () => void
    },
  ) {
    super()
    const { format } = request
    this.format = format
    this.transport = format.transport
    this.hasVideo = format.videoCodec !== null
    this.http = deps.http
    this.log = deps.log.child(this.id.slice(0, 6))
    this.options = deps.options
    this.onStopped = deps.onStopped
    this.packetizer = makePacketizer(format)
    this.base = `/${this.transport === 'hls' ? 'hls' : 'live'}/${this.id}/`
    if (format.transport === 'hls') {
      this.hls = new HlsWindow(format.segments)
      this.mimeFallback = 'application/vnd.apple.mpegurl'
    } else {
      this.broadcaster = new Broadcaster(() => this.mime, {
        clients: n => this.emit('clients', n),
        fetch: address => this.emit('fetch', address),
        reload: address => this.emit('reload', address),
      })
      this.broadcaster.setBitrate((request.video?.bitrateKbps ?? 0) + (request.audio?.bitrateKbps ?? 0))
      this.mimeFallback = format.container === 'mpegts' ? 'video/mp2t' : `${this.hasVideo ? 'video' : 'audio'}/${format.container}`
    }
    this.mime = this.mimeFallback
    this.route = deps.http.route(this.base, (req, res, url) => this.serve(req, res, url))
  }

  /** Takes over a started pipeline; resolves with the first init segment. */
  attach(handle: PipelineHandle): Promise<void> {
    this.handle = handle
    return new Promise<void>((resolve, reject) => {
      let settled = false
      const settle = (err?: Error): void => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        if (err) reject(err)
        else resolve()
      }
      const timer = setTimeout(
        () => settle(new FarscreenError('internal', 'The video encoder did not deliver any data.')),
        this.options.initTimeoutMs,
      )
      this.offs.push(
        handle.on('chunk', (meta, data) => {
          if (this.dead) return
          if (this.onChunk(meta, data)) settle()
        }),
        handle.on('state', (state, error) => {
          if (state !== 'ended' && state !== 'error') return
          if (!settled) {
            settle(
              state === 'ended'
                ? new FarscreenError('source-gone', 'The shared window or screen is no longer available.')
                : new FarscreenError('internal', error || 'The capture stopped unexpectedly.'),
            )
            return
          }
          this.finish(state === 'error' ? error || 'The capture stopped unexpectedly.' : undefined)
        }),
        handle.on('stats', s => this.emit('stats', { width: s.width, height: s.height, fps: s.fps, bitrateKbps: s.bitrateKbps })),
        handle.on('player', s => this.emit('player', s)),
      )
      this.cancelAttach = () => settle(new FarscreenError('cancelled', 'The stream was stopped.'))
      if (handle.state === 'ended' || handle.state === 'error') {
        settle(new FarscreenError('internal', 'The capture stopped unexpectedly.'))
      }
    })
  }

  private cancelAttach: () => void = () => {}

  /** Returns true when the chunk brought a stream header. */
  private onChunk(meta: RecorderChunkMeta, data: Buffer): boolean {
    let header = false
    if (meta.generation <= this.brokenGeneration) return false
    try {
      for (const item of this.packetizer.push(meta, data)) {
        if (item.type === 'header') {
          header = true
          this.updateMime(item.data)
          if (this.hls) this.hls.header(item.data)
          else this.broadcaster!.setHeader(item.data, item.compatible || item.first)
        } else if (this.hls) {
          if (this.hls.push(item.packet)) for (const wake of [...this.waiters]) wake()
        } else this.broadcaster!.push(item.packet)
      }
    } catch (err) {
      this.brokenGeneration = meta.generation
      this.repair(err)
    }
    return header
  }

  private repair(err: unknown): void {
    const now = Date.now()
    this.repairs = this.repairs.filter(t => now - t < 30000)
    this.repairs.push(now)
    this.log.warn(`unreadable recorder output: ${errorMessage(err)}`)
    if (this.repairs.length > MAX_REPAIRS) this.finish('The recorded stream could not be processed.')
    else this.handle?.restartRecorder()
  }

  private updateMime(init: Buffer | null): void {
    if (this.format.transport === 'hls' || this.format.container === 'mpegts') return
    if (this.format.container === 'mp4' && init) {
      // The init segment knows the real profile and level; the recorder's mimeType may lag behind.
      const tracks = parseInit(init).tracks.filter(t => t.kind !== 'other')
      if (tracks.length > 0) {
        this.mime = `${this.mimeFallback}; codecs="${tracks.map(t => t.codec).join(', ')}"`
        return
      }
    }
    this.mime = announceMime(this.handle?.mimeType ?? null, this.mimeFallback)
  }

  urlFor(remoteHost: string | null): string {
    let name: string
    if (this.format.transport === 'hls') {
      name = 'index.m3u8'
      // A receiver that fetched recently is still in hlsClients: its next request must count anew.
      if (remoteHost) this.hlsExpected.add(remoteHost)
    } else {
      // Receivers may cache by URL, so every load gets its own name.
      const ext = this.format.container === 'mpegts' ? 'ts' : this.format.container
      name = `stream-${++this.urlCount}.${ext}`
    }
    return this.http.baseUrlFor(remoteHost) + this.base + name
  }

  private async serve(req: IncomingMessage, res: ServerResponse, url: URL): Promise<void> {
    if (this.dead) {
      res.writeHead(404).end()
      return
    }
    if (this.broadcaster) {
      this.broadcaster.handle(req, res)
      return
    }
    if (handleMethod(req, res)) return
    const name = url.pathname.slice(this.base.length)
    this.seenHlsClient(peerAddress(req))
    if (name === 'index.m3u8') {
      if (req.method === 'GET') await this.waitForSegments(req)
      if (res.destroyed) return
      if (this.dead || (req.method === 'GET' && this.hls!.size === 0)) {
        res.writeHead(this.dead ? 404 : 503, { ...commonHeaders(req), 'Retry-After': '1' }).end()
        return
      }
      this.sendBuffer(req, res, Buffer.from(this.hls!.playlist()), this.mime, false)
      return
    }
    const file = this.hls!.file(name)
    if (!file) {
      res.writeHead(404, commonHeaders(req)).end()
      return
    }
    this.sendBuffer(req, res, file, name.endsWith('.ts') ? 'video/mp2t' : this.hasVideo ? 'video/mp4' : 'audio/mp4', true)
  }

  private sendBuffer(req: IncomingMessage, res: ServerResponse, data: Buffer, mime: string, ranges: boolean): void {
    const headers: Record<string, string> = { 'Content-Type': mime, ...commonHeaders(req) }
    let body = data
    let status = 200
    if (ranges) {
      headers['Accept-Ranges'] = 'bytes'
      const m = /^bytes=(\d*)-(\d*)$/.exec(String(req.headers.range ?? ''))
      if (m && (m[1] || m[2])) {
        const from = m[1] ? Number(m[1]) : Math.max(0, data.length - Number(m[2]))
        const to = m[1] && m[2] ? Math.min(Number(m[2]), data.length - 1) : data.length - 1
        if (from > to || from >= data.length) {
          res.writeHead(416, { ...headers, 'Content-Range': `bytes */${data.length}` }).end()
          return
        }
        status = 206
        headers['Content-Range'] = `bytes ${from}-${to}/${data.length}`
        body = data.subarray(from, to + 1)
      }
    }
    headers['Content-Length'] = String(body.length)
    res.writeHead(status, headers)
    res.end(req.method === 'HEAD' ? undefined : body)
  }

  private waitForSegments(req: IncomingMessage): Promise<void> {
    const ready = (): boolean => this.dead || this.hls!.size >= this.options.minSegments
    if (ready()) return Promise.resolve()
    return new Promise(resolve => {
      const done = (): void => {
        clearTimeout(timer)
        this.waiters.delete(check)
        req.socket.off('close', done)
        resolve()
      }
      const check = (): void => {
        if (ready()) done()
      }
      const timer = setTimeout(done, this.options.playlistWaitMs)
      timer.unref()
      this.waiters.add(check)
      req.socket.once('close', done)
    })
  }

  /** HLS has no lasting connection: whoever asked for something recently counts as a client. */
  private seenHlsClient(address: string): void {
    this.emit('fetch', address)
    const before = this.hlsClients.size
    this.hlsClients.set(address, Date.now())
    const expected = this.hlsExpected.delete(address)
    if (this.hlsClients.size !== before || expected) this.emit('clients', this.hlsClients.size)
    if (this.hlsTimer) return
    this.hlsTimer = setInterval(() => {
      const size = this.hlsClients.size
      for (const [a, at] of this.hlsClients) if (Date.now() - at > HLS_CLIENT_TTL_MS) this.hlsClients.delete(a)
      if (this.hlsClients.size !== size) this.emit('clients', this.hlsClients.size)
    }, 5000)
    this.hlsTimer.unref()
  }

  update(change: { input?: EngineInput; video?: VideoParams | null; audio?: AudioParams | null }): void {
    if (this.dead || !this.handle) return
    const spec = this.handle.spec
    const video = change.video === undefined ? spec.video : change.video
    const audio = change.audio === undefined ? spec.audio : change.audio
    this.broadcaster?.setBitrate((video?.bitrateKbps ?? 0) + (audio?.bitrateKbps ?? 0))
    this.handle.update(change)
  }

  setPaused(paused: boolean): void {
    if (!this.dead) this.handle?.setPaused(paused)
  }

  player(action: PlayerAction): void {
    if (!this.dead) this.handle?.player(action)
  }

  stop(): void {
    if (this.dead) return
    this.dead = true
    this.cancelAttach()
    for (const off of this.offs.splice(0)) off()
    this.handle?.stop()
    this.broadcaster?.close()
    for (const wake of [...this.waiters]) wake()
    if (this.hlsTimer) clearInterval(this.hlsTimer)
    this.route?.dispose()
    this.route = null
    this.onStopped()
  }

  private finish(error?: string): void {
    if (this.dead) return
    this.stop()
    this.emit('ended', error)
  }
}

export class LiveStreams implements LiveStreamService {
  private readonly deps: Parameters<CreateLiveStreamService>[0]
  private readonly log: Logger
  private readonly options: LiveStreamOptions
  private streams = new Set<LiveStreamImpl>()
  private disposed = false

  constructor(deps: Parameters<CreateLiveStreamService>[0], options: Partial<LiveStreamOptions> = {}) {
    this.deps = deps
    this.log = deps.log.child('live')
    this.options = { ...LIVE_STREAM_DEFAULTS, ...options }
  }

  async create(request: LiveStreamRequest): Promise<LiveStream> {
    if (this.disposed) throw new FarscreenError('cancelled', 'Farscreen is shutting down.')
    const { format } = request
    if (!format.videoCodec && !format.audioCodec) throw new FarscreenError('invalid', 'There is nothing to send.')
    const remux = format.transport === 'hls' || format.container === 'mpegts'
    const stream = new LiveStreamImpl(request, {
      http: this.deps.http, log: this.log, options: this.options, onStopped: () => this.streams.delete(stream),
    })
    this.streams.add(stream)
    try {
      const handle = await this.deps.engine.start({
        id: '',
        input: request.input,
        video: format.videoCodec ? request.video : null,
        audio: format.audioCodec ? request.audio : null,
        output: {
          kind: 'recorder',
          container: format.transport === 'hls' || format.container === 'mpegts' ? 'mp4' : format.container,
          videoCodec: remux ? (format.videoCodec ? 'h264' : null) : format.videoCodec,
          audioCodec: remux ? (format.audioCodec ? 'aac' : null) : format.audioCodec,
          timesliceMs: 250,
          keyFrameIntervalMs: 1000,
        },
      })
      if (!this.streams.has(stream)) {
        handle.stop()
        throw new FarscreenError('cancelled', 'The stream was stopped.')
      }
      await stream.attach(handle)
      return stream
    } catch (err) {
      stream.stop()
      if (err instanceof FarscreenError) throw err
      throw new FarscreenError('internal', `The stream could not be started: ${errorMessage(err)}`, { cause: err })
    }
  }

  pickFormat(formats: LiveFormat[], capabilities: EngineCapabilities): LiveFormat | null {
    const records = (container: string, video: string | null, audio: string | null): boolean =>
      capabilities.recorderFormats.some(f => f.container === container && f.videoCodec === video && f.audioCodec === audio)
    for (const f of formats) {
      if (f.transport === 'webrtc' || f.transport === 'pcm') return f
      if (f.transport === 'airplay-mirror') {
        if (capabilities.encodedVideoCodecs?.includes(f.videoCodec)) return f
        continue
      }
      if (f.videoCodec === null && f.audioCodec === null) continue
      const remux = f.transport === 'hls' || f.container === 'mpegts'
      if (remux) {
        // Only H.264 and AAC can be repackaged.
        if ((f.videoCodec ?? 'h264') !== 'h264' || (f.audioCodec ?? 'aac') !== 'aac') continue
        if (records('mp4', f.videoCodec, f.audioCodec)) return f
      } else if (records(f.container, f.videoCodec, f.audioCodec)) return f
    }
    return null
  }

  dispose(): void {
    this.disposed = true
    for (const s of [...this.streams]) s.stop()
  }
}

export const createLiveStreamService: CreateLiveStreamService = deps => new LiveStreams(deps)
