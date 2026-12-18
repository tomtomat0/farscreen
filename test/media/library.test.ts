import { test } from 'node:test'
import assert from 'node:assert/strict'
import { mkdirSync, rmSync, statSync } from 'node:fs'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { join } from 'node:path'
import { capabilities } from '../../src/main/core/types.ts'
import type { LoadRequest, MediaSupport, ReceiverDriver } from '../../src/main/core/types.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { createDlnaDriver } from '../../src/main/receivers/dlna/index.ts'
import { DlnaConnection } from '../../src/main/receivers/dlna/connection.ts'
import { find, parseXml } from '../../src/main/receivers/dlna/xml.ts'
import type { MediaItem, Receiver } from '../../src/shared/model.ts'
import { FFMPEG, FFPROBE, createRig, fetchRaw, sleep, until } from './rig.ts'
import type { Fetched } from './rig.ts'
import * as f from './fixtures.ts'

const SINK = ['video/mp4', 'video/mpeg', 'video/mp2t', 'audio/mpeg', 'image/jpeg'].map(m => `http-get:*:${m}:*`).join(',')

function tv(meta: Record<string, string> = {}): Receiver {
  return {
    id: 'dlna:uuid:tv', family: 'dlna', name: 'Living Room TV', kind: 'tv', host: '127.0.0.1', port: 1,
    capabilities: capabilities({ liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, subtitles: true }),
    auth: 'none', paired: false, source: 'ssdp', online: true, lastSeen: 0, meta: { sink: SINK.split(',').map(e => e.split(':')[2]).join(','), ...meta },
  }
}

const browser: Receiver = { ...tv(), id: 'browser:x', family: 'browser', name: 'Phone', host: '' }
const dlna = createDlnaDriver({ log: nullLogger } as never)

function fakeDriver(support: MediaSupport, live = true): ReceiverDriver {
  return {
    family: 'browser',
    mediaSupport: () => support,
    liveFormats: () => (live ? [{ transport: 'webrtc' }] : []),
    connect: async () => {
      throw new Error('not used')
    },
  }
}

/** A UPnP renderer that, like a TV, downloads what it is told to play. */
async function mockTv() {
  const state = { uri: '', meta: '', transport: 'STOPPED', head: null as Fetched | null, get: null as Fetched | null, sub: null as Fetched | null }
  const server = createServer((req, res) => {
    let body = ''
    req.on('data', d => (body += d))
    req.on('end', () => {
      const action = /#(\w+)"$/.exec(String(req.headers.soapaction))?.[1] ?? ''
      const args = find(parseXml(body), action)
      const arg = (n: string): string => args?.children.find(c => c.name === n)?.text ?? ''
      let out = ''
      if (action === 'SetAVTransportURI') {
        state.uri = arg('CurrentURI')
        state.meta = arg('CurrentURIMetaData')
        void (async () => {
          state.head = await fetchRaw(state.uri, { method: 'HEAD', headers: { 'getcontentFeatures.dlna.org': '1' } })
          state.get = await fetchRaw(state.uri, { headers: { Range: 'bytes=0-', 'transferMode.dlna.org': 'Streaming' }, maxBytes: 8192 })
          const caption = state.head.headers['captioninfo.sec']
          if (typeof caption === 'string') state.sub = await fetchRaw(caption)
        })()
      }
      if (action === 'Play') state.transport = 'PLAYING'
      if (action === 'Stop') state.transport = 'STOPPED'
      if (action === 'GetTransportInfo') out = `<CurrentTransportState>${state.transport}</CurrentTransportState>`
      if (action === 'GetPositionInfo') out = '<TrackDuration>0:01:00</TrackDuration><RelTime>0:00:01</RelTime>'
      res.end(`<?xml version="1.0"?><s:Envelope xmlns:s="x"><s:Body><u:${action}Response xmlns:u="y">${out}</u:${action}Response></s:Body></s:Envelope>`)
    })
  })
  await new Promise<void>(r => server.listen(0, '127.0.0.1', r))
  const port = (server.address() as AddressInfo).port
  const meta = { avUrl: `http://127.0.0.1:${port}/ctl`, avType: 'urn:schemas-upnp-org:service:AVTransport:1' }
  return { state, meta, close: () => new Promise<void>(r => server.close(() => r())) }
}

