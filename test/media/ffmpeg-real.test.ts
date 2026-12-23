// Runs the real ffmpeg/ffprobe (when installed) on small generated files: the conversion arguments
// must produce playable output with audio and video starting together. Skipped without ffmpeg.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { ffmpegArgs, planConversion } from '../../src/main/media/convert.ts'
import type { ProbeInfo } from '../../src/main/media/formats.ts'
import { applyFfprobe, probeHeaders, runFfprobe } from '../../src/main/media/probe.ts'
import { FileSource } from '../../src/main/media/source.ts'
import { detectTools, findCandidates, runTool, spawnTool } from '../../src/main/media/tools.ts'
import type { MediaConvertTarget } from '../../src/main/core/types.ts'

const tools = await detectTools(spawnTool, await findCandidates()).catch(() => null)
const ffmpeg = tools?.ffmpegPath ?? null
const ffprobe = tools?.ffprobePath ?? null
const NEEDED = ['libx264', 'ac3', 'aac', 'libmp3lame']
const skip = !ffmpeg || !ffprobe || NEEDED.some(e => !tools?.encoders.has(e)) ? `ffmpeg/ffprobe with ${NEEDED.join(', ')} not found` : false

interface Stream { codec_type: string; codec_name: string; profile?: string; pix_fmt?: string; channels?: number; start_time?: string; duration?: string }

async function ff(args: string[]): Promise<void> {
  const r = await runTool(spawnTool, ffmpeg!, ['-hide_banner', '-loglevel', 'error', '-nostdin', '-y', ...args], { timeoutMs: 120_000 })
  assert.equal(r.code, 0, r.stderr)
}
async function probe(path: string): Promise<ProbeInfo> {
  const src = await FileSource.open(path)
  try {
    const base = await probeHeaders(src, path)
    return applyFfprobe(base, await runFfprobe(spawnTool, ffprobe!, path))
  } finally {
    await src.close()
  }
}
/** Runs a conversion like ConvertedStream does (stdout piped), saves it and returns ffprobe's view. */
async function convert(dir: string, name: string, path: string, target: MediaConvertTarget, pass: boolean, startSec: number) {
  const info = await probe(path)
  const plan = planConversion(info, target, pass)
  const args = ffmpegArgs(path, info, plan, startSec, plan.encodeVideo ? 'libx264' : null)
  const r = await runTool(spawnTool, ffmpeg!, args, { timeoutMs: 120_000, maxStdout: 64 << 20 })
  assert.equal(r.code, 0, `${name}: ${r.stderr}`)
  const out = join(dir, name)
  writeFileSync(out, r.stdout)
  const json = (await runFfprobe(spawnTool, ffprobe!, out)) as { streams: Stream[]; format: { duration: string } }
  const decode = await runTool(spawnTool, ffmpeg!, ['-v', 'error', '-i', out, '-f', 'null', '-'], { timeoutMs: 120_000 })
  assert.equal(decode.code, 0)
  // ffmpeg 4 of Ubuntu 22.04 says so of two pictures in one tick of its raw output, which is no damage.
  const said = decode.stderr.split('\n').filter(l => l.trim() && !l.includes('non monotonically increasing dts'))
  assert.deepEqual(said, [], `${name} decodes cleanly`)
  const v = json.streams.find(s => s.codec_type === 'video')
  const a = json.streams.find(s => s.codec_type === 'audio')
  return { plan, args, v, a, duration: Number(json.format.duration), head: r.stdout.subarray(0, 64 * 1024) }
}
const topBoxes = (b: Buffer): string[] => {
  const out: string[] = []
  for (let o = 0; o + 8 <= b.length && out.length < 4; o += b.readUInt32BE(o)) {
    out.push(b.toString('latin1', o + 4, o + 8))
    if (b.readUInt32BE(o) < 8) break
  }
  return out
}

const FMP4: MediaConvertTarget = { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 }
const TS: MediaConvertTarget = { container: 'mpegts', videoCodec: 'h264', audioCodec: 'ac3', maxAudioChannels: 6, maxHeight: 1080 }
const AIRPLAY_SURROUND: MediaConvertTarget = { ...FMP4, audioCodec: 'ac3', maxAudioChannels: 6 }

