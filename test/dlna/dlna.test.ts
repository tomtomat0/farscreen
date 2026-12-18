import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { createDlnaDriver } from '../../src/main/receivers/dlna/index.ts'
import { DlnaConnection } from '../../src/main/receivers/dlna/connection.ts'
import { didlFor, formatTime, matchMime, parseDescription, parseTime } from '../../src/main/receivers/dlna/describe.ts'
import { find, parseXml } from '../../src/main/receivers/dlna/xml.ts'
import { dlnaContentFeatures } from '../../src/main/core/dlna-features.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import type { LoadRequest } from '../../src/main/core/types.ts'
import type { PlaybackStatus, Receiver } from '../../src/shared/model.ts'

const service = (n: string): string =>
  `<service><serviceType>urn:schemas-upnp-org:service:${n}:1</serviceType><SCPDURL>/${n}.xml</SCPDURL><controlURL>/ctl/${n}</controlURL></service>`

const DESCRIPTION = `<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><URLBase>http://10.9.9.9:1/</URLBase>
<device><deviceType>urn:x:device:Basic:1</deviceType><friendlyName>Outer</friendlyName><UDN>uuid:outer</UDN><deviceList>
<device><friendlyName>Den &amp; Co TV</friendlyName><modelName>M1</modelName><UDN>uuid:abc-1</UDN>
<serviceList>${service('AVTransport')}${service('RenderingControl')}${service('ConnectionManager')}</serviceList></device></deviceList></device></root>`

const SCPD =
  '<scpd><serviceStateTable><stateVariable><name>Volume</name><allowedValueRange><minimum>0</minimum><maximum>40</maximum></allowedValueRange></stateVariable></serviceStateTable></scpd>'

const SINK = ['video/mp4:*', 'video/x-mkv:*', 'audio/mpeg:DLNA.ORG_PN=MP3', 'image/jpeg:*', 'video/mpeg:*'].map(m => `http-get:*:${m}`).join(',')

/** Mock TV: a UPnP renderer whose transport state the test drives. */
async function mockTv(opts: { rejectMetadata?: boolean } = {}) {
  const tv = { state: 'STOPPED', pos: 0, dur: 100, volume: 20, uri: '', meta: '' }
  const server = createServer((req, res) => {
    let body = ''
    req.on('data', d => (body += d))
    req.on('end', () => {
      if (req.url === '/desc.xml') return res.end(DESCRIPTION)
      if (req.url === '/RenderingControl.xml') return res.end(SCPD)
      const action = /^"urn:schemas-upnp-org:service:\w+:1#(\w+)"$/.exec(String(req.headers.soapaction))![1]!
      const args = find(parseXml(body), action)!
      const arg = (n: string): string => args.children.find(c => c.name === n)?.text ?? ''
      let out = ''
      if (action === 'GetProtocolInfo') out = `<Source></Source><Sink>${SINK}</Sink>`
      if (action === 'GetVolume') out = `<CurrentVolume>${tv.volume}</CurrentVolume>`
      if (action === 'GetMute') out = '<CurrentMute>0</CurrentMute>'
      if (action === 'SetVolume') tv.volume = Number(arg('DesiredVolume'))
      if (action === 'SetAVTransportURI') {
        if (opts.rejectMetadata && arg('CurrentURIMetaData')) {
          res.statusCode = 500
          return res.end('<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>402</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>')
        }
        tv.uri = arg('CurrentURI')
        tv.meta = arg('CurrentURIMetaData')
      }
      if (action === 'Play') tv.state = 'PLAYING'
      if (action === 'Pause') tv.state = 'PAUSED_PLAYBACK'
      if (action === 'Stop') tv.state = 'STOPPED'
      if (action === 'Seek') tv.pos = parseTime(arg('Target'))!
      if (action === 'GetTransportInfo') out = `<CurrentTransportState>${tv.state}</CurrentTransportState>`
      if (action === 'GetPositionInfo') out = `<TrackDuration>${formatTime(tv.dur)}</TrackDuration><RelTime>${formatTime(tv.pos)}</RelTime>`
      res.end(`<?xml version="1.0"?><s:Envelope xmlns:s="x"><s:Body><u:${action}Response xmlns:u="y">${out}</u:${action}Response></s:Body></s:Envelope>`)
    })
  })
  await new Promise<void>(r => server.listen(0, '127.0.0.1', r))
  const location = `http://127.0.0.1:${(server.address() as AddressInfo).port}/desc.xml`
  return { tv, location, close: () => new Promise(r => server.close(r)) }
}