test('adding files: probing, sidecars, cover art, refusals and the notice for skipped files', async () => {
  const rig = await createRig({ ffmpeg: false })
  try {
    await rig.library.refreshTools()
    const movie = rig.file('Movie.mkv', f.mkv())
    rig.file('Movie.en.srt', '1\n00:00:01,000 --> 00:00:02,000\nHi\n')
    rig.file('Movie.en.forced.srt', '1\n00:00:01,000 --> 00:00:02,000\nHi\n')
    const song = rig.file('Song.mp3', f.mp3({ xingFrames: 100, title: 'My Song', cover: f.jpeg(5, 5) }))
    const photo = rig.file('Photo.JPG', f.jpeg(640, 480))
    const heic = rig.file('IMG_0001.HEIC', f.heic())
    mkdirSync(join(rig.dir, 'Folder'))
    const r = await rig.bus.execute({ type: 'media.add', paths: [movie, song, photo, heic, join(rig.dir, 'Folder'), join(rig.dir, 'gone.mp4'), 'relative.mp4'] }, 'panel')
    assert.equal(r.ok, true)
    const notice = rig.notices.list()[0]
    assert.match(notice!.text, /^4 files were skipped\. "IMG_0001\.HEIC" is a HEIC picture/)
    const [m, s, p] = rig.library.items
    assert.equal(rig.library.items.length, 3)
    assert.deepEqual([m!.kind, m!.videoCodec, m!.audioCodec, m!.audioChannels, m!.durationSec, m!.title, m!.width], ['video', 'h264', 'eac3', 6, 125, 'Big Film', 1280])
    // Embedded subtitles need ffmpeg, which is missing here.
    assert.deepEqual(m!.subtitles.map(t => [t.label, t.language, t.origin]), [['English', 'en', 'sidecar'], ['English (forced)', 'en', 'sidecar']])
    assert.equal(m!.audioTracks?.[0]?.language, 'de')
    assert.deepEqual([s!.kind, s!.title, s!.mime], ['audio', 'My Song', 'audio/mpeg'])
    assert.deepEqual([p!.kind, p!.mime, p!.width, p!.height, p!.subtitles], ['image', 'image/jpeg', 640, 480, []])
    const none = await rig.bus.execute({ type: 'media.add', paths: [heic] }, 'panel')
    assert.equal(none.ok, false)
    assert.match(none.error!, /HEIC picture.*Save it as JPEG/)
    assert.equal((await rig.bus.execute({ type: 'media.add', paths: 'x' as never }, 'panel')).ok, false)
    assert.equal(rig.state.snapshot().tools.ffmpegPath, null)
  } finally {
    await rig.stop()
  }
})

