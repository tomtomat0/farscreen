import assert from 'node:assert/strict'
import http from 'node:http'
import type { AddressInfo } from 'node:net'
import { after, test } from 'node:test'
import type { EngineCapabilities, PipelineSpec } from '../../src/shared/engine.ts'
import { FarscreenError } from '../../src/shared/model.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { dlnaContentFeatures } from '../../src/main/core/dlna-features.ts'
import type { HttpHandler, LiveStreamRequest, PipelineEvents } from '../../src/main/core/types.ts'
import { HlsWindow } from '../../src/main/streams/hls.ts'
import { LiveStreams, announceMime } from '../../src/main/streams/index.ts'
import { MetaSource, makeInit, makeSecond, readTs } from './synth.ts'

const closers: Array<() => void> = []
after(() => closers.forEach(c => c()))
const tick = (ms = 5): Promise<void> => new Promise(r => setTimeout(r, ms))

class FakePipeline extends Emitter<PipelineEvents> {
  id = 'p'
  state = 'running' as const
  mimeType = 'video/mp4;codecs=avc1.64002a,mp4a.40.2'
  width = 1920
  height = 1080
  stopped = false
  restarts = 0
  meta = new MetaSource()
  updates: unknown[] = []
  spec: PipelineSpec
  constructor(spec: PipelineSpec) {
    super()
    this.spec = spec
  }
  chunk(data: Buffer): void { this.emit('chunk', this.meta.next(), data) }
  update(c: unknown): void { this.updates.push(c) }
  setPaused(): void {}
  restartRecorder(): void { this.restarts++ }
  sendRtcSignal(): void {}
  player(): void {}
  stop(): void { this.stopped = true }
}

async function setup(options = {}): Promise<{ live: LiveStreams; pipelines: FakePipeline[]; routes: Map<string, HttpHandler>; port: number }> {
  const routes = new Map<string, HttpHandler>()
  const server = http.createServer((req, res) => {
    const url = new URL(req.url!, 'http://x')
    const key = [...routes.keys()].find(k => url.pathname.startsWith(k))
    if (key) void routes.get(key)!(req, res, url)
    else res.writeHead(404).end()
  })
  await new Promise<void>(r => server.listen(0, '127.0.0.1', r))
  closers.push(() => { server.closeAllConnections(); server.close() })
  const { port } = server.address() as AddressInfo
  const pipelines: FakePipeline[] = []
  const deps = {
    log: nullLogger,
    http: {
      baseUrlFor: () => `http://127.0.0.1:${port}`,
      route: (prefix: string, h: HttpHandler) => { routes.set(prefix, h); return { dispose: () => void routes.delete(prefix) } },
    },
    engine: { start: async (spec: PipelineSpec) => { const p = new FakePipeline(spec); pipelines.push(p); return p } },
  }
  const live = new LiveStreams(deps as never, options)
  closers.push(() => live.dispose())
  return { live, pipelines, routes, port }
}

const video = { maxWidth: 1920, maxHeight: 1080, maxFps: 30, bitrateKbps: 4000, hint: 'detail' as const, underscanPercent: 0 }
const request = (format: LiveStreamRequest['format']): LiveStreamRequest => ({
  format, input: { kind: 'desktop', sourceId: 'screen:0:0', audio: true }, video, audio: { bitrateKbps: 128, muteLocal: false },
})
const MP4 = { transport: 'live-http', container: 'mp4', videoCodec: 'h264', audioCodec: 'aac' } as const

async function start(env: Awaited<ReturnType<typeof setup>>, format: LiveStreamRequest['format'] = MP4) {
  const pending = env.live.create(request(format))
  await tick()
  const pipeline = env.pipelines[env.pipelines.length - 1]
  pipeline.chunk(makeInit())
  return { stream: await pending, pipeline }
}

interface Reader { res: http.IncomingMessage; body(): Buffer; ended: boolean; req: http.ClientRequest }
function open(url: string, headers: Record<string, string> = {}, method = 'GET'): Promise<Reader> {
  return new Promise((resolve, reject) => {
    const req = http.request(url, { headers, method, agent: false }, res => {
      const parts: Buffer[] = []
      const r: Reader = { res, req, ended: false, body: () => Buffer.concat(parts) }
      res.on('data', d => parts.push(d))
      res.on('close', () => { r.ended = true })
      res.on('error', () => {})
      resolve(r)
    })
    req.on('error', reject)
    req.end()
  })
}

