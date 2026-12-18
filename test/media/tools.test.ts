import { test } from 'node:test'
import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { ffmpegArgs, planConversion } from '../../src/main/media/convert.ts'
import { emptyInfo } from '../../src/main/media/formats.ts'
import type { ProbeInfo } from '../../src/main/media/formats.ts'
import { detectTools, findCandidates, parseEncoders, runTool, spawnTool } from '../../src/main/media/tools.ts'
import { FakeChild } from './rig.ts'

const node = process.execPath

test('runTool with real processes: output, exit codes, timeouts and output limits kill the child', async () => {
  const ok = await runTool(spawnTool, node, ['-e', 'process.stdout.write("hi"); process.stderr.write("warn")'], { timeoutMs: 10_000 })
  assert.deepEqual([ok.code, ok.stdout.toString(), ok.stderr, ok.timedOut], [0, 'hi', 'warn', false])
  const bad = await runTool(spawnTool, node, ['-e', 'process.exit(3)'], { timeoutMs: 10_000 })
  assert.equal(bad.code, 3)
  const started = Date.now()
  const slow = await runTool(spawnTool, node, ['-e', 'setTimeout(() => {}, 60000)'], { timeoutMs: 300 })
  assert.equal(slow.timedOut, true)
  assert.ok(Date.now() - started < 5000)
  const flood = await runTool(spawnTool, node, ['-e', 'setInterval(() => process.stdout.write("x".repeat(65536)), 1)'], { timeoutMs: 10_000, maxStdout: 100_000 })
  assert.equal(flood.failed, true)
  const missing = await runTool(spawnTool, join(tmpdir(), 'no-such-ffmpeg.exe'), [], { timeoutMs: 2000 })
  assert.equal(missing.failed, true)
  const abort = new AbortController()
  const pending = runTool(spawnTool, node, ['-e', 'setTimeout(() => {}, 60000)'], { timeoutMs: 60_000, signal: abort.signal })
  setTimeout(() => abort.abort(), 100)
  assert.equal((await pending).failed, true)
})