test('the queue survives a restart (paths only, re-probed); commands; remove current; play right away', async () => {
  const rig = await createRig({ ffmpeg: false })
  try {
    await rig.library.refreshTools()
    const paths = ['a.mp4', 'b.mp3', 'c.flac'].map((n, i) => rig.file(n, i === 0 ? f.mp4() : i === 1 ? f.mp3() : f.flac()))
    const played: string[] = []
    rig.bus.register('media.play', c => void played.push(c.itemId!))
    assert.equal((await rig.bus.execute({ type: 'media.add', paths, play: true }, 'panel')).ok, true)
    const [a, b, c] = rig.library.items as [MediaItem, MediaItem, MediaItem]
    assert.deepEqual(played, [a.id])
    await rig.bus.execute({ type: 'media.move', itemId: c.id, toIndex: 0 }, 'remote')
    assert.deepEqual(rig.library.items.map(i => i.id), [c.id, a.id, b.id])
    assert.equal((await rig.bus.execute({ type: 'media.setRepeat', repeat: 'bogus' as never }, 'remote')).ok, false)
    await rig.bus.execute({ type: 'media.setRepeat', repeat: 'all' }, 'remote')
    rig.library.setCurrent(a.id)
    assert.equal(rig.library.nextItem(false)?.id, b.id)
    assert.equal(rig.library.previousItem()?.id, c.id)
    await rig.bus.execute({ type: 'media.remove', itemId: a.id }, 'remote')
    assert.equal(rig.library.currentId, null)
    assert.equal(rig.library.nextItem(true)?.id, b.id)
    assert.deepEqual(rig.store.getValue('media.queue', null), { version: 1, paths: [paths[2], paths[1]], repeat: 'all', shuffle: false })

    // Restart: same store, a file disappeared meanwhile.
    rmSync(paths[1]!)
    const again = rig.newLibrary()
    assert.equal(again.items.length, 0) // the factory does no I/O
    await again.refreshTools()
    const added = await again.add([paths[0]!]) // waits for the restore, lands after it
    assert.deepEqual(again.items.map(i => i.path), [paths[2], paths[0]])
    assert.equal(added[0]!.path, paths[0])
    assert.equal(again.repeat, 'all')
    assert.notEqual(again.items[0]!.id, c.id)
    await rig.bus.execute({ type: 'media.clear' }, 'remote')
    assert.deepEqual(again.items, [])
    assert.deepEqual(rig.store.getValue<{ paths: string[] }>('media.queue', { paths: ['x'] }).paths, [])
    again.dispose()
    rig.store.setValue('media.queue', { version: 1, paths: [paths[2], paths[0]], repeat: 'off', shuffle: false })
    // Changes before the saved queue was read back must not overwrite it.
    const early = rig.newLibrary()
    early.setShuffle(true)
    early.setRepeat('off')
    assert.equal(rig.store.getValue<{ paths: string[] }>('media.queue', { paths: [] }).paths.length, 2)
    early.dispose()
    // Adding without refreshTools() first still restores before adding (no duplicates later).
    const direct = rig.newLibrary()
    await direct.add([paths[0]!])
    assert.deepEqual(direct.items.map(i => i.path), [paths[2], paths[0], paths[0]])
    direct.dispose()

  } finally {
    await rig.stop()
  }
})

test('DLNA TV plays a file as it is: contentFeatures, ranges, subtitles, cover art, release', async () => {
  const rig = await createRig({ ffmpeg: false })
  const m = await mockTv()
  try {
    await rig.library.refreshTools()
    const movie = rig.file('Clip.mp4', f.mp4({ durationSec: 60 }))
    rig.file('Clip.de.srt', '1\n00:00:01,000 --> 00:00:02,000\nHallo\n')
    const song = rig.file('Track.mp3', f.mp3({ xingFrames: 100, title: 'Track', cover: f.jpeg(3, 3) }))
    const [clip, track] = await rig.library.add([movie, song])
    rig.library.setCurrent(clip!.id)
    rig.library.setSubtitle(clip!.subtitles[0]!.id)
    const receiver = tv(m.meta)
    const prepared = await rig.library.prepare(clip!, receiver, dlna, 12)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    const { request } = prepared
    assert.deepEqual([request.mime, request.seekable, request.startSec, request.durationSec, request.sizeBytes, prepared.converted], ['video/mp4', true, 12, 60, statSync(movie).size, false])
    assert.deepEqual(request.subtitles!.map(s => [s.label, s.language]), [['German', 'de']])
    assert.equal(request.activeSubtitle, 0)
    assert.ok(request.url.startsWith(rig.base + '/media/'))

    const conn = new DlnaConnection(receiver, nullLogger, 20)
    await conn.load(request)
    await until(() => m.state.sub !== null)
    const { head, get, sub } = m.state
    assert.equal(head!.status, 200)
    assert.match(String(head!.headers['contentfeatures.dlna.org']), /^DLNA\.ORG_OP=01;DLNA\.ORG_CI=0;/)
    assert.equal(head!.headers['transfermode.dlna.org'], 'Streaming')
    assert.equal(get!.status, 206)
    assert.deepEqual(get!.body, f.mp4({ durationSec: 60 }).subarray(0, get!.body.length))
    assert.equal(sub!.status, 200)
    assert.equal(sub!.body.toString(), 'WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHallo\n')
    const didl = parseXml(m.state.meta)
    assert.equal(find(didl, 'res')!.text, request.url)
    assert.ok(find(didl, 'CaptionInfoEx'))
    await conn.close()

    // Music: cover art from the ID3 tag.
    const music = await rig.library.prepare(track!, receiver, dlna, 0)
    assert.equal(music.mode, 'url')
    if (music.mode !== 'url') return
    const art = await fetchRaw(music.request.artUrl!)
    assert.deepEqual(art.body, f.jpeg(3, 3))
    assert.equal(rig.library.activeDeliveries, 2)
    prepared.dispose()
    prepared.dispose()
    music.dispose()
    assert.equal((await fetchRaw(request.url)).status, 404)
    assert.equal((await fetchRaw(music.request.artUrl!)).status, 404)
    assert.equal(rig.library.activeDeliveries, 0)
  } finally {
    await m.close()
    await rig.stop()
  }
})

