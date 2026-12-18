import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { createServer as createTcpServer } from 'node:net'
import type { AddressInfo } from 'node:net'
import { CastProtocolError, FrameReader, NS, decodeMessage, encodeMessage, frame } from '../../src/main/receivers/cast/codec.ts'
import type { CastMessage } from '../../src/main/receivers/cast/codec.ts'
import { CastConnection, buildLoad } from '../../src/main/receivers/cast/connection.ts'
import type { CastTimings } from '../../src/main/receivers/cast/connection.ts'
import { classify, fromService, idFromInstance } from '../../src/main/receivers/cast/describe.ts'
import { makeCastDriver, probeCast } from '../../src/main/receivers/cast/index.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import type { LoadRequest, MdnsService } from '../../src/main/core/types.ts'
import type { MediaItem, PlaybackStatus, Receiver } from '../../src/shared/model.ts'
import { MockCastDevice } from './mock-device.ts'
import type { MockOptions } from './mock-device.ts'

// ---- helpers -------------------------------------------------------------------------------------

const until = async (ok: () => boolean, what = 'condition'): Promise<void> => {
  for (let i = 0; i < 400 && !ok(); i++) await new Promise(r => setTimeout(r, 10))
  assert.ok(ok(), `${what} not reached`)
}

const FAST: Partial<CastTimings> = { tickMs: 50, syncMs: 200, loadAcceptMs: 400, loadMs: 3000, requestMs: 1500, launchMs: 2000 }

/** Serves a "file" with ranges, an endless live stream and a WebVTT file. */
async function mediaServer() {
  const file = Buffer.alloc(4096, 7)
  const live = new Set<import('node:http').ServerResponse>()
  const server = createServer((req, res) => {
    const cors = { 'Access-Control-Allow-Origin': '*' }
    if (req.url === '/movie.mp4') {
      const m = /^bytes=(\d+)-/.exec(String(req.headers.range ?? ''))
      const start = m ? Number(m[1]) : 0
      res.writeHead(m ? 206 : 200, {
        ...cors, 'Content-Type': 'video/mp4', 'Accept-Ranges': 'bytes', 'Content-Length': String(file.length - start),
        ...(m ? { 'Content-Range': `bytes ${start}-${file.length - 1}/${file.length}` } : {}),
      })
      res.end(file.subarray(start))
    } else if (req.url?.startsWith('/live/')) {
      res.writeHead(200, { ...cors, 'Content-Type': 'video/mp4', 'Accept-Ranges': 'none', 'Cache-Control': 'no-cache' })
      res.write(Buffer.alloc(256, 1))
      live.add(res)
      res.on('close', () => live.delete(res))
    } else if (req.url === '/subs.vtt') {
      res.writeHead(200, { ...cors, 'Content-Type': 'text/vtt; charset=utf-8' })
      res.end('WEBVTT\n\n00:00.000 --> 00:01.000\nHi\n')
    } else res.writeHead(404).end()
  })
  await new Promise<void>(r => server.listen(0, '127.0.0.1', r))
  const base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
  return {
    base,
    close: () => {
      for (const r of live) r.destroy()
      return new Promise(r => server.close(r))
    },
  }
}