test('live MP4: late joiner gets header and latest group of pictures; restart continues', async () => {
  const env = await setup()
  const { stream, pipeline } = await start(env)
  assert.equal(stream.mime, 'video/mp4; codecs="avc1.64002a, mp4a.40.2"')
  assert.deepEqual(pipeline.spec.output.kind === 'recorder' && pipeline.spec.output.container, 'mp4')
  const counts: number[] = []
  stream.on('clients', n => counts.push(n))
  const fetches: string[] = []
  stream.on('fetch', a => fetches.push(a))
  pipeline.chunk(makeSecond(0))
  pipeline.chunk(makeSecond(1))
  const url = stream.urlFor('1.2.3.4')
  assert.notEqual(url, stream.urlFor('1.2.3.4'))
  const r = await open(url, { Range: 'bytes=0-' })
  assert.equal(r.res.statusCode, 200)
  assert.equal(r.res.headers['content-length'], undefined)
  assert.equal(r.res.headers['transfer-encoding'], undefined)
  assert.equal(r.res.headers['access-control-allow-origin'], '*')
  await tick(20)
  assert.equal(r.body().length, makeInit().length + makeSecond(1).length)
  pipeline.meta.restart()
  pipeline.chunk(makeInit())
  pipeline.chunk(makeSecond(0))
  await tick(20)
  assert.equal(r.body().length, makeInit().length + 2 * makeSecond(1).length + (makeSecond(0).length - makeSecond(1).length))
  assert.equal(r.ended, false)
  // A changed picture size cannot be continued: the response ends and sessions are told.
  let reload: string | null | undefined
  stream.on('reload', a => { reload = a })
  pipeline.meta.restart()
  pipeline.chunk(makeInit({ width: 640 }))
  await tick(20)
  assert.equal(r.ended, true)
  assert.equal(reload, null)
  assert.deepEqual(counts, [1, 0])
  // Every request names who asked, so a session can tell its own receiver from others.
  assert.deepEqual(fetches, ['127.0.0.1'])
  stream.stop()
  assert.equal(pipeline.stopped, true)
  assert.equal(env.routes.size, 0)
})

test('live endpoint: HEAD, OPTIONS, resumed range, POST', async () => {
  const env = await setup()
  const { stream, pipeline } = await start(env)
  pipeline.chunk(makeSecond(0))
  const url = stream.urlFor(null)
  const head = await open(url, {}, 'HEAD')
  assert.equal(head.res.statusCode, 200)
  assert.match(String(head.res.headers['content-type']), /^video\/mp4/)
  assert.equal((await open(url, {}, 'OPTIONS')).res.statusCode, 204)
  assert.equal((await open(url, {}, 'POST')).res.statusCode, 405)
  assert.equal((await open(url, { Range: 'bytes=500-' })).res.statusCode, 416)
  const dlna = await open(url, { 'getcontentFeatures.dlna.org': '1' }, 'HEAD')
  assert.equal(dlna.res.headers['contentfeatures.dlna.org'], dlnaContentFeatures({ seekable: false, live: true }))
  assert.match(String(dlna.res.headers['contentfeatures.dlna.org']), /^DLNA\.ORG_OP=00;DLNA\.ORG_CI=1;DLNA\.ORG_FLAGS=0950/)
  stream.stop()
  stream.stop()
  assert.equal((await open(url)).res.statusCode, 404)
})

test('a receiver that stops reading is disconnected and reported', async () => {
  const env = await setup()
  const { stream, pipeline } = await start(env)
  pipeline.chunk(makeSecond(0))
  const req = http.get(stream.urlFor(null), { agent: false }, res => res.pause())
  req.on('error', () => {})
  await tick(30)
  let reload: string | null | undefined
  stream.on('reload', a => { reload = a })
  const big = Buffer.concat([makeSecond(1), Buffer.alloc(0)])
  for (let i = 0; i < 3000 && reload === undefined; i++) {
    pipeline.chunk(big)
    if (i % 50 === 0) await tick(1)
  }
  assert.equal(reload, '127.0.0.1')
  stream.stop()
})