test('conversion for a TV: ffmpeg arguments, -ss, 5.1 kept, one process per stream, killed on hang-up and release', async () => {
  const rig = await createRig()
  const m = await mockTv()
  try {
    await rig.library.refreshTools()
    assert.deepEqual(rig.state.snapshot().tools, { ffmpegPath: FFMPEG, ffmpegVersion: '7.1-fake', ffprobePath: FFPROBE })
    const path = rig.file('Film.mkv', f.mkv())
    const [film] = await rig.library.add([path])
    // ffprobe is "installed" but knows nothing about the file: the header data stays.
    assert.equal(film!.audioCodec, 'eac3')
    const receiver = tv(m.meta)
    const support = dlna.mediaSupport(receiver, film!)
    assert.equal(support.mode, 'convert')
    const prepared = await rig.library.prepare(film!, receiver, dlna, 30)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    const { request } = prepared
    assert.deepEqual([request.mime, request.seekable, request.startSec, request.durationSec, prepared.converted], ['video/mp2t', false, undefined, 95, true])
    assert.match(request.url, /\/media\/[\w-]{20,}\/stream\.ts$/)
    // Embedded text subtitles are offered once ffmpeg exists; bitmap ones are not.
    assert.deepEqual(film!.subtitles.map(s => [s.label, s.origin]), [['English SDH', 'embedded']])
    // They are extracted at the file's own times (no -ss: that would snap to a key frame) and
    // shifted by the 30 s the conversion starts at.
    const track = request.subtitles?.[0]
    assert.ok(track, 'the TV shows subtitles, so the track is offered')
    const vtt = await fetchRaw(track.url)
    assert.equal(vtt.body.toString(), 'WEBVTT\n\n00:00:05.000 --> 00:00:06.500\nLater on\n')
    const extraction = rig.ff.children.find(c => c.args.includes('webvtt'))!
    assert.equal(extraction.args.includes('-ss'), false)

    const head = await fetchRaw(request.url, { method: 'HEAD' })
    assert.equal(head.status, 200)
    assert.equal(rig.ff.conversions().length, 0, 'HEAD must not start ffmpeg')
    assert.match(String(head.headers['contentfeatures.dlna.org']), /^DLNA\.ORG_OP=00;DLNA\.ORG_CI=1;/)

    const conn = new DlnaConnection(receiver, nullLogger, 20)
    await conn.load(request)
    await until(() => m.state.get !== null)
    assert.equal(m.state.get!.status, 200)
    assert.equal(m.state.get!.headers['content-type'], 'video/mp2t')
    assert.ok(m.state.get!.body.length >= 1024)
    const [first] = rig.ff.conversions()
    const args = first!.args
    assert.ok(args.indexOf('-ss') < args.indexOf('-i'))
    assert.equal(args[args.indexOf('-ss') + 1], '30.000')
    assert.deepEqual(args.slice(args.indexOf('-i'), args.indexOf('-i') + 6), ['-i', path, '-map', '0:0', '-map', '0:1'])
    assert.equal(args[args.indexOf('-c:v') + 1], 'copy')
    assert.deepEqual(args.slice(args.indexOf('-c:a'), args.indexOf('-c:a') + 6), ['-c:a', 'ac3', '-b:a', '640k', '-ac', '6'])
    assert.deepEqual(args.slice(-3), ['-f', 'mpegts', 'pipe:1'])
    // The TV hung up after a few kB: its ffmpeg is gone.
    await until(() => first!.killed)

    // A second and third request: only the newest keeps a process.
    const a = fetchRaw(request.url, { maxBytes: 1 << 30 })
    await until(() => rig.ff.conversions().length === 2)
    const b = fetchRaw(request.url, { maxBytes: 2048 })
    await until(() => rig.ff.conversions().length === 3)
    await a
    assert.equal(rig.ff.conversions()[1]!.killed, true)
    await b
    await until(() => rig.ff.conversions()[2]!.killed)

    // Release while a download is running.
    const running = fetchRaw(request.url, { maxBytes: 1 << 30 })
    await until(() => rig.ff.conversions().length === 4)
    prepared.dispose()
    await running
    assert.equal(rig.ff.conversions()[3]!.killed, true)
    assert.equal((await fetchRaw(request.url)).status, 404)
    await conn.close()

    // Surround switched off: stereo.
    rig.store.updateSettings({ surroundPassthrough: false })
    const stereo = await rig.library.prepare(film!, receiver, dlna, 0)
    assert.equal(stereo.mode, 'url')
    if (stereo.mode !== 'url') return
    await fetchRaw(stereo.request.url, { maxBytes: 100 })
    const last = rig.ff.conversions().at(-1)!.args
    assert.equal(last.includes('-ss'), false)
    assert.equal(last[last.indexOf('-ac') + 1], '2')
    stereo.dispose()
  } finally {
    await m.close()
    await rig.stop()
  }
})