test('finding ffmpeg: FARSCREEN_FFMPEG, PATH, WinGet packages; validation by "-version"', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'farscreen-tools-'))
  try {
    const custom = join(dir, 'custom')
    const winget = join(dir, 'local', 'Microsoft', 'WinGet', 'Packages', 'Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe', 'ffmpeg-8.0.1-full_build', 'bin')
    const onPath = join(dir, 'path')
    for (const d of [custom, winget, onPath]) mkdirSync(d, { recursive: true })
    for (const d of [custom, winget]) writeFileSync(join(d, 'ffmpeg.exe'), '')
    writeFileSync(join(winget, 'ffprobe.exe'), '')
    writeFileSync(join(onPath, 'ffprobe.exe'), '')
    const env = { FARSCREEN_FFMPEG: join(custom, 'ffmpeg.exe'), Path: onPath, LOCALAPPDATA: join(dir, 'local') }
    const found = await findCandidates(env, 'win32')
    assert.deepEqual(found.ffmpeg, [join(custom, 'ffmpeg.exe'), join(winget, 'ffmpeg.exe')])
    assert.deepEqual(found.ffprobe, [join(onPath, 'ffprobe.exe'), join(winget, 'ffprobe.exe')])

    // The custom one is not a working ffmpeg; the WinGet one is, and its own ffprobe is preferred.
    const broken = join(custom, 'ffmpeg.exe')
    const spawner = (file: string, args: string[]): FakeChild => {
      const c = new FakeChild(file, args)
      setImmediate(() => {
        if (file === broken) c.out('something else\n')
        else if (args.includes('-version')) c.out(`${file.endsWith('ffprobe.exe') ? 'ffprobe' : 'ffmpeg'} version 8.0.1-full_build-www.gyan.dev Copyright\n`)
        else if (args.includes('-encoders')) c.out(' ------\n V....D h264_nvenc   NVENC\n A....D libmp3lame   mp3\n')
        c.exit(0)
      })
      return c
    }
    const detected = await detectTools(spawner, found)
    assert.equal(detected.ffmpegPath, join(winget, 'ffmpeg.exe'))
    assert.equal(detected.ffmpegVersion, '8.0.1-full_build-www.gyan.dev')
    assert.equal(detected.ffprobePath, join(winget, 'ffprobe.exe'))
    assert.ok(detected.encoders.has('h264_nvenc') && detected.encoders.has('libmp3lame'))
    const nothing = await detectTools(spawner, { ffmpeg: [broken], ffprobe: [] })
    assert.deepEqual([nothing.ffmpegPath, nothing.ffprobePath], [null, null])
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test('encoder list parsing', () => {
  const set = parseEncoders('Encoders:\n V..... = Video\n ------\n V....D libx264    x\n A....D aac   y\n garbage\n')
  assert.deepEqual([...set], ['libx264', 'aac'])
})

function info(over: Partial<ProbeInfo>): ProbeInfo {
  return { ...emptyInfo('matroska', 'video', 'video/x-matroska'), ...over }
}

test('conversion plans: copy what fits, encode what does not, 5.1 only where allowed', () => {
  const ts = { container: 'mpegts' as const, videoCodec: 'h264' as const, audioCodec: 'ac3' as const, maxAudioChannels: 6, maxHeight: 1080 }
  const h264 = { codec: 'h264', width: 1920, height: 1080, index: 0 }
  const p1 = planConversion(info({ video: h264, audio: [{ codec: 'ac3', channels: 6, index: 1 }] }), ts, true)
  assert.deepEqual([p1.encodeVideo, p1.audio, p1.audioChannels, p1.mime], [false, 'copy', 6, 'video/mp2t'])
  const p2 = planConversion(info({ video: h264, audio: [{ codec: 'dts', channels: 6 }] }), ts, true)
  assert.deepEqual([p2.audio, p2.audioChannels], ['encode', 6])
  const p3 = planConversion(info({ video: h264, audio: [{ codec: 'ac3', channels: 6 }] }), ts, false)
  assert.deepEqual([p3.audio, p3.audioChannels], ['encode', 2])
  const aac = { ...ts, audioCodec: 'aac' as const }
  const p4 = planConversion(info({ video: h264, audio: [{ codec: 'aac', channels: 6 }] }), aac, true)
  assert.deepEqual([p4.audio, p4.audioChannels], ['encode', 2])
  const p5 = planConversion(info({ video: { ...h264, highBitDepth: true }, audio: [] }), aac, true)
  assert.deepEqual([p5.encodeVideo, p5.audio], [true, 'none'])
  const p6 = planConversion(info({ video: { codec: 'h264', height: 2160 }, audio: [] }), aac, true)
  assert.equal(p6.encodeVideo, true)
  // A WMV without ffprobe: streams unknown, so both are converted (audio mapped as optional).
  const wmv = planConversion(emptyInfo('asf', 'video', 'video/x-ms-wmv'), ts, true)
  assert.deepEqual([wmv.hasVideo, wmv.encodeVideo, wmv.audio], [true, true, 'encode'])
  const wmvArgs = ffmpegArgs('C:\\m\\x.wmv', emptyInfo('asf', 'video', 'video/x-ms-wmv'), wmv, 0, 'libx264')
  assert.deepEqual(wmvArgs.slice(4, 10), ['-i', 'C:\\m\\x.wmv', '-map', '0:v:0', '-map', '0:a:0?'])
  const mp3 = { container: 'mp3' as const, videoCodec: null, audioCodec: 'mp3' as const, maxAudioChannels: 2, maxHeight: 0 }
  const p7 = planConversion(info({ video: h264, audio: [{ codec: 'flac', channels: 2 }] }), mp3, true)
  assert.deepEqual([p7.hasVideo, p7.encodeVideo, p7.audio, p7.mime], [false, false, 'encode', 'audio/mpeg'])
  const args = ffmpegArgs('C:\\m\\a.mkv', info({ video: h264, audio: [{ codec: 'flac', channels: 2 }] }), p7, 0, null)
  assert.deepEqual(args, [
    '-hide_banner', '-loglevel', 'error', '-nostdin', '-i', 'C:\\m\\a.mkv', '-map', '0:a:0?',
    '-sn', '-dn', '-map_metadata', '-1', '-map_chapters', '-1', '-vn', '-c:a', 'libmp3lame', '-b:a', '256k', '-ac', '2', '-ar', '44100', '-f', 'mp3', 'pipe:1',
  ])
})
