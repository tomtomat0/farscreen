// Pure checks of conversion plans and ffmpeg arguments (no ffmpeg needed). Each case was verified
// against real ffmpeg 9.1 output; ffmpeg-real.test.ts repeats the important ones when ffmpeg is installed.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ffmpegArgs, planConversion } from '../../src/main/media/convert.ts'
import { emptyInfo } from '../../src/main/media/formats.ts'
import type { ProbeInfo } from '../../src/main/media/formats.ts'
import { applyFfprobe } from '../../src/main/media/probe.ts'
import { ENCODER_ORDER, encoderArgs } from '../../src/main/media/tools.ts'
import type { MediaConvertTarget } from '../../src/main/core/types.ts'

const FMP4: MediaConvertTarget = { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 }
const TS: MediaConvertTarget = { container: 'mpegts', videoCodec: 'h264', audioCodec: 'ac3', maxAudioChannels: 6, maxHeight: 1080 }
const AIRPLAY_SURROUND: MediaConvertTarget = { container: 'mp4', videoCodec: 'h264', audioCodec: 'ac3', maxAudioChannels: 6, maxHeight: 1080 }
const AUDIO_MP4: MediaConvertTarget = { container: 'mp4', videoCodec: null, audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 0 }

function info(over: Partial<ProbeInfo>): ProbeInfo {
  return { ...emptyInfo('matroska', 'video', 'video/x-matroska'), ...over }
}
const h264 = { index: 0, codec: 'h264', width: 1920, height: 1080, fps: 24 }
const hevc10 = { index: 0, codec: 'hevc', width: 1920, height: 1080, fps: 24, highBitDepth: true }
const ac3x6 = { index: 1, codec: 'ac3', channels: 6 }
const aac2 = { index: 1, codec: 'aac', channels: 2 }

const movflags = (args: string[]): string => args[args.indexOf('-movflags') + 1]!

test('fragmented MP4 with AC-3/E-AC-3 delays the moov (the muxer cannot write it before the first packet)', () => {
  // Copied 5.1 AC-3 (AirPlay surround), encoded stereo AC-3, encoded 5.1 E-AC-3: all need delay_moov.
  const copied = planConversion(info({ video: hevc10, audio: [ac3x6] }), AIRPLAY_SURROUND, true)
  assert.equal(copied.audio, 'copy')
  assert.equal(movflags(ffmpegArgs('in.mkv', info({ video: hevc10, audio: [ac3x6] }), copied, 0, 'libx264')), '+frag_keyframe+empty_moov+delay_moov+default_base_moof')
  const stereo = planConversion(info({ video: h264, audio: [ac3x6] }), AIRPLAY_SURROUND, false)
  assert.deepEqual([stereo.audio, stereo.audioChannels], ['encode', 2])
  assert.match(movflags(ffmpegArgs('in.mkv', info({ video: h264, audio: [ac3x6] }), stereo, 0, null)), /\+delay_moov\+/)
  const eac3 = { ...AIRPLAY_SURROUND, audioCodec: 'eac3' as const }
  const e = planConversion(info({ video: h264, audio: [ac3x6] }), eac3, true)
  const eArgs = ffmpegArgs('in.mkv', info({ video: h264, audio: [ac3x6] }), e, 0, null)
  assert.deepEqual(eArgs.slice(eArgs.indexOf('-c:a'), eArgs.indexOf('-c:a') + 6), ['-c:a', 'eac3', '-b:a', '640k', '-ac', '6'])
  assert.match(movflags(eArgs), /\+delay_moov\+/)
  // AAC (and no audio at all) keeps the moov up front, so the first bytes go out at once.
  const aac = planConversion(info({ video: h264, audio: [ac3x6] }), FMP4, false)
  assert.equal(movflags(ffmpegArgs('in.mkv', info({ video: h264, audio: [ac3x6] }), aac, 0, null)), '+frag_keyframe+empty_moov+default_base_moof')
  const silent = planConversion(info({ video: hevc10, audio: [] }), AIRPLAY_SURROUND, true)
  assert.equal(silent.audio, 'none')
  assert.doesNotMatch(movflags(ffmpegArgs('in.mkv', info({ video: hevc10, audio: [] }), silent, 0, 'libx264')), /delay_moov/)
  // MPEG-TS has no moov at all.
  const ts = planConversion(info({ video: hevc10, audio: [ac3x6] }), TS, true)
  assert.equal(ffmpegArgs('in.mkv', info({ video: hevc10, audio: [ac3x6] }), ts, 0, 'libx264').includes('-movflags'), false)
})

test('seeking with copied video: -noaccurate_seek so encoded audio starts at the same keyframe', () => {
  const i = info({ video: h264, audio: [ac3x6] })
  const plan = planConversion(i, FMP4, false)
  assert.deepEqual([plan.encodeVideo, plan.audio], [false, 'encode'])
  const args = ffmpegArgs('in.mkv', i, plan, 7.7, null)
  assert.deepEqual(args.slice(0, args.indexOf('-i') + 2), ['-hide_banner', '-loglevel', 'error', '-nostdin', '-noaccurate_seek', '-ss', '7.700', '-i', 'in.mkv'])
  assert.equal(args.includes('-copypriorss'), false)
  // Copied video and copied audio: same rule.
  const both = planConversion(info({ video: h264, audio: [aac2] }), FMP4, false)
  assert.deepEqual([both.encodeVideo, both.audio], [false, 'copy'])
  const bothArgs = ffmpegArgs('in.mp4', info({ video: h264, audio: [aac2] }), both, 30, null)
  assert.ok(bothArgs.indexOf('-noaccurate_seek') < bothArgs.indexOf('-ss') && bothArgs.indexOf('-ss') < bothArgs.indexOf('-i'))
  assert.equal(bothArgs.includes('-copypriorss'), false)
})