test('MPEG-TS over HTTP starts with tables and parses', async () => {
  const env = await setup()
  const { stream, pipeline } = await start(env, { ...MP4, container: 'mpegts' })
  assert.equal(stream.mime, 'video/mp2t')
  for (let n = 0; n < 3; n++) pipeline.chunk(makeSecond(n))
  const r = await open(stream.urlFor(null))
  pipeline.chunk(makeSecond(3))
  await tick(20)
  const ts = readTs(r.body())
  assert.deepEqual(ts.firstPids.slice(0, 2), [0, 0x1000])
  assert.ok(ts.pes.length > 60)
  stream.stop()
})

test('HLS: waits for segments, serves playlist, init and segments, marks restarts', async () => {
  const env = await setup()
  const { stream, pipeline } = await start(env, { transport: 'hls', segments: 'fmp4', videoCodec: 'h264', audioCodec: 'aac' })
  const url = stream.urlFor(null)
  assert.match(url, /\/hls\/[\w-]+\/index\.m3u8$/)
  const waiting = open(url)
  for (let n = 0; n < 5; n++) {
    await tick(2)
    pipeline.chunk(makeSecond(n))
  }
  const list = await waiting
  await tick(10)
  assert.equal(list.res.statusCode, 200)
  assert.equal(
    list.body().toString(),
    '#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n' +
      '#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-MAP:URI="init.mp4"\n#EXTINF:2.000,\nseg-0.m4s\n#EXTINF:2.000,\nseg-1.m4s\n',
  )
  const init = await open(new URL('init.mp4', url).href)
  const part = await open(new URL('seg-1.m4s', url).href, { Range: 'bytes=0-1' })
  await tick(10)
  assert.deepEqual(init.body(), makeInit())
  assert.equal(part.res.statusCode, 206)
  assert.equal(part.body().length, 2)
  assert.equal((await open(new URL('seg-9.m4s', url).href)).res.statusCode, 404)
  pipeline.meta.restart()
  pipeline.chunk(makeInit({ width: 640 }))
  for (let n = 0; n < 3; n++) pipeline.chunk(makeSecond(n))
  const next = await open(url)
  await tick(10)
  assert.match(next.body().toString(), /seg-2\.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI="init-1\.mp4"\n#EXTINF:2\.000,\nseg-3\.m4s\n$/)
  stream.stop()
})

test('HLS: a receiver that loads the playlist again soon after is reported as fetching', async () => {
  // A wait that would show at once (the playlist must not be held for want of segments here).
  const env = await setup({ playlistWaitMs: 5000 })
  const { stream, pipeline } = await start(env, { transport: 'hls', segments: 'fmp4', videoCodec: 'h264', audioCodec: 'aac' })
  // Enough for the segments a playlist waits for: with three seconds there was one, and every
  // playlist request waited the full 12 s (36 s in all, past the 30 s test limit).
  for (let n = 0; n < 5; n++) pipeline.chunk(makeSecond(n))
  const counts: number[] = []
  stream.on('clients', n => counts.push(n))
  let fetches = 0
  stream.on('fetch', a => { if (a === '127.0.0.1') fetches++ })
  const began = Date.now()
  const url = stream.urlFor('127.0.0.1')
  await open(url)
  await open(new URL('init.mp4', url).href)
  assert.deepEqual(counts, [1])
  assert.equal(fetches, 2)
  // Loaded again within the time it still counts as a client (a reconnect, a resume).
  stream.urlFor('127.0.0.1')
  await open(url)
  await open(url)
  assert.deepEqual(counts, [1, 1])
  assert.ok(Date.now() - began < 4000, 'no playlist request had to wait for segments')
  stream.stop()
})

test('HLS window: rolling sequence numbers, discontinuity count, TS segments are self-contained', () => {
  const w = new HlsWindow('mpegts', { listed: 3, grace: 2, segmentSec: 1 })
  w.header(null)
  const second = (t: number): void => void w.push({ data: Buffer.from([t]), start: true, time: t, end: t + 1 })
  for (let t = 0; t < 4; t++) second(t)
  w.header(null)
  for (let t = 10; t < 13; t++) second(t)
  // 0..3 from the first recording (3 cut by the restart), then 10, 11
  assert.match(w.playlist(), /MEDIA-SEQUENCE:3\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n(.*\n)*seg-3\.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1\.000,\nseg-4\.ts\n/)
  second(13)
  second(14)
  assert.match(w.playlist(), /MEDIA-SEQUENCE:5\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n/)
  assert.ok(w.file('seg-4.ts'))
  assert.equal(w.file('seg-1.ts'), null)
  assert.equal(w.file('../seg-4.ts'), null)
})

test('HLS window cuts without a key frame rather than exceeding the target duration', () => {
  const w = new HlsWindow('mpegts', { segmentSec: 2 })
  w.header(null)
  for (let i = 0; i < 100; i++) w.push({ data: Buffer.alloc(1), start: i === 0, time: i / 10, end: i / 10 + 0.1 })
  const durations = [...w.playlist().matchAll(/EXTINF:([\d.]+)/g)].map(m => Number(m[1]))
  assert.ok(durations.length >= 2 && durations.every(d => Math.round(d) <= 3))
  assert.doesNotMatch(w.playlist(), /INDEPENDENT/)
})

test('create(): failures, timeout, dispose while starting', async () => {
  const env = await setup({ initTimeoutMs: 30 })
  await assert.rejects(env.live.create(request(MP4)), (e: FarscreenError) => e.code === 'internal')
  assert.equal(env.pipelines[0].stopped, true)
  const gone = env.live.create(request(MP4))
  await tick(1)
  env.pipelines[1].emit('state', 'ended')
  await assert.rejects(gone, (e: FarscreenError) => e.code === 'source-gone', 'the source ended while the stream was starting')
  const disposed = env.live.create(request(MP4))
  await tick(1)
  env.live.dispose()
  await assert.rejects(disposed, (e: FarscreenError) => e.code === 'cancelled')
  assert.equal(env.pipelines[2].stopped, true)
  assert.equal(env.routes.size, 0)
})

test('ended: capture closed versus failure; damaged output restarts the recorder', async () => {
  const env = await setup()
  const a = await start(env)
  const ended: Array<string | undefined> = []
  a.stream.on('ended', e => ended.push(e))
  a.pipeline.chunk(Buffer.alloc(64, 0xff))
  assert.equal(a.pipeline.restarts, 1)
  a.pipeline.chunk(makeSecond(0))
  assert.equal(a.pipeline.restarts, 1)
  a.pipeline.emit('state', 'ended')
  a.pipeline.emit('state', 'error', 'late')
  const b = await start(env)
  b.stream.on('ended', e => ended.push(e))
  b.pipeline.emit('state', 'error', 'boom')
  assert.deepEqual(ended, [undefined, 'boom'])
})

test('pickFormat honours the order of the driver and what the engine can record', async () => {
  const { live } = await setup()
  const caps: EngineCapabilities = {
    systemAudio: true, rtcVideoCodecs: [],
    recorderFormats: [
      { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', mimeType: '' },
      { container: 'webm', videoCodec: 'vp8', audioCodec: 'opus', mimeType: '' },
    ],
  }
  const webm = { transport: 'live-http', container: 'webm', videoCodec: 'vp8', audioCodec: 'opus' } as const
  const ts = { ...MP4, container: 'mpegts' } as const
  assert.equal(live.pickFormat([webm, MP4], caps), webm)
  assert.equal(live.pickFormat([{ ...webm, videoCodec: 'av1' }, ts], caps), ts)
  assert.equal(live.pickFormat([{ ...ts, audioCodec: 'opus' }, { transport: 'hls', segments: 'fmp4', videoCodec: null, audioCodec: 'aac' }], caps), null)
  assert.equal(live.pickFormat([], caps), null)
})

test('announceMime', () => {
  assert.equal(announceMime('video/webm;codecs=vp8,opus', 'x'), 'video/webm; codecs="vp8, opus"')
  assert.equal(announceMime('audio/webm', 'x'), 'audio/webm')
  assert.equal(announceMime(null, 'video/mp4'), 'video/mp4')
})