const driver = createDlnaDriver({ log: nullLogger } as never)
const signal = new AbortController().signal
const ssdp = (location: string, address = '127.0.0.1') => ({
  address, location, target: 'urn:schemas-upnp-org:device:MediaRenderer:1', usn: '', server: '', headers: {},
})
const request: LoadRequest = {
  url: 'http://1.2.3.4/a?x=1&y=2', mime: 'video/mp4; codecs="avc1.640028"', kind: 'video', live: false,
  title: 'A <b> & c', seekable: true, durationSec: 100, sizeBytes: 5,
}
const until = async (ok: () => boolean): Promise<void> => {
  for (let i = 0; i < 300 && !ok(); i++) await new Promise(r => setTimeout(r, 10))
  assert.ok(ok(), 'condition not reached')
}

test('describes a nested renderer, ignores a stale URLBase and foreign hosts', async () => {
  const m = await mockTv()
  const d = (await driver.fromSsdp!(ssdp(m.location), signal))!
  assert.equal(d.id, 'dlna:abc-1')
  assert.equal(d.name, 'Den & Co TV')
  assert.ok(d.meta.avUrl!.startsWith('http://127.0.0.1:'))
  assert.ok(d.capabilities.liveVideo && d.capabilities.volume)
  assert.equal(d.capabilities.subtitles, true, 'a TV is offered subtitle tracks')
  assert.equal(await driver.fromSsdp!(ssdp(m.location, '10.0.0.5'), signal), null)
  assert.equal(parseDescription('<root><device/></root>', m.location), null)
  const r = d as Receiver
  const mkv = { kind: 'video', mime: 'video/x-matroska', videoCodec: 'h264', audioCodec: 'ac3' }
  assert.deepEqual(driver.mediaSupport(r, mkv as never), { mode: 'direct', mime: 'video/x-mkv' })
  assert.equal(driver.mediaSupport(r, { kind: 'video', mime: 'video/webm', videoCodec: 'vp9' } as never).mode, 'convert')
  assert.equal((driver.liveFormats(r, { video: true, audio: true })[0] as { container: string }).container, 'mpegts')
  await m.close()
})

test('load, resume position, volume scale, end of file, stop on the TV', async () => {
  const m = await mockTv({ rejectMetadata: true })
  const r = (await driver.fromSsdp!(ssdp(m.location), signal)) as Receiver
  const c = new DlnaConnection(r, nullLogger, 15)
  const seen: PlaybackStatus[] = []
  const closed: boolean[] = []
  let volume: number | null = null
  c.on('playback', s => seen.push(s))
  c.on('closed', i => closed.push(i.byReceiver))
  c.on('volume', l => (volume = l))
  await c.open()
  await until(() => volume === 0.5)
  await c.setVolume(1)
  assert.equal(m.tv.volume, 40)
  await c.load({ ...request, startSec: 42 })
  assert.equal(m.tv.uri, request.url)
  assert.equal(m.tv.meta, '')
  await until(() => m.tv.pos === 42)
  await until(() => seen.at(-1)?.state === 'playing' && seen.at(-1)?.positionSec === 42)
  await c.pause()
  await until(() => seen.at(-1)?.state === 'paused')
  await c.play()
  m.tv.pos = 99
  await until(() => seen.at(-1)?.positionSec === 99)
  m.tv.state = 'STOPPED'
  await until(() => seen.at(-1)?.state === 'ended')
  assert.deepEqual(closed, [])
  m.tv.pos = 10
  await c.load(request)
  await until(() => seen.at(-1)?.state === 'playing')
  m.tv.state = 'STOPPED'
  await until(() => closed.length === 1)
  assert.equal(closed[0], true)
  await m.close()
})