test('video encoding: hardware encoder probed once, failing one replaced by software mid-request', async () => {
  const rig = await createRig()
  try {
    await rig.library.refreshTools()
    const path = rig.file('Clip.webm', f.mkv({ docType: 'webm', video: 'V_VP9', audio: 'A_OPUS', channels: 2 }))
    const [clip] = await rig.library.add([path])
    const target = { container: 'mp4' as const, videoCodec: 'h264' as const, audioCodec: 'aac' as const, maxAudioChannels: 2, maxHeight: 480 }
    const driver = fakeDriver({ mode: 'convert', reason: 'Cannot play VP9.', target })
    let qsvRuns = 0
    rig.ff.script = c => {
      if (c.args.includes('h264_qsv')) {
        qsvRuns++
        c.stderr.write('Error initializing output stream: device failed\n')
        return c.exit(1)
      }
      c.out(Buffer.from('ftyp-fragment'))
      c.exit(0)
    }
    const prepared = await rig.library.prepare(clip!, browser, driver, 0)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    assert.deepEqual([prepared.request.mime, prepared.request.width], ['video/mp4', undefined])
    const res = await fetchRaw(prepared.request.url)
    assert.equal(res.status, 200)
    assert.equal(res.body.toString(), 'ftyp-fragment')
    const probes = rig.ff.children.filter(c => c.args.includes('lavfi')).map(c => c.args[c.args.indexOf('-c:v') + 1])
    assert.deepEqual(probes, ['h264_nvenc', 'h264_qsv'])
    const runs = rig.ff.conversions()
    assert.deepEqual(runs.map(c => c.args[c.args.indexOf('-c:v') + 1]), ['h264_qsv', 'libx264'])
    const args = runs[1]!.args
    assert.equal(args[args.indexOf('-vf') + 1], "scale=-2:'min(480,ih)'")
    assert.deepEqual(args.slice(args.indexOf('-c:a'), args.indexOf('-c:a') + 2), ['-c:a', 'aac'])
    assert.ok(args.includes('+frag_keyframe+empty_moov+default_base_moof'))
    // The broken encoder is not tried again.
    await fetchRaw(prepared.request.url)
    assert.equal(qsvRuns, 1)
    prepared.dispose()
  } finally {
    await rig.stop()
  }
})

test('without ffmpeg: re-capture when Chromium can play the file, otherwise a reason naming ffmpeg', async () => {
  const rig = await createRig({ ffmpeg: false, ffprobe: false })
  try {
    await rig.library.refreshTools()
    const [webm, old] = await rig.library.add([
      rig.file('Clip.webm', f.mkv({ docType: 'webm', video: 'V_VP9', audio: 'A_OPUS', channels: 2 })),
      rig.file('Old.avi', f.avi(4)),
    ])
    const receiver = tv()
    const re = await rig.library.prepare(webm!, receiver, dlna, 0)
    assert.equal(re.mode, 'recapture')
    if (re.mode !== 'recapture') return
    assert.equal(re.hasVideo, true)
    assert.ok(re.playerUrl.startsWith(rig.base.replace('localhost', '127.0.0.1') + '/media/'))
    assert.equal((await fetchRaw(re.playerUrl, { maxBytes: 10 })).status, 200)
    re.dispose()
    const no = await rig.library.prepare(old!, receiver, fakeDriver({ mode: 'convert', reason: 'The TV cannot play AVI.', target: { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 } }), 0)
    assert.equal(no.mode, 'unsupported')
    assert.match((no as { reason: string }).reason, /^The TV cannot play AVI\. Install ffmpeg/)
    const noLive = await rig.library.prepare(webm!, receiver, fakeDriver({ mode: 'convert', reason: 'Nope.', target: { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 } }, false), 0)
    assert.equal(noLive.mode, 'unsupported')
    const gone = await rig.library.prepare({ ...webm!, path: join(rig.dir, 'nothing.webm') }, receiver, dlna, 0)
    assert.match((gone as { reason: string }).reason, /no longer available/)
  } finally {
    await rig.stop()
  }
})

