import { test } from 'node:test'
import assert from 'node:assert/strict'
import { applyFfprobe, probeHeaders, sniff } from '../../src/main/media/probe.ts'
import { chromiumCanPlay, normalizeLanguage } from '../../src/main/media/formats.ts'
import { BufferSource } from '../../src/main/media/source.ts'
import { FarscreenError } from '../../src/shared/model.ts'
import * as f from './fixtures.ts'

const probe = (data: Buffer, name: string) => probeHeaders(new BufferSource(data), `C:\\media\\${name}`)

test('MP4: codecs in ffprobe names, AAC channels from esds, title and cover', async () => {
  const cover = f.jpeg(300, 300)
  const info = await probe(f.mp4({ audio: 'aac6', title: 'Holiday', cover, durationSec: 90 }), 'clip.mp4')
  assert.equal(info.kind, 'video')
  assert.equal(info.mime, 'video/mp4')
  assert.equal(info.video?.codec, 'h264')
  assert.equal(info.video?.width, 1920)
  assert.equal(info.video?.height, 1080)
  assert.equal(info.video?.index, 0)
  assert.deepEqual(info.audio, [{ codec: 'aac', channels: 6, index: 1, language: 'de' }])
  assert.equal(info.durationSec, 90)
  assert.equal(info.title, 'Holiday')
  assert.ok(info.cover)
  const data = f.mp4({ audio: 'aac6', title: 'Holiday', cover, durationSec: 90 })
  assert.deepEqual(data.subarray(info.cover!.offset, info.cover!.offset + info.cover!.length), cover)
})

test('MP4: AC-3 5.1 from dac3, moov behind mdat, QuickTime brand, 10-bit, text track', async () => {
  const info = await probe(f.mp4({ audio: 'ac3', moovAtEnd: true, brand: 'qt  ', highProfile10: true, textTrack: true }), 'film.mov')
  assert.equal(info.container, 'mov')
  assert.equal(info.mime, 'video/quicktime')
  assert.equal(info.audio[0]?.codec, 'ac3')
  assert.equal(info.audio[0]?.channels, 6)
  assert.equal(info.video?.highBitDepth, true)
  assert.equal(info.subtitles[0]?.codec, 'mov_text')
  assert.equal(info.subtitles[0]?.text, true)
  const music = await probe(f.mp4({ video: false }), 'song.m4a')
  assert.equal(music.kind, 'audio')
  assert.equal(music.mime, 'audio/mp4')
})

test('Matroska and WebM: tracks, duration, languages, subtitles; SeekHead and unknown sizes', async () => {
  const info = await probe(f.mkv(), 'film.mkv')
  assert.equal(info.container, 'matroska')
  assert.equal(info.mime, 'video/x-matroska')
  assert.equal(info.durationSec, 125)
  assert.equal(info.title, 'Big Film')
  assert.deepEqual(info.video, { index: 0, codec: 'h264', width: 1280, height: 720 })
  assert.equal(info.audio[0]?.codec, 'eac3')
  assert.equal(info.audio[0]?.channels, 6)
  assert.equal(info.audio[0]?.language, 'de')
  assert.equal(info.subtitles.length, 2)
  assert.deepEqual([info.subtitles[0]!.codec, info.subtitles[0]!.text, info.subtitles[0]!.language], ['subrip', true, 'en'])
  assert.equal(info.subtitles[1]!.text, false)
  const late = await probe(f.mkv({ late: true, unknownSegmentSize: true }), 'late.mkv')
  assert.equal(late.durationSec, 125)
  assert.equal(late.video?.codec, 'h264')
  const webm = await probe(f.mkv({ docType: 'webm', video: 'V_VP9', audio: 'A_OPUS', channels: 2 }), 'x.webm')
  assert.equal(webm.mime, 'video/webm')
  assert.equal(webm.video?.codec, 'vp9')
  assert.equal(webm.audio[0]?.codec, 'opus')
})