test('length unknown: a stop on the TV ends the session, it is not the end of the file', async () => {
  const m = await mockTv()
  m.tv.dur = 0 // the TV reports 0:00:00 and the request has no length either
  const r = (await driver.fromSsdp!(ssdp(m.location), signal)) as Receiver
  const c = new DlnaConnection(r, nullLogger, 15)
  const seen: PlaybackStatus[] = []
  const closed: boolean[] = []
  c.on('playback', s => seen.push(s))
  c.on('closed', i => closed.push(i.byReceiver))
  await c.open()
  const { durationSec: _length, ...unknown } = request
  await c.load(unknown)
  m.tv.pos = 30
  await until(() => seen.at(-1)?.state === 'playing' && seen.at(-1)?.durationSec === null)
  m.tv.state = 'STOPPED'
  await until(() => closed.length === 1)
  assert.deepEqual(closed, [true])
  assert.equal(seen.some(s => s.state === 'ended'), false, 'not taken for the end, so no next file starts')
  await c.close()
  await m.close()
})

test('a vanished device is reported as lost and close is idempotent', async () => {
  const m = await mockTv()
  const r = (await driver.fromSsdp!(ssdp(m.location), signal)) as Receiver
  const c = new DlnaConnection(r, nullLogger, 10)
  const closed: boolean[] = []
  c.on('closed', i => closed.push(i.byReceiver))
  await c.open()
  await c.load(request)
  await m.close()
  await until(() => closed.length === 1)
  await c.close()
  await c.close()
  assert.deepEqual(closed, [false])
})

test('formats', () => {
  assert.equal(formatTime(3725.9), '1:02:05')
  assert.equal(parseTime('01:02:05.5'), 3725.5)
  assert.equal(parseTime('NOT_IMPLEMENTED'), null)
  assert.equal(matchMime(['video/*'], 'video/webm'), 'video/webm')
  assert.equal(matchMime(['audio/mpeg'], 'video/webm'), null)
  assert.match(dlnaContentFeatures({ seekable: true, live: false }), /^DLNA\.ORG_OP=01;DLNA\.ORG_CI=0;DLNA\.ORG_FLAGS=017000000{24}$/)
  const item = parseXml(didlFor(request, 'video/mp4'))
  assert.equal(find(item, 'title')!.text, request.title)
  assert.equal(find(item, 'res')!.text, request.url)
})

test('XML reader: tolerant of odd markup and linear on unterminated markup', () => {
  const doc = parseXml('<?xml version="1.0"?><!-- c --><a x="1>2" y=\'3\'><b/>x &amp; y<c><![CDATA[<raw>]]></c></a></z><d:e>t</d:e>')
  const a = find(doc, 'a')!
  assert.equal(a.children.map(c => c.name).join(), 'b,c')
  assert.equal(a.text, 'x & y')
  assert.equal(find(doc, 'c')!.text, '<raw>')
  assert.equal(find(doc, 'e')!.text, 't')
  // A bare '<' in text is dropped; the markup after it still counts.
  const loose = parseXml('<a>x < y</a><b/></ a>')
  assert.equal(loose.children.map(c => c.name).join(), 'a,b')
  assert.equal(loose.children[0]!.text, 'x  y')
  const n = 1 << 20
  for (const hostile of ['<' + 'a'.repeat(n), '<!'.repeat(n / 2), '<!--'.repeat(n / 4), '<![CDATA['.repeat(n / 9), '<a b="'.repeat(n / 6), '</'.repeat(n / 2), '<<'.repeat(n / 2)]) {
    const started = Date.now()
    parseXml(hostile)
    assert.ok(Date.now() - started < 1000, `${JSON.stringify(hostile.slice(0, 12))}: ${Date.now() - started} ms`)
  }
})