test('real ffmpeg: conversions play from the first byte, 8-bit 4:2:0 H.264, 5.1 kept or downmixed, A/V aligned after -ss', { skip, timeout: 300_000 }, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'farscreen-ffmpeg-'))
  try {
    const surround = join(dir, 'hevc10-ac3.mkv')
    const video = tools!.encoders.has('libx265')
      ? ['-c:v', 'libx265', '-x265-params', 'log-level=error:keyint=48:min-keyint=48:scenecut=0']
      : ['-c:v', 'libx264', '-g', '48']
    const made = await runTool(spawnTool, ffmpeg!, [
      '-hide_banner', '-loglevel', 'error', '-nostdin', '-y',
      '-f', 'lavfi', '-i', 'testsrc2=s=320x180:r=24:d=8', '-f', 'lavfi', '-i', 'sine=d=8:sample_rate=48000',
      '-filter_complex', '[1]pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0[a]', '-map', '0', '-map', '[a]',
      ...video, '-pix_fmt', 'yuv420p10le', '-c:a', 'ac3', '-b:a', '448k', surround,
    ], { timeoutMs: 120_000 })
    if (made.code !== 0) return void t.skip('this ffmpeg cannot make a 10-bit test video')
    const h264 = join(dir, 'h264-ac3.mkv')
    await ff([
      '-f', 'lavfi', '-i', 'testsrc2=s=320x180:r=24:d=8', '-f', 'lavfi', '-i', 'sine=d=8:sample_rate=48000',
      '-c:v', 'libx264', '-g', '72', '-keyint_min', '72', '-sc_threshold', '0', '-pix_fmt', 'yuv420p', '-c:a', 'ac3', '-ac', '2', h264,
    ])
    const yuv444 = join(dir, 'h264-444.mp4')
    await ff(['-f', 'lavfi', '-i', 'testsrc2=s=320x180:r=24:d=2', '-c:v', 'libx264', '-pix_fmt', 'yuv444p', yuv444])

    // The probe merge keeps 10-bit and 4:4:4 flagged, so both are re-encoded.
    assert.equal((await probe(surround)).video?.highBitDepth, true)
    const p444 = await convert(dir, '444.mp4', yuv444, FMP4, false, 0)
    assert.deepEqual([p444.plan.encodeVideo, p444.v?.profile, p444.v?.pix_fmt], [true, 'High', 'yuv420p'])

    // HEVC 10-bit + AC-3 5.1 to fragmented MP4 for a browser: H.264 High 8-bit, AAC stereo, moov first.
    const browser = await convert(dir, 'browser.mp4', surround, FMP4, false, 0)
    assert.deepEqual([browser.v?.codec_name, browser.v?.profile, browser.v?.pix_fmt], ['h264', 'High', 'yuv420p'])
    assert.deepEqual([browser.a?.codec_name, browser.a?.channels], ['aac', 2])
    assert.deepEqual(topBoxes(browser.head).slice(0, 3), ['ftyp', 'moov', 'moof'])

    // AirPlay surround: AC-3 5.1 copied into fragmented MP4 (needs delay_moov), also after a seek.
    for (const start of [0, 3.3]) {
      const air = await convert(dir, `airplay-${start}.mp4`, surround, AIRPLAY_SURROUND, true, start)
      assert.deepEqual([air.plan.audio, air.a?.codec_name, air.a?.channels], ['copy', 'ac3', 6])
      assert.deepEqual(topBoxes(air.head).slice(0, 2), ['ftyp', 'moov'])
      assert.ok(Math.abs(air.duration - (8 - start)) < 0.4, `airplay duration ${air.duration}`)
    }

    // TS with AC-3 passthrough after a seek: encoded video and copied audio start together.
    const ts = await convert(dir, 'tv.ts', surround, TS, true, 3.3)
    assert.deepEqual([ts.plan.encodeVideo, ts.plan.audio, ts.a?.channels], [true, 'copy', 6])
    assert.ok(Math.abs(Number(ts.v!.start_time) - Number(ts.a!.start_time)) < 0.1, `starts ${ts.v!.start_time} / ${ts.a!.start_time}`)
    assert.ok(Math.abs(ts.duration - (8 - 3.3)) < 0.4, `ts duration ${ts.duration}`)
    const stereo = await convert(dir, 'tv-stereo.ts', surround, TS, false, 0)
    assert.deepEqual([stereo.a?.codec_name, stereo.a?.channels], ['ac3', 2])

    // Copied video after a seek starts at the keyframe before it (0 here); encoded audio starts there too.
    const copy = await convert(dir, 'copy.mp4', h264, FMP4, false, 2)
    assert.deepEqual([copy.plan.encodeVideo, copy.plan.audio, copy.a?.codec_name], [false, 'encode', 'aac'])
    assert.ok(Math.abs(Number(copy.v!.start_time) - Number(copy.a!.start_time)) < 0.15, `starts ${copy.v!.start_time} / ${copy.a!.start_time}`)
    assert.ok(Math.abs(Number(copy.v!.duration ?? copy.duration) - Number(copy.a!.duration ?? copy.duration)) < 0.3)

    // Audio only (music to a speaker): MP3 stereo from 5.1.
    const mp3 = await convert(dir, 'music.mp3', surround, { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 }, false, 0)
    assert.deepEqual([mp3.v, mp3.a?.codec_name, mp3.a?.channels], [undefined, 'mp3', 2])
    assert.ok(readFileSync(join(dir, 'music.mp3')).length > 1000)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})