test('MP3: ID3 title and cover, Xing duration, CBR estimate', async () => {
  const cover = f.jpeg(10, 10)
  const vbr = await probe(f.mp3({ xingFrames: 1000, title: 'Ünïcode Song', cover }), 'a.mp3')
  assert.equal(vbr.title, 'Ünïcode Song')
  assert.equal(vbr.audio[0]?.codec, 'mp3')
  assert.equal(vbr.audio[0]?.channels, 2)
  assert.ok(Math.abs(vbr.durationSec! - (1000 * 1152) / 44100) < 0.001)
  const data = f.mp3({ xingFrames: 1000, title: 'Ünïcode Song', cover })
  assert.deepEqual(data.subarray(vbr.cover!.offset, vbr.cover!.offset + vbr.cover!.length), cover)
  const cbr = await probe(f.mp3({ frames: 100 }), 'b.mp3')
  assert.ok(Math.abs(cbr.durationSec! - (100 * 417 * 8) / 128000) < 0.01)
})

test('FLAC, WAV, Ogg (Opus, Vorbis), ADTS, MPEG-TS, AVI, pictures', async () => {
  const fl = await probe(f.flac({ seconds: 10, channels: 6, title: 'Live' }), 'x.flac')
  assert.deepEqual([fl.audio[0]?.codec, fl.audio[0]?.channels, fl.durationSec, fl.title], ['flac', 6, 10, 'Live'])
  const wav = await probe(f.wav({ bits: 24, extensible: true }), 'x.wav')
  assert.deepEqual([wav.audio[0]?.codec, wav.durationSec], ['pcm_s24le', 1])
  const opus = await probe(f.oggOpus(5), 'x.opus')
  assert.deepEqual([opus.audio[0]?.codec, opus.audio[0]?.channels, opus.durationSec, opus.mime], ['opus', 2, 5, 'audio/ogg'])
  const vorbis = await probe(f.oggVorbis(3), 'x.ogg')
  assert.deepEqual([vorbis.audio[0]?.codec, vorbis.durationSec], ['vorbis', 3])
  const aac = await probe(f.adts(100), 'x.aac')
  assert.equal(aac.audio[0]?.codec, 'aac')
  assert.ok(Math.abs(aac.durationSec! - (100 * 1024) / 48000) < 0.01)
  const ts = await probe(f.ts(10), 'x.ts')
  assert.equal(ts.video?.codec, 'h264')
  assert.deepEqual([ts.audio[0]?.codec, ts.audio[0]?.language], ['ac3', 'en'])
  assert.equal(ts.durationSec, 10)
  const avi = await probe(f.avi(8), 'x.avi')
  assert.deepEqual([avi.video?.codec, avi.video?.width, avi.audio[0]?.codec, avi.durationSec], ['mpeg4', 720, 'mp3', 8])
  const jpg = await probe(f.jpeg(4000, 3000), 'x.jpg')
  assert.deepEqual([jpg.kind, jpg.mime, jpg.video?.width, jpg.video?.height], ['image', 'image/jpeg', 4000, 3000])
  const png = await probe(f.png(64, 32), 'x.png')
  assert.deepEqual([png.mime, png.video?.width], ['image/png', 64])
})

test('content decides over the extension; HEIC, empty and unknown files are refused in plain words', async () => {
  const renamed = await probe(f.mkv(), 'film.mp4')
  assert.equal(renamed.container, 'matroska')
  await assert.rejects(probe(f.heic(), 'IMG_1.jpg'), (e: FarscreenError) => e.code === 'unsupported' && /HEIC/.test(e.message))
  await assert.rejects(probe(Buffer.from('x'), 'IMG_1.heic'), /HEIC/)
  await assert.rejects(probe(Buffer.alloc(0), 'x.mp4'), /is empty/)
  await assert.rejects(probe(Buffer.from('hello world, plain text'), 'notes.txt'), /not a video, music or picture/)
  await assert.rejects(probe(Buffer.from('hello world, plain text'), 'fake.mp4'), /could not be read/)
})