test('a speaker that takes sound only live gets files played here, even with ffmpeg', async () => {
  const rig = await createRig()
  try {
    await rig.library.refreshTools()
    const [song] = await rig.library.add([rig.file('Track.mp3', f.mp3({ xingFrames: 100, title: 'Track' }))])
    const speaker: Receiver = {
      ...tv(), id: 'airplay:speaker', family: 'airplay', name: 'Kitchen',
      capabilities: capabilities({ liveAudio: true, mediaAudio: true, volume: true }),
    }
    const support: MediaSupport = { mode: 'live', reason: 'Kitchen takes sound only live.' }
    const sink: ReceiverDriver = { ...fakeDriver(support), family: 'airplay', liveFormats: () => [{ transport: 'pcm', sampleRate: 44100, blockFrames: 352 }] }
    const live = await rig.library.prepare(song!, speaker, sink, 0)
    assert.equal(live.mode, 'recapture')
    if (live.mode !== 'recapture') return
    assert.equal(live.hasVideo, false)
    assert.equal(live.offsetSec ?? 0, 0)
    assert.equal(rig.ff.conversions().length, 0)
    live.dispose()
    // The library no longer guesses from the formats: a driver that says 'convert' gets a URL.
    const convert: ReceiverDriver = { ...sink, mediaSupport: () => ({ mode: 'convert', reason: 'MP3 only.', target: { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 } }) }
    const url = await rig.library.prepare(song!, speaker, convert, 0)
    assert.equal(url.mode, 'url')
    if (url.mode === 'url') url.dispose()
    // 'live' for a picture has nothing to play.
    const [photo] = await rig.library.add([rig.file('Pic.png', f.png(4, 4))])
    assert.equal((await rig.library.prepare(photo!, speaker, sink, 0)).mode, 'unsupported')
  } finally {
    await rig.stop()
  }
})