const renderer = (sink: string[], meta: Record<string, string> = {}): Receiver => ({
  id: 'dlna:x', family: 'dlna', name: 'R', kind: 'tv', host: '127.0.0.1', port: 1, auth: 'none',
  capabilities: { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds' },
  paired: false, source: 'ssdp', online: true, lastSeen: 0, meta: { sink: sink.join(','), ...meta },
} as Receiver)

test('conversion targets follow what the renderer lists', () => {
  const item = (o: Record<string, unknown>) => ({ id: 'i', path: 'p', name: 'n', title: 't', sizeBytes: 1, subtitles: [], ...o }) as never
  const mkv = item({ kind: 'video', mime: 'video/x-matroska', videoCodec: 'vp9', audioCodec: 'opus' })
  const flac = item({ kind: 'audio', mime: 'audio/x-ape', audioCodec: 'ape' })
  const target = (r: Receiver, i: never) => {
    const s = driver.mediaSupport(r, i)
    assert.equal(s.mode, 'convert')
    return s.mode === 'convert' ? s.target.container : null
  }
  // MP4-only renderer: an MP4 rendition, not MPEG-TS it would refuse.
  assert.equal(target(renderer(['video/mp4', 'audio/mpeg', 'audio/mp4']), mkv), 'mp4')
  assert.equal(target(renderer(['video/mp4', 'video/mpeg', 'audio/mpeg']), mkv), 'mpegts')
  assert.equal(target(renderer(['video/mp2t']), mkv), 'mpegts')
  assert.equal(target(renderer(['video/*']), mkv), 'mpegts')
  // Sound: MP3 unless only AAC is listed.
  assert.equal(target(renderer(['audio/mpeg', 'audio/mp4']), flac), 'mp3')
  assert.equal(target(renderer(['audio/mp4', 'video/mp4']), flac), 'mp4')
  const aac = driver.mediaSupport(renderer(['audio/mp4']), flac)
  assert.ok(aac.mode === 'convert' && aac.target.videoCodec === null && aac.target.audioCodec === 'aac')
})

test('live sound is offered only in formats the renderer lists', () => {
  const audio = { video: false, audio: true }
  assert.deepEqual(driver.liveFormats(renderer(['audio/mpeg', 'audio/l16', 'audio/wav']), audio), [])
  assert.deepEqual(driver.liveFormats(renderer(['audio/mp4', 'audio/mpeg']), audio).map(f => f.transport === 'live-http' && f.container), ['mp4'])
  assert.deepEqual(driver.liveFormats(renderer(['video/mpeg', 'audio/mpeg']), audio).map(f => f.transport === 'live-http' && f.container), ['mpegts'])
  assert.deepEqual(driver.liveFormats(renderer(['*']), audio).map(f => f.transport === 'live-http' && f.container), ['mp4', 'mpegts'])
  // A renderer that never said what it plays still gets the usual attempt.
  assert.deepEqual(driver.liveFormats(renderer(['video/mp4', 'video/mpeg', 'audio/mpeg', 'image/jpeg'], { sinkAssumed: '1' }), audio)
    .map(f => f.transport === 'live-http' && f.container), ['mp4'])
})

test('a speaker that lists only MP3, LPCM and WAV is not offered live sound', async () => {
  const sink = ['audio/mpeg', 'audio/L16;rate=44100;channels=2', 'audio/wav'].map(m => `http-get:*:${m}:*`).join(',')
  const server = createServer((req, res) => {
    let body = ''
    req.on('data', d => (body += d))
    req.on('end', () => {
      if (req.url === '/desc.xml') return res.end(DESCRIPTION)
      if (/GetProtocolInfo/.test(String(req.headers.soapaction))) {
        return res.end(`<s:Envelope xmlns:s="x"><s:Body><u:GetProtocolInfoResponse xmlns:u="y"><Source></Source><Sink>${sink}</Sink></u:GetProtocolInfoResponse></s:Body></s:Envelope>`)
      }
      res.statusCode = 500
      res.end()
    })
  })
  await new Promise<void>(r => server.listen(0, '127.0.0.1', r))
  try {
    const location = `http://127.0.0.1:${(server.address() as AddressInfo).port}/desc.xml`
    const draft = (await driver.fromSsdp!(ssdp(location), signal))!
    assert.equal(draft.kind, 'speaker')
    assert.ok(draft.capabilities.mediaAudio)
    assert.equal(draft.capabilities.liveAudio, false)
    assert.equal(draft.capabilities.subtitles, false, 'a speaker is not')
  } finally {
    await new Promise(r => server.close(r))
  }
})