test('seeking with encoded video and copied audio: -copypriorss 0 drops the audio before -ss (A/V start together)', () => {
  const i = info({ video: hevc10, audio: [ac3x6] })
  for (const target of [TS, AIRPLAY_SURROUND]) {
    const plan = planConversion(i, target, true)
    assert.deepEqual([plan.encodeVideo, plan.audio, plan.audioChannels], [true, 'copy', 6])
    const args = ffmpegArgs('in.mkv', i, plan, 7.7, 'h264_nvenc')
    assert.equal(args.includes('-noaccurate_seek'), false)
    assert.ok(args.indexOf('-ss') < args.indexOf('-i'))
    const at = args.indexOf('-copypriorss')
    assert.ok(at > args.indexOf('-c:a') && at < args.lastIndexOf('-f'), 'output option, after the codecs')
    assert.equal(args[at + 1], '0')
  }
  // Audio-only conversions that copy the audio get it too.
  const audioOnly = planConversion(info({ video: h264, audio: [aac2] }), AUDIO_MP4, false)
  assert.deepEqual([audioOnly.hasVideo, audioOnly.audio], [false, 'copy'])
  const a = ffmpegArgs('in.mkv', info({ video: h264, audio: [aac2] }), audioOnly, 12, null)
  assert.equal(a[a.indexOf('-copypriorss') + 1], '0')
  assert.equal(a.includes('-noaccurate_seek'), false)
})

test('seeking with everything encoded, or not seeking: no seek flags', () => {
  const i = info({ video: hevc10, audio: [ac3x6] })
  const plan = planConversion(i, FMP4, false)
  assert.deepEqual([plan.encodeVideo, plan.audio], [true, 'encode'])
  const args = ffmpegArgs('in.mkv', i, plan, 7.7, 'libx264')
  assert.equal(args.includes('-noaccurate_seek') || args.includes('-copypriorss'), false)
  assert.equal(args[args.indexOf('-ss') + 1], '7.700')
  for (const start of [0, 0.4]) {
    for (const [inf, target, pass] of [[info({ video: h264, audio: [ac3x6] }), FMP4, false], [i, TS, true]] as const) {
      const p = planConversion(inf, target, pass)
      const a = ffmpegArgs('in.mkv', inf, p, start, 'libx264')
      assert.equal(a.includes('-ss') || a.includes('-noaccurate_seek') || a.includes('-copypriorss'), false)
    }
  }
})

test('ffprobe pixel formats: 10-bit and 4:2:2/4:4:4 are re-encoded, 8-bit 4:2:0 is copied', () => {
  const base = info({ container: 'mp4', video: { index: 0, codec: 'h264', highBitDepth: true }, audio: [aac2] })
  const probed = (pix: string | undefined): ProbeInfo => applyFfprobe(base, {
    streams: [
      { index: 0, codec_type: 'video', codec_name: 'h264', width: 1280, height: 720, avg_frame_rate: '30/1', ...(pix ? { pix_fmt: pix } : {}) },
      { index: 1, codec_type: 'audio', codec_name: 'aac', channels: 2 },
    ],
    format: { duration: '6.0' },
  })
  // High 4:4:4 Predictive used to lose the header parser's flag and was copied to the TV as is.
  for (const pix of ['yuv444p', 'yuvj444p', 'yuv422p', 'yuv420p10le', 'yuv422p10le', 'yuv444p12le', 'p010le', 'gbrp', 'yuv444p16le']) {
    const merged = probed(pix)
    assert.equal(merged.video?.highBitDepth, true, pix)
    assert.equal(planConversion(merged, FMP4, false).encodeVideo, true, pix)
  }
  for (const pix of ['yuv420p', 'yuvj420p', 'nv12']) {
    const merged = probed(pix)
    assert.equal(merged.video?.highBitDepth, undefined, pix)
    assert.equal(planConversion(merged, FMP4, false).encodeVideo, false, pix)
  }
  // No pixel format from ffprobe: the header parser's verdict stays.
  assert.equal(probed(undefined).video?.highBitDepth, true)
  assert.equal(probed('unknown').video?.highBitDepth, true)
})

test('every H.264 encoder outputs 8-bit 4:2:0; libx264 picks its own level', () => {
  for (const encoder of ENCODER_ORDER) {
    const args = encoderArgs(encoder, 24)
    const pix = args[args.indexOf('-pix_fmt') + 1]
    assert.ok(pix === 'yuv420p' || pix === 'nv12', `${encoder}: ${pix}`)
    assert.equal(args[args.indexOf('-g') + 1], '48')
  }
  assert.equal(encoderArgs('libx264', 60).includes('-level:v'), false)
  assert.equal(encoderArgs('h264_nvenc', 30)[encoderArgs('h264_nvenc', 30).indexOf('-pix_fmt') + 1], 'yuv420p')
  // 10-bit HEVC to H.264 through NVENC: the pixel format is forced down to 8-bit 4:2:0.
  const i = info({ video: hevc10, audio: [ac3x6] })
  const args = ffmpegArgs('in.mkv', i, planConversion(i, FMP4, false), 0, 'h264_nvenc')
  assert.deepEqual(args.slice(args.indexOf('-c:v'), args.indexOf('-c:v') + 2), ['-c:v', 'h264_nvenc'])
  assert.equal(args[args.indexOf('-pix_fmt') + 1], 'yuv420p')
  assert.deepEqual(args.slice(args.indexOf('-c:a'), args.indexOf('-c:a') + 6), ['-c:a', 'aac', '-b:a', '192k', '-ac', '2'])
})