function receiverFor(device: MockCastDevice): Receiver {
  return {
    id: 'cast:abc', family: 'cast', name: 'Mock TV', kind: 'tv', host: '127.0.0.1', port: device.port,
    capabilities: { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds' },
    auth: 'none', paired: false, source: 'mdns', online: true, lastSeen: 0, meta: { castId: 'abc', cls: 'video', md: 'Chromecast' },
  }
}

async function setup(opts: MockOptions = {}, timings: Partial<CastTimings> = {}) {
  const device = await new MockCastDevice(opts).start()
  const media = await mediaServer()
  const conn = new CastConnection(receiverFor(device), nullLogger, { ...FAST, ...timings })
  const playback: PlaybackStatus[] = []
  const closed: Array<{ byReceiver: boolean; reason: string }> = []
  const volume: Array<[number | null, boolean]> = []
  conn.on('playback', s => playback.push(s))
  conn.on('closed', c => closed.push(c))
  conn.on('volume', (l, m) => volume.push([l, m]))
  return {
    device, media, conn, playback, closed, volume,
    last: () => playback[playback.length - 1],
    async teardown() {
      await conn.close()
      await device.stop()
      await media.close()
    },
  }
}

const fileRequest = (base: string, extra: Partial<LoadRequest> = {}): LoadRequest => ({
  url: `${base}/movie.mp4`, mime: 'video/mp4; codecs="avc1.640028, mp4a.40.2"', kind: 'video', live: false,
  title: 'Holiday', seekable: true, durationSec: 120, ...extra,
})

// ---- codec -------------------------------------------------------------------------------------

const HEARTBEAT = { sourceId: 'sender-0', destinationId: 'receiver-0', namespace: NS.heartbeat, payloadUtf8: '{"type":"PING"}' }

test('codec: golden vector from the spec', () => {
  const golden =
    '00000054' + '0800' + '1208' + Buffer.from('sender-0').toString('hex') + '1a0a' + Buffer.from('receiver-0').toString('hex') +
    '2227' + Buffer.from(NS.heartbeat).toString('hex') + '2800' + '320f' + Buffer.from('{"type":"PING"}').toString('hex')
  assert.equal(frame(encodeMessage(HEARTBEAT)).toString('hex'), golden)
})

test('codec: long non-ASCII payloads, split and coalesced frames, unknown fields', () => {
  const text = JSON.stringify({ type: 'X', title: 'Ünïcødé ✓ '.repeat(30) })
  const long = { ...HEARTBEAT, payloadUtf8: text }
  const body = encodeMessage(long)
  assert.equal(decodeMessage(body).payloadUtf8, text)
  const got: CastMessage[] = []
  const reader = new FrameReader(m => got.push(m))
  const bytes = frame(body)
  for (let i = 0; i < bytes.length; i += 7) reader.push(bytes.subarray(i, i + 7))
  assert.equal(got.length, 1)
  assert.equal(got[0]!.payloadUtf8, text)
  // Three frames in one chunk.
  const one = frame(encodeMessage(HEARTBEAT))
  reader.push(Buffer.concat([one, one, one]))
  assert.equal(got.length, 4)
  // Fields 8/9 and other unknown fields are skipped.
  const extended = Buffer.concat([encodeMessage(HEARTBEAT), Buffer.from([0x40, 0x00, 0x48, 0x00, 0x55, 1, 2, 3, 4, 0x59, 1, 2, 3, 4, 5, 6, 7, 8])])
  const d = decodeMessage(extended)
  assert.equal(d.payloadUtf8, '{"type":"PING"}')
  assert.equal(d.continued, false)
  assert.equal(d.remainingLength, 0)
  assert.equal(decodeMessage(encodeMessage({ ...HEARTBEAT, payloadBinary: Buffer.from([1, 2]) })).payloadType, 1)
})

test('codec: hostile input is rejected', () => {
  const reader = new FrameReader(() => undefined)
  assert.throws(() => reader.push(Buffer.from([0, 0, 0, 0])), CastProtocolError)
  assert.throws(() => new FrameReader(() => undefined).push(Buffer.from([0, 1, 0, 1])), CastProtocolError)
  assert.throws(() => decodeMessage(Buffer.from([0x12, 0x50, 0x41])), CastProtocolError) // truncated length
  assert.throws(() => decodeMessage(Buffer.from([0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01])), CastProtocolError)
  assert.throws(() => decodeMessage(Buffer.from([0x0b])), CastProtocolError) // group wire type
  assert.throws(() => decodeMessage(Buffer.from([0x08, 0x00])), CastProtocolError) // required strings missing
  assert.throws(() => frame(Buffer.alloc(65537)), CastProtocolError)
})

// ---- discovery and capabilities ----------------------------------------------------------------

const svc = (port: number, txt: Record<string, string>, name = 'Chromecast-0123456789abcdef0123456789abcdef'): MdnsService => ({
  type: '_googlecast._tcp.local', name, hostName: 'x.local', addresses: ['fe80::1', '192.168.1.50'], port, txt,
})

test('mDNS: video devices, speakers and groups', () => {
  const tv = fromService(svc(8009, { id: '0123456789ABCDEF0123456789ABCDEF', fn: 'Living Room', md: 'Chromecast Ultra', ca: '4101' }))!
  assert.equal(tv.id, 'cast:0123456789abcdef0123456789abcdef')
  assert.equal(tv.host, '192.168.1.50')
  assert.equal(tv.name, 'Living Room')
  assert.equal(tv.kind, 'tv')
  assert.ok(tv.capabilities.liveVideo && tv.capabilities.mediaVideo && tv.capabilities.images)
  const speaker = fromService(svc(8009, { id: 'aa'.repeat(16), fn: 'Kitchen', md: 'Google Nest Mini', ca: '199172' }))!
  assert.equal(speaker.kind, 'speaker')
  assert.ok(!speaker.capabilities.liveVideo && speaker.capabilities.liveAudio && !speaker.capabilities.images)
  // Subtitle tracks are sent to devices with a screen only.
  assert.deepEqual([tv.capabilities.subtitles, speaker.capabilities.subtitles], [true, false])
  const group = fromService(svc(32187, { id: 'bb'.repeat(16), fn: 'Everywhere', md: 'Google Cast Group', ca: '2084' }))!
  assert.equal(group.kind, 'group')
  assert.equal(group.port, 32187)
  assert.equal(classify(8009, 'Unknown Speaker', '2052'), 'audio')
  assert.equal(classify(8009, 'Some TV', '4101'), 'video')
  assert.equal(classify(8009, 'Some TV', 'junk'), 'video')
  assert.equal(fromService(svc(8009, { fn: 'No id' })), null)
  assert.equal(fromService({ ...svc(8009, { id: 'cc'.repeat(16) }), addresses: ['tv.local'] }), null)
  assert.equal(idFromInstance('Chromecast-Ultra-0123456789abcdef0123456789abcdef'), 'cast:0123456789abcdef0123456789abcdef')

  const driver = makeCastDriver({ log: nullLogger })
  const draft = driver.fromMdns!(svc(8009, { id: 'dd'.repeat(16), fn: 'Den' }, 'Odd-Name'), undefined)!
  assert.equal(driver.idFromMdns!('_googlecast._tcp.local', 'Odd-Name'), draft.id)
})

test('live formats, limits and file support follow the device', () => {
  const driver = makeCastDriver({ log: nullLogger })
  const tv = { ...fromService(svc(8009, { id: 'ee'.repeat(16), fn: 'TV', md: 'Chromecast', ca: '4101' }))!, online: true, lastSeen: 0, paired: false, source: 'mdns' } as Receiver
  const speaker = { ...fromService(svc(8009, { id: 'ff'.repeat(16), fn: 'S', md: 'Google Home', ca: '2052' }))!, online: true, lastSeen: 0, paired: false, source: 'mdns' } as Receiver
  const formats = driver.liveFormats(tv, { video: true, audio: true })
  assert.deepEqual(formats.map(f => f.transport === 'live-http' ? `${f.container}:${f.videoCodec}:${f.audioCodec}` : f.transport === 'hls' ? `hls:${f.segments}` : f.transport), [
    'mp4:h264:aac', 'webm:vp8:opus', 'hls:fmp4',
  ])
  assert.deepEqual(driver.liveFormats(tv, { video: true, audio: false })[0], { transport: 'live-http', container: 'mp4', videoCodec: 'h264', audioCodec: null })
  assert.deepEqual(driver.liveFormats(speaker, { video: true, audio: true }), [])
  assert.deepEqual(driver.liveFormats(speaker, { video: false, audio: true }).map(f => f.transport === 'live-http' && f.container), ['mp4', 'webm'])
  assert.equal(driver.liveLimits!(tv).maxHeight, 1080)
  assert.equal(driver.liveLimits!(tv).maxFps, 30)
  assert.equal(driver.liveLimits!({ ...tv, meta: { ...tv.meta, md: 'Google Nest Hub' } }).maxHeight, 720)
  assert.equal(driver.liveLimits!({ ...tv, meta: { ...tv.meta, md: 'Chromecast Ultra' } }).maxFps, 60)

  const item = (o: Partial<MediaItem>): MediaItem => ({
    id: '1', path: 'x', name: 'x', title: 'x', kind: 'video', sizeBytes: 1, mime: 'video/mp4', subtitles: [], ...o,
  })
  assert.deepEqual(driver.mediaSupport(tv, item({ videoCodec: 'h264', audioCodec: 'aac', audioChannels: 2 })), { mode: 'direct', mime: 'video/mp4' })
  assert.deepEqual(driver.mediaSupport(tv, item({ mime: 'video/x-matroska', videoCodec: 'h264', audioCodec: 'opus' })), { mode: 'direct', mime: 'video/x-matroska' })
  assert.equal(driver.mediaSupport(tv, item({ videoCodec: 'hevc', audioCodec: 'aac' })).mode, 'convert')
  assert.equal(driver.mediaSupport({ ...tv, meta: { ...tv.meta, md: 'Chromecast Ultra' } }, item({ videoCodec: 'hevc', audioCodec: 'aac' })).mode, 'direct')
  assert.equal(driver.mediaSupport(tv, item({ videoCodec: 'h264', audioCodec: 'aac', audioChannels: 6 })).mode, 'convert')
  assert.equal(driver.mediaSupport(tv, item({ mime: 'video/x-msvideo', videoCodec: 'mpeg4' })).mode, 'convert')
  assert.equal(driver.mediaSupport(tv, item({ videoCodec: 'h264', height: 2160, width: 3840 })).mode, 'convert')
  assert.deepEqual(driver.mediaSupport(speaker, item({ kind: 'audio', mime: 'audio/x-flac', audioCodec: 'flac' })), { mode: 'direct', mime: 'audio/flac' })
  assert.equal(driver.mediaSupport(speaker, item({ videoCodec: 'h264' })).mode, 'unsupported')
  assert.equal(driver.mediaSupport(speaker, item({ kind: 'image', mime: 'image/jpeg' })).mode, 'unsupported')
  assert.deepEqual(driver.mediaSupport(tv, item({ kind: 'image', mime: 'image/png' })), { mode: 'direct', mime: 'image/png' })
  assert.equal(driver.mediaSupport(tv, item({ kind: 'image', mime: 'image/tiff' })).mode, 'unsupported')
  assert.equal(driver.mediaSupport(speaker, item({ kind: 'audio', mime: 'audio/x-ms-wma', audioCodec: 'wmav2' })).mode, 'convert')
})

test('LOAD message: live HLS, subtitles, metadata', () => {
  const live = buildLoad({ url: 'http://h/hls/x/index.m3u8', mime: 'application/vnd.apple.mpegurl', kind: 'video', live: true, title: 'Desk', seekable: false }, 's1')
  assert.equal(live.sessionId, 's1')
  assert.equal(live.autoplay, true)
  assert.deepEqual(live.media, {
    contentId: 'http://h/hls/x/index.m3u8', contentType: 'application/vnd.apple.mpegurl', streamType: 'LIVE',
    metadata: { metadataType: 0, title: 'Desk' }, hlsSegmentFormat: 'fmp4', hlsVideoSegmentFormat: 'fmp4',
  })
  const file = buildLoad({
    url: 'http://h/f.mp3', mime: 'audio/mpeg', kind: 'audio', live: false, title: 'Song', seekable: true, durationSec: 200, startSec: 30,
    artUrl: 'http://h/cover.jpg', subtitles: [{ url: 'http://h/a.vtt', label: 'English', language: 'en' }], activeSubtitle: 0,
  }, 's2')
  const media = file.media as Record<string, any>
  assert.equal(media.streamType, 'BUFFERED')
  assert.equal(media.duration, 200)
  assert.equal(file.currentTime, 30)
  assert.deepEqual(media.metadata, { metadataType: 3, title: 'Song', images: [{ url: 'http://h/cover.jpg' }] })
  assert.deepEqual(media.tracks[0], { trackId: 1, type: 'TEXT', subtype: 'SUBTITLES', trackContentId: 'http://h/a.vtt', trackContentType: 'text/vtt', name: 'English', language: 'en' })
  assert.deepEqual(file.activeTrackIds, [1])
})

// ---- sessions against the mock device ----------------------------------------------------------

test('launches the media player, plays a file with subtitles and controls it', async () => {
  // load() must resolve on the device's reply, not on the soft acceptance (400 ms in FAST): the
  // mock fetches the movie and the subtitles first, which under load took longer, and the checks
  // below then found nothing fetched yet.
  const t = await setup({ pingMs: 100 }, { loadAcceptMs: 10_000 })
  try {
    await t.conn.open()
    assert.deepEqual(t.device.protocolErrors, [])
    assert.ok(t.device.types(NS.receiver).includes('LAUNCH'))
    assert.ok(t.device.app)
    await until(() => t.volume.length > 0, 'initial volume')
    assert.deepEqual(t.volume[0], [0.4, false])

    await t.conn.load(fileRequest(t.media.base, { subtitles: [{ url: `${t.media.base}/subs.vtt`, label: 'English', language: 'en' }], activeSubtitle: 0 }))
    const fetchedMovie = t.device.fetched.find(f => f.url.endsWith('/movie.mp4'))!
    assert.equal(fetchedMovie.status, 206)
    assert.ok(t.device.fetched.some(f => f.url.endsWith('/subs.vtt')))
    assert.deepEqual(t.device.media!.activeTrackIds, [1])
    await until(() => t.last()?.state === 'playing', 'playing')
    assert.equal(t.last()!.durationSec, 120)

    await t.conn.pause()
    await until(() => t.last()?.state === 'paused', 'paused')
    await t.conn.play()
    await t.conn.seek(42)
    assert.equal(t.device.media!.currentTime, 42)
    await t.conn.setSubtitle!(null)
    assert.deepEqual(t.device.media!.activeTrackIds, [])
    await assert.rejects(t.conn.setSubtitle!(3), /not sent/)

    // Progress keeps flowing while playing (extrapolated between device reports).
    const before = t.playback.length
    await until(() => t.playback.length >= before + 3, 'progress ticks')

    await t.conn.setVolume(0.75)
    assert.equal(t.device.volume.level, 0.75)
    await t.conn.setMuted(true)
    assert.equal(t.device.volume.muted, true)
    await until(() => t.volume.some(([, m]) => m), 'mute event')

    // Played to the end.
    t.device.setPlayer('IDLE', { idleReason: 'FINISHED', currentTime: 120 })
    await until(() => t.last()?.state === 'ended', 'ended')
    assert.equal(t.last()!.positionSec, 120)
    assert.deepEqual(t.closed, [])
  } finally {
    await t.teardown()
  }
  // Our close() ended the app we launched.
  assert.equal(t.device.app, null)
  assert.deepEqual(t.closed, [{ byReceiver: false, reason: 'closed' }])
})

test('live stream: LIVE stream type, stop keeps the app, remote stop reported as idle', async () => {
  const t = await setup()
  try {
    await t.conn.open()
    await t.conn.load({ url: `${t.media.base}/live/stream-1.mp4`, mime: 'video/mp4; codecs="avc1.64001f"', kind: 'video', live: true, title: 'Screen', seekable: false })
    const load = t.device.received.find(r => r.payload.type === 'LOAD')!
    assert.equal(load.payload.media.streamType, 'LIVE')
    assert.equal(load.payload.media.contentType, 'video/mp4')
    assert.equal(load.payload.media.duration, undefined)
    assert.equal(t.device.fetched.find(f => f.url.includes('/live/'))!.status, 200)
    await until(() => t.last()?.state === 'playing')
    assert.equal(t.last()!.durationSec, null)
    await assert.rejects(t.conn.seek(10), /cannot be rewound/)

    await t.conn.stop()
    assert.equal(t.last()!.state, 'idle')
    assert.ok(t.device.app, 'app still running after stop()')

    // Load again, then someone presses stop on the device (media STOP from another sender / remote).
    await t.conn.load({ url: `${t.media.base}/live/stream-2.mp4`, mime: 'video/mp4', kind: 'video', live: true, title: 'Screen', seekable: false })
    await until(() => t.last()?.state === 'playing')
    t.device.setPlayer('IDLE', { idleReason: 'CANCELLED' })
    await until(() => t.last()?.state === 'idle', 'idle after remote stop')

    // A failing stream after loading surfaces as a playback error.
    await t.conn.load({ url: `${t.media.base}/live/stream-3.mp4`, mime: 'video/mp4', kind: 'video', live: true, title: 'Screen', seekable: false })
    t.device.setPlayer('IDLE', { idleReason: 'ERROR' })
    await until(() => t.last()?.state === 'error', 'error')
    assert.deepEqual(t.closed, [])
  } finally {
    await t.teardown()
  }
})

test('joins a media player that is already running instead of launching', async () => {
  const t = await setup({ appRunning: true })
  try {
    await t.conn.open()
    assert.ok(!t.device.types(NS.receiver).includes('LAUNCH'))
    const connects = (): string[] => t.device.received.filter(r => r.ns === NS.connection && r.payload.type === 'CONNECT').map(r => r.dest)
    await until(() => connects().length === 2, 'app CONNECT')
    assert.deepEqual(connects(), ['receiver-0', t.device.app!.transportId])
    await t.conn.load(fileRequest(t.media.base))
  } finally {
    await t.teardown()
  }
})

test('app stopped with the TV remote closes the connection by the receiver', async () => {
  const t = await setup()
  try {
    await t.conn.open()
    await t.conn.load(fileRequest(t.media.base))
    t.device.stopAppFromRemote()
    await until(() => t.closed.length === 1, 'closed')
    assert.equal(t.closed[0]!.byReceiver, true)
    assert.match(t.closed[0]!.reason, /stopped on Mock TV/)
    await assert.rejects(t.conn.play(), /closed/)
  } finally {
    await t.teardown()
  }
  assert.equal(t.closed.length, 1, 'close() after loss emits nothing more')
})

test('another sender taking over the player closes by the receiver', async () => {
  const t = await setup()
  try {
    await t.conn.open()
    await t.conn.load(fileRequest(t.media.base))
    await until(() => t.last()?.state === 'playing')
    t.device.takeover()
    await until(() => t.closed.length === 1, 'closed')
    assert.equal(t.closed[0]!.byReceiver, true)
    assert.match(t.closed[0]!.reason, /Another device/)
  } finally {
    await t.teardown()
  }
})

test('another app launched on the device closes by the receiver', async () => {
  const t = await setup()
  try {
    await t.conn.open()
    t.device.otherApp()
    await until(() => t.closed.length === 1, 'closed')
    assert.equal(t.closed[0]!.byReceiver, true)
    assert.match(t.closed[0]!.reason, /another app/)
  } finally {
    await t.teardown()
  }
})

test('a newer load supersedes an unanswered one; reloading the same URL keeps working', async () => {
  const t = await setup({ loadReplyDelayMs: 150, quietLoad: true })
  try {
    await t.conn.open()
    const first = t.conn.load(fileRequest(t.media.base))
    const firstResult = first.then(() => 'ok', err => String(err.code))
    await new Promise(r => setTimeout(r, 60))
    await t.conn.load(fileRequest(t.media.base, { startSec: 50 }))
    assert.equal(await firstResult, 'cancelled')
    await until(() => t.last()?.state === 'playing')
    await new Promise(r => setTimeout(r, 300))
    assert.deepEqual(t.closed, [], 'our own replaced media must not look like a takeover')
    assert.equal(t.device.media!.currentTime, 50)
  } finally {
    await t.teardown()
  }
})

test('stop() while the LOAD is unanswered stops the media once the device answers', async () => {
  for (const wait of [60, 500]) {
    // 60 ms: before the reply; 500 ms: after the optimistic accept (400 ms), still before the reply.
    const t = await setup({ loadReplyDelayMs: 700, quietLoad: true })
    try {
      await t.conn.open()
      const loading = t.conn.load(fileRequest(t.media.base)).then(() => 'ok', err => String(err.code))
      await new Promise(r => setTimeout(r, wait))
      await t.conn.stop()
      assert.equal(await loading, wait < 400 ? 'cancelled' : 'ok')
      await until(() => t.device.types(NS.media).includes('STOP'), `media STOP after a stop at ${wait} ms`)
      await until(() => t.device.media === null, 'nothing left playing on the device')
      assert.equal(t.last()!.state, 'idle')
      assert.deepEqual(t.closed, [])
    } finally {
      await t.teardown()
    }
  }
})

test('a load after a stop is not stopped by the late answer to the cancelled LOAD', async () => {
  const t = await setup({ loadReplyDelayMs: 300, quietLoad: true })
  try {
    await t.conn.open()
    const first = t.conn.load(fileRequest(t.media.base)).catch(() => undefined)
    await new Promise(r => setTimeout(r, 60))
    await t.conn.stop()
    await t.conn.load(fileRequest(t.media.base, { startSec: 30 }))
    await first
    await until(() => t.last()?.state === 'playing')
    await new Promise(r => setTimeout(r, 300))
    assert.ok(!t.device.types(NS.media).includes('STOP'))
    assert.equal(t.device.media?.playerState, 'PLAYING')
  } finally {
    await t.teardown()
  }
})

test('a slow LOAD reply is accepted optimistically and reported later', async () => {
  const t = await setup({ loadReplyDelayMs: 900, quietLoad: true })
  try {
    await t.conn.open()
    const started = Date.now()
    await t.conn.load(fileRequest(t.media.base))
    const waited = Date.now() - started
    assert.ok(waited >= 350 && waited < 850, `resolved after ${waited} ms`)
    assert.equal(t.last()!.state, 'loading')
    await until(() => t.last()?.state === 'playing', 'playing after the late reply')
  } finally {
    await t.teardown()
  }
})

test('LOAD_FAILED rejects the load with a plain sentence', async () => {
  const t = await setup()
  try {
    await t.conn.open()
    t.device.failNextLoad = true
    await assert.rejects(t.conn.load(fileRequest(t.media.base)), (err: any) => err.code === 'rejected' && /cannot play "Holiday"/.test(err.message))
    // An unreachable URL fails the same way.
    await assert.rejects(t.conn.load(fileRequest('http://127.0.0.1:1')), (err: any) => err.code === 'rejected')
    // The connection stays usable.
    await t.conn.load(fileRequest(t.media.base))
  } finally {
    await t.teardown()
  }
})

test('a silent device is declared dead by the heartbeat', async () => {
  const t = await setup({}, { pingMs: 50, deadMs: 300 })
  try {
    await t.conn.open()
    await t.conn.load(fileRequest(t.media.base))
    t.device.silent = true
    const pending = t.conn.pause().then(() => 'ok', err => String(err.code))
    await until(() => t.closed.length === 1, 'closed')
    assert.equal(t.closed[0]!.byReceiver, false)
    assert.equal(await pending, 'closed')
  } finally {
    await t.teardown()
  }
})

test('a dropped socket closes the connection (not by the receiver)', async () => {
  const t = await setup()
  try {
    await t.conn.open()
    t.device.dropAll()
    await until(() => t.closed.length === 1, 'closed')
    assert.equal(t.closed[0]!.byReceiver, false)
    await t.conn.close()
    await t.conn.close()
    assert.equal(t.closed.length, 1)
  } finally {
    await t.teardown()
  }
})

test('fixed volume and unreachable devices give plain errors', async () => {
  const t = await setup({ volumeControl: 'fixed' })
  try {
    await t.conn.open()
    await assert.rejects(t.conn.setVolume(0.5), /cannot be changed/)
  } finally {
    await t.teardown()
  }
  const port = t.device.port
  const dead = new CastConnection({ id: 'cast:x', name: 'Gone TV', host: '127.0.0.1', port }, nullLogger, { connectMs: 500 })
  await assert.rejects(dead.open(), (err: any) => err.code === 'unreachable' && /Gone TV could not be reached/.test(err.message))
})

test('probe: answers for a Cast device, nothing for plain HTTP on the port', async () => {
  const device = await new MockCastDevice().start()
  const info = createServer((req, res) => {
    if (req.url?.startsWith('/setup/eureka_info')) {
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ name: 'Bedroom TV', ssdp_udn: '01234567-89ab-cdef-0123-456789abcdef', device_info: { model_name: 'Chromecast', manufacturer: 'Google Inc.', capabilities: { display_supported: true } } }))
    } else res.writeHead(404).end()
  })
  await new Promise<void>(r => info.listen(0, '127.0.0.1', r))
  const signal = new AbortController().signal
  try {
    const found = await probeCast('127.0.0.1', signal, nullLogger, { port: device.port, infoPort: (info.address() as AddressInfo).port })
    assert.equal(found.length, 1)
    assert.equal(found[0]!.id, 'cast:0123456789abcdef0123456789abcdef')
    assert.equal(found[0]!.name, 'Bedroom TV')
    assert.equal(found[0]!.kind, 'tv')
    // Plain HTTP (like a DIAL server) on the port is not a Cast device.
    const httpPort = (info.address() as AddressInfo).port
    assert.deepEqual(await probeCast('127.0.0.1', signal, nullLogger, { port: httpPort, infoPort: httpPort }), [])
    // Nothing listening.
    const closedPort = await new Promise<number>(r => {
      const s = createTcpServer().listen(0, '127.0.0.1', () => {
        const p = (s.address() as AddressInfo).port
        s.close(() => r(p))
      })
    })
    assert.deepEqual(await probeCast('127.0.0.1', signal, nullLogger, { port: closedPort, infoPort: closedPort }), [])
    // An aborted probe returns at once.
    assert.deepEqual(await probeCast('127.0.0.1', AbortSignal.abort(), nullLogger, { port: device.port }), [])
  } finally {
    await device.stop()
    await new Promise(r => info.close(r))
  }
})

test('driver connect() returns a working connection', async () => {
  const device = await new MockCastDevice().start()
  const driver = makeCastDriver({ log: nullLogger }, FAST)
  try {
    const conn = await driver.connect(receiverFor(device), null)
    assert.ok(device.app)
    await conn.close()
    assert.equal(device.app, null)
  } finally {
    await device.stop()
  }
})