test('live-only receiver and a file Chromium cannot decode: converted on loopback for the engine', async () => {
  const rig = await createRig()
  try {
    await rig.library.refreshTools()
    const [old] = await rig.library.add([rig.file('Old.avi', f.avi(4))])
    const speaker: Receiver = { ...tv(), id: 'airplay:speaker', family: 'airplay', name: 'Kitchen', capabilities: capabilities({ liveVideo: true, liveAudio: true }) }
    const sink: ReceiverDriver = { ...fakeDriver({ mode: 'live', reason: 'Live only.' }), family: 'airplay' }
    const live = await rig.library.prepare(old!, speaker, sink, 12)
    assert.equal(live.mode, 'recapture')
    if (live.mode !== 'recapture') return
    assert.equal(live.offsetSec, 12, 'the conversion starts where playback resumes')
    assert.ok(live.playerUrl.startsWith(rig.base.replace('localhost', '127.0.0.1') + '/media/'), live.playerUrl)
    assert.ok(live.playerUrl.endsWith('/stream.mp4'))
    const r = await fetchRaw(live.playerUrl, { maxBytes: 10 })
    assert.equal(r.status, 200)
    const args = rig.ff.conversions().at(-1)!.args
    assert.equal(args[args.indexOf('-ss') + 1], '12.000')
    assert.ok(args.includes('libx264') || args.some(a => a.startsWith('h264_')), 'video encoded to H.264')
    live.dispose()
    // With conversion turned off the reason says how to fix it.
    rig.store.updateSettings({ convertUnsupportedMedia: false })
    const off = await rig.library.prepare(old!, speaker, sink, 0)
    assert.equal(off.mode, 'unsupported')
    assert.match((off as { reason: string }).reason, /^Live only\. Turn on "Convert files/)
  } finally {
    await rig.stop()
  }
})

test('a converted stream refuses to resume in the middle and keeps the running conversion', async () => {
  const rig = await createRig()
  try {
    await rig.library.refreshTools()
    const [old] = await rig.library.add([rig.file('Old.avi', f.avi(4))])
    const driver = fakeDriver({ mode: 'convert', reason: 'No AVI.', target: { container: 'mpegts', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 } })
    const prepared = await rig.library.prepare(old!, tv(), driver, 0)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    const playing = fetchRaw(prepared.request.url, { headers: { Range: 'bytes=0-' }, maxBytes: 1 << 30 })
    await until(() => rig.ff.conversions().length === 1)
    // A player that lost its connection asks for the rest; a new conversion would not be the rest.
    const resumed = await fetchRaw(prepared.request.url, { headers: { Range: 'bytes=5000-' }, maxBytes: 4096 })
    assert.equal(resumed.status, 416)
    assert.equal(resumed.headers['content-range'], 'bytes */*')
    assert.deepEqual([rig.ff.conversions().length, rig.ff.conversions()[0]!.killed], [1, false])
    prepared.dispose()
    await playing
  } finally {
    await rig.stop()
  }
})

test('a receiver whose driver does not say it shows subtitles gets no subtitle tracks', async () => {
  const rig = await createRig({ ffmpeg: false })
  try {
    await rig.library.refreshTools()
    const movie = rig.file('Clip.mp4', f.mp4({ durationSec: 60 }))
    rig.file('Clip.de.srt', '1\n00:00:01,000 --> 00:00:02,000\nHallo\n')
    const [clip] = await rig.library.add([movie])
    rig.library.setSubtitle(clip!.subtitles[0]!.id)
    const atv: Receiver = { ...tv(), id: 'airplay:atv', family: 'airplay', name: 'Apple TV', capabilities: { ...tv().capabilities, subtitles: undefined } }
    const prepared = await rig.library.prepare(clip!, atv, { ...fakeDriver({ mode: 'direct', mime: 'video/mp4' }), family: 'airplay' }, 0)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    assert.equal(prepared.request.subtitles, undefined)
    prepared.dispose()
    // The capability decides, not the family.
    const other: Receiver = { ...atv, family: 'dlna', capabilities: { ...atv.capabilities, subtitles: false } }
    const p2 = await rig.library.prepare(clip!, other, fakeDriver({ mode: 'direct', mime: 'video/mp4' }), 0)
    assert.equal(p2.mode === 'url' && p2.request.subtitles, undefined)
    if (p2.mode === 'url') p2.dispose()
    const yes = await rig.library.prepare(clip!, { ...atv, capabilities: { ...atv.capabilities, subtitles: true } }, fakeDriver({ mode: 'direct', mime: 'video/mp4' }), 0)
    assert.equal(yes.mode === 'url' && yes.request.subtitles?.length, 1)
    if (yes.mode === 'url') yes.dispose()
  } finally {
    await rig.stop()
  }
})

test('conversion switched off in settings: re-capture, and the reason points to the setting', async () => {
  const rig = await createRig()
  try {
    await rig.library.refreshTools()
    rig.store.updateSettings({ convertUnsupportedMedia: false })
    const [old] = await rig.library.add([rig.file('Old.avi', f.avi(4))])
    const no = await rig.library.prepare(old!, tv(), fakeDriver({ mode: 'convert', reason: 'No AVI.', target: { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 } }), 0)
    assert.match((no as { reason: string }).reason, /Turn on "Convert files a device cannot play"/)
    assert.equal(rig.ff.conversions().length, 0)
  } finally {
    await rig.stop()
  }
})

test('ffprobe details win; damaged headers rescued by ffprobe; embedded subtitles extracted on request', async () => {
  const rig = await createRig()
  try {
    const path = rig.file('Show.mkv', f.mkv())
    const broken = rig.file('Broken.mkv', Buffer.concat([Buffer.from([0x1a, 0x45, 0xdf, 0xa3]), f.noise(200, 3)]))
    rig.ff.probes.set(path, {
      streams: [
        { index: 0, codec_type: 'video', codec_name: 'h264', width: 1920, height: 800, pix_fmt: 'yuv420p' },
        { index: 1, codec_type: 'audio', codec_name: 'aac', channels: 2 },
        { index: 2, codec_type: 'subtitle', codec_name: 'ass', tags: { language: 'jpn' } },
        { index: 3, codec_type: 'subtitle', codec_name: 'hdmv_pgs_subtitle' },
      ],
      format: { duration: '1500.5' },
    })
    rig.ff.probes.set(broken, { streams: [{ index: 0, codec_type: 'audio', codec_name: 'mp3', channels: 2 }], format: { duration: '3' } })
    await rig.library.refreshTools()
    const [show, rescued] = await rig.library.add([path, broken])
    assert.deepEqual([show!.audioCodec, show!.height, show!.durationSec], ['aac', 800, 1500.5])
    assert.deepEqual(show!.subtitles.map(s => [s.label, s.language]), [['Japanese', 'ja']])
    assert.equal(rescued!.error, undefined)
    assert.deepEqual([rescued!.kind, rescued!.audioCodec], ['audio', 'mp3'])

    rig.library.setCurrent(show!.id)
    rig.library.setSubtitle(show!.subtitles[0]!.id)
    const prepared = await rig.library.prepare(show!, browser, fakeDriver({ mode: 'direct', mime: 'video/x-matroska' }), 0)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    const sub = prepared.request.subtitles![prepared.request.activeSubtitle!]!
    const vtt = await fetchRaw(sub.url)
    assert.equal(vtt.status, 200)
    assert.equal(vtt.headers['content-type'], 'text/vtt; charset=utf-8')
    assert.match(vtt.body.toString(), /^WEBVTT\n\n00:00:01\.000 --> 00:00:02\.000\nFrom the file/)
    const extraction = rig.ff.children.find(c => c.args.includes('webvtt'))!
    assert.deepEqual(extraction.args.slice(extraction.args.indexOf('-map'), extraction.args.indexOf('-map') + 2), ['-map', '0:2'])
    await fetchRaw(sub.url) // cached: no second ffmpeg
    assert.equal(rig.ff.children.filter(c => c.args.includes('webvtt')).length, 1)
    prepared.dispose()
    assert.equal((await fetchRaw(sub.url)).status, 404)

    // A different item becomes current: the subtitle language is kept when it has one, else cleared.
    rig.library.setCurrent(rescued!.id)
    assert.equal(rig.library.subtitleId, null)
  } finally {
    await rig.stop()
  }
})

test('quitting releases every delivery and stops running conversions; dispose is idempotent', async () => {
  const rig = await createRig()
  try {
    await rig.library.refreshTools()
    const [film] = await rig.library.add([rig.file('Film.mkv', f.mkv())])
    const prepared = await rig.library.prepare(film!, tv(), dlna, 0)
    assert.equal(prepared.mode, 'url')
    if (prepared.mode !== 'url') return
    const download = fetchRaw(prepared.request.url, { maxBytes: 1 << 30 })
    await until(() => rig.ff.conversions().length === 1)
    rig.library.dispose()
    rig.library.dispose()
    await download
    assert.equal(rig.ff.conversions()[0]!.killed, true)
    assert.equal(rig.library.activeDeliveries, 0)
    assert.deepEqual(await rig.library.prepare(film!, tv(), dlna, 0), { mode: 'unsupported', reason: 'Farscreen is closing.' })
    prepared.dispose()
    await sleep(10)
  } finally {
    await rig.stop()
  }
})

test('a request for a converted stream that never produces data times out cleanly', async () => {
  const rig = await createRig()
  try {
    const lib = rig.newLibrary({ firstByteTimeoutMs: 100 })
    await lib.refreshTools()
    const [film] = await lib.add([rig.file('Film.mkv', f.mkv())])
    rig.ff.script = () => undefined // ffmpeg hangs silently
    const prepared = await lib.prepare(film!, tv(), dlna, 0)
    if (prepared.mode !== 'url') throw new Error('expected a url')
    const res = await fetchRaw((prepared.request as LoadRequest).url)
    assert.equal(res.status, 504)
    assert.equal(rig.ff.conversions()[0]!.killed, true)
    prepared.dispose()
  } finally {
    await rig.stop()
  }
})