test('damaged files never throw anything but a FarscreenError', async () => {
  const samples: Array<[string, Buffer]> = [
    ['a.mp4', f.mp4({ title: 'T', cover: f.jpeg(2, 2) })], ['b.mkv', f.mkv({ late: true })], ['c.mp3', f.mp3({ xingFrames: 9, title: 't' })],
    ['d.flac', f.flac()], ['e.wav', f.wav({ dataBytes: 100 })], ['f.opus', f.oggOpus(2)], ['g.aac', f.adts(10)], ['h.ts', f.ts(2)],
    ['i.avi', f.avi(2)], ['j.jpg', f.jpeg(2, 2)],
  ]
  let runs = 0
  for (const [name, data] of samples) {
    const variants: Buffer[] = []
    for (let cut = 0; cut < data.length; cut += Math.max(1, Math.floor(data.length / 40))) variants.push(data.subarray(0, cut))
    for (let seed = 1; seed <= 40; seed++) {
      const copy = Buffer.from(data)
      const noise = f.noise(16, seed)
      for (let k = 0; k < 8; k++) copy[(noise[k]! * 131 + noise[k + 8]! * 7 + seed * 977) % copy.length] = noise[(k + 3) % 16]!
      variants.push(copy)
    }
    // Absurd box sizes and EBML lengths.
    const big = Buffer.from(data)
    big.writeUInt32BE(0xffffffff, 0)
    variants.push(big, Buffer.concat([data.subarray(0, 16), Buffer.alloc(64, 0xff)]))
    for (const v of variants) {
      runs++
      try {
        await probe(v, name)
      } catch (err) {
        assert.ok(err instanceof FarscreenError, `${name}: ${(err as Error).stack}`)
      }
    }
  }
  for (let seed = 1; seed < 60; seed++) {
    try {
      await probe(f.noise(5000, seed), 'random.mkv')
    } catch (err) {
      assert.ok(err instanceof FarscreenError)
    }
  }
  assert.ok(runs > 400)
})

test('ffprobe JSON refines the header data (indexes, 10-bit, default audio, cover art skipped)', async () => {
  const base = await probe(f.mkv(), 'film.mkv')
  const merged = applyFfprobe(base, {
    streams: [
      { index: 0, codec_type: 'video', codec_name: 'hevc', width: 3840, height: 2160, pix_fmt: 'yuv420p10le', avg_frame_rate: '24000/1001' },
      { index: 1, codec_type: 'audio', codec_name: 'aac', channels: 2, tags: { language: 'eng' } },
      { index: 2, codec_type: 'audio', codec_name: 'eac3', channels: 6, disposition: { default: 1 }, tags: { language: 'ger', title: 'Deutsch' } },
      { index: 3, codec_type: 'subtitle', codec_name: 'subrip', tags: { language: 'eng' }, disposition: { forced: 1 } },
      { index: 4, codec_type: 'video', codec_name: 'mjpeg', disposition: { attached_pic: 1 } },
    ],
    format: { duration: '5400.250000', tags: { title: 'Ignored, the header title wins' } },
  })
  assert.equal(merged.video?.codec, 'hevc')
  assert.equal(merged.video?.highBitDepth, true)
  assert.ok(Math.abs(merged.video!.fps! - 23.976) < 0.01)
  assert.equal(merged.audio[0]?.codec, 'eac3')
  assert.equal(merged.audio[0]?.index, 2)
  assert.equal(merged.audio[0]?.language, 'de')
  assert.equal(merged.subtitles[0]?.forced, true)
  assert.equal(merged.durationSec, 5400.25)
  assert.equal(merged.title, 'Big Film')
  assert.equal(applyFfprobe(base, 'garbage'), base)
  assert.equal(applyFfprobe(base, { streams: [{ codec_type: 'data' }] }), base)
})

test('sniffing, languages and what Chromium plays', async () => {
  assert.equal(sniff(f.mp4()), 'mp4')
  assert.equal(sniff(f.heic()), 'heic')
  assert.equal(sniff(f.adts(2)), 'aac')
  assert.equal(normalizeLanguage('ger'), 'de')
  assert.equal(normalizeLanguage('pt_BR'), 'pt-BR')
  assert.equal(normalizeLanguage('und'), undefined)
  assert.equal(normalizeLanguage('<script>'), undefined)
  const mkvInfo = await probe(f.mkv(), 'a.mkv')
  assert.equal(chromiumCanPlay(mkvInfo, 'win32'), false) // E-AC-3 audio
  const mp4Info = await probe(f.mp4(), 'a.mp4')
  assert.equal(chromiumCanPlay(mp4Info, 'win32'), true)
  const avi = await probe(f.avi(1), 'a.avi')
  assert.equal(chromiumCanPlay(avi, 'win32'), false)
})
