// Converted media for receivers that read with byte ranges: ffmpeg writes HLS into a temporary
// folder and every finished segment is served as a file. The end-to-end test runs the real ffmpeg
// (skipped when it is not installed).
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { capabilities } from '../../src/main/core/types.ts'
import type { ReceiverDriver } from '../../src/main/core/types.ts'
import { HLS_MIME, cleanStaleConversions, hlsOutputArgs } from '../../src/main/media/convert-hls.ts'
import { runFfprobe } from '../../src/main/media/probe.ts'
import { detectTools, findCandidates, runTool, spawnTool } from '../../src/main/media/tools.ts'
import type { Receiver } from '../../src/shared/model.ts'
import { createRig, fetchRaw, sleep } from './rig.ts'

const tools = await detectTools(spawnTool, await findCandidates()).catch(() => null)
const ffmpeg = tools?.ffmpegPath ?? null
const ffprobe = tools?.ffprobePath ?? null
const skip = !ffmpeg || !ffprobe || !tools?.encoders.has('libx264') ? 'ffmpeg/ffprobe with libx264 not found' : false

test('leftover conversion folders of ended runs are removed at startup, live ones kept', t => {
  const root = mkdtempSync(join(tmpdir(), 'farscreen-convert-test-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  for (const name of ['999999-dead', `${process.pid}-mine`, '4242-other-instance', 'junk']) {
    mkdirSync(join(root, name))
    writeFileSync(join(root, name, 'seg-00000.ts'), 'x')
  }
  writeFileSync(join(root, 'notes.txt'), 'not ours')
  assert.equal(cleanStaleConversions(root, pid => pid === 4242), 1)
  assert.deepEqual(readdirSync(root).sort(), [`${process.pid}-mine`, '4242-other-instance', 'junk', 'notes.txt'].sort())
  assert.equal(cleanStaleConversions(join(root, 'missing')), 0)
})

test('HLS output arguments: complete segments only, event playlist, fMP4 init or TS', () => {
  const fmp4 = hlsOutputArgs('D:\\c', 'fmp4')
  assert.deepEqual(fmp4.slice(0, 2), ['-f', 'hls'])
  assert.equal(fmp4[fmp4.indexOf('-hls_playlist_type') + 1], 'event')
  assert.equal(fmp4[fmp4.indexOf('-hls_flags') + 1], 'temp_file+independent_segments')
  assert.equal(fmp4[fmp4.indexOf('-hls_fmp4_init_filename') + 1], 'init.mp4')
  // Forward slashes: with backslashes ffmpeg put init.mp4 into its working directory.
  assert.equal(fmp4.at(-1), 'D:/c/index.m3u8')
  assert.equal(fmp4[fmp4.indexOf('-hls_segment_filename') + 1], 'D:/c/seg-%05d.m4s')
  const ts = hlsOutputArgs('D:\\c\\', 'mpegts')
  assert.equal(ts.includes('-hls_fmp4_init_filename'), false)
  assert.equal(ts[ts.indexOf('-hls_segment_filename') + 1], 'D:/c/seg-%05d.ts')
})

test('real ffmpeg: a receiver that needs byte ranges gets HLS whose files answer Range requests and play', { skip, timeout: 300_000 }, async t => {
  const rig = await createRig()
  const root = mkdtempSync(join(tmpdir(), 'farscreen-convert-test-'))
  t.after(async () => {
    await rig.stop()
    rmSync(root, { recursive: true, force: true, maxRetries: 5 })
  })
  // 12 s of HEVC-or-H.264 with 5.1 AC-3, as an MKV: something the receiver below cannot play.
  const input = join(root, 'input.mkv')
  const video = tools!.encoders.has('libx265') ? ['-c:v', 'libx265', '-x265-params', 'log-level=error'] : ['-c:v', 'libx264']
  const made = await runTool(spawnTool, ffmpeg!, [
    '-hide_banner', '-loglevel', 'error', '-nostdin', '-y',
    '-f', 'lavfi', '-i', 'testsrc2=s=320x180:r=24:d=12', '-f', 'lavfi', '-i', 'sine=d=12:sample_rate=48000',
    '-filter_complex', '[1]pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0[a]', '-map', '0', '-map', '[a]',
    ...video, '-c:a', 'ac3', input,
  ], { timeoutMs: 120_000 })
  assert.equal(made.code, 0, made.stderr)

  const library = rig.newLibrary({ spawner: spawnTool, candidates: findCandidates, convertRoot: root, firstByteTimeoutMs: 60_000 })
  await library.refreshTools()
  const [item] = await library.add([input])
  const receiver: Receiver = {
    id: 'x:atv', family: 'browser', name: 'Apple TV', kind: 'tv', host: '127.0.0.1', port: 1, auth: 'none', paired: false,
    source: 'manual', online: true, lastSeen: 0, meta: {}, capabilities: capabilities({ mediaVideo: true, mediaAudio: true }),
  }
  const driver: ReceiverDriver = {
    family: 'browser',
    mediaSupport: () => ({ mode: 'convert', reason: 'No MKV.', target: { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080, needsRanges: true } }),
    liveFormats: () => [],
    connect: async () => {
      throw new Error('not used')
    },
  }
  const prepared = await library.prepare(item!, receiver, driver, 2)
  assert.equal(prepared.mode, 'url', JSON.stringify(prepared))
  if (prepared.mode !== 'url') return
  assert.equal(prepared.request.mime, HLS_MIME)
  assert.equal(prepared.request.seekable, false)
  assert.match(prepared.request.url, /\/index\.m3u8$/)

  // The playlist is handed out once segments exist; wait for the whole (short) conversion.
  let playlist = ''
  for (let i = 0; i < 600 && !playlist.includes('#EXT-X-ENDLIST'); i++) {
    const r = await fetchRaw(prepared.request.url)
    assert.equal(r.status, 200, r.body.toString())
    assert.equal(r.headers['content-type'], HLS_MIME)
    playlist = r.body.toString()
    if (!playlist.includes('#EXT-X-ENDLIST')) await sleep(200)
  }
  assert.match(playlist, /#EXT-X-ENDLIST/)
  const init = /#EXT-X-MAP:URI="([^"]+)"/.exec(playlist)?.[1]
  assert.ok(init?.startsWith('http://'), 'the init segment is an absolute published URL')
  const segments = playlist.split('\n').filter(l => l.startsWith('http://'))
  assert.ok(segments.length >= 2, playlist)

  // Every file answers a Range request with 206 and Content-Range.
  const part = await fetchRaw(segments[0]!, { headers: { Range: 'bytes=0-99' } })
  assert.equal(part.status, 206)
  assert.match(String(part.headers['content-range']), /^bytes 0-99\/\d+$/)
  assert.equal(part.body.length, 100)
  const headInit = await fetchRaw(init!, { method: 'HEAD' })
  assert.deepEqual([headInit.status, headInit.headers['accept-ranges']], [200, 'bytes'])

  // Init + segments joined is a playable file: H.264 8-bit 4:2:0 and AAC stereo, 10 s long (from 2 s).
  const joined = Buffer.concat([(await fetchRaw(init!)).body, ...(await Promise.all(segments.map(async s => (await fetchRaw(s)).body)))])
  const out = join(root, 'joined.mp4')
  writeFileSync(out, joined)
  const json = (await runFfprobe(spawnTool, ffprobe!, out)) as { streams: Array<{ codec_type: string; codec_name: string; pix_fmt?: string; channels?: number }>; format: { duration: string } }
  const v = json.streams.find(s => s.codec_type === 'video')
  const a = json.streams.find(s => s.codec_type === 'audio')
  assert.deepEqual([v?.codec_name, v?.pix_fmt, a?.codec_name, a?.channels], ['h264', 'yuv420p', 'aac', 2])
  assert.ok(Math.abs(Number(json.format.duration) - 10) < 0.6, `duration ${json.format.duration}`)
  const decode = await runTool(spawnTool, ffmpeg!, ['-v', 'error', '-i', out, '-f', 'null', '-'], { timeoutMs: 120_000 })
  assert.equal(decode.code, 0)
  assert.equal(decode.stderr.trim(), '', 'decodes cleanly')

  // Release: URLs withdrawn and the temporary folder removed.
  const folders = readdirSync(root).filter(n => n.startsWith(`${process.pid}-`))
  assert.equal(folders.length, 1)
  prepared.dispose()
  assert.equal((await fetchRaw(prepared.request.url)).status, 404)
  assert.equal((await fetchRaw(segments[0]!)).status, 404)
  for (let i = 0; i < 50 && existsSync(join(root, folders[0]!)); i++) await sleep(100)
  assert.equal(existsSync(join(root, folders[0]!)), false)
})
