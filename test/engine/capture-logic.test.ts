import assert from 'node:assert/strict'
import { test } from 'node:test'
import { ChunkOrder } from '../../src/capture/chunk-order.ts'
import { audioBitsPerSecond, listFormats, pickMime } from '../../src/capture/formats.ts'
import { layoutInside, outputSize, sizeDrifted } from '../../src/capture/geometry.ts'
import { PcmBlocker, toInt16 } from '../../src/capture/pcm-blocks.ts'
import type { PcmMessage } from '../../src/capture/pcm-blocks.ts'
import { StereoResampler } from '../../src/capture/resampler.ts'
import { codecNames, orderVideoCodecs, tuneAnswer } from '../../src/capture/sdp.ts'
import type { RecorderChunkMeta } from '../../src/shared/engine.ts'

test('output size keeps the shape, stays even, never enlarges', () => {
  assert.deepEqual(outputSize({ width: 2400, height: 1600 }, { width: 1920, height: 1080 }), { width: 1620, height: 1080 })
  assert.deepEqual(outputSize({ width: 1001, height: 701 }, { width: 1920, height: 1080 }), { width: 1000, height: 700 })
  assert.deepEqual(outputSize({ width: 1920, height: 1080 }, { width: 3840, height: 2160 }), { width: 1920, height: 1080 })
  assert.deepEqual(outputSize({ width: 60, height: 30 }, { width: 1920, height: 1080 }), { width: 128, height: 128 })
  for (let w = 130; w < 4000; w += 137) {
    for (let h = 130; h < 3000; h += 211) {
      const out = outputSize({ width: w, height: h }, { width: 1920, height: 1080 })
      assert.ok(out.width % 2 === 0 && out.height % 2 === 0, `${w}x${h}`)
      assert.ok(out.width <= 1920 && out.height <= 1080 && out.width <= w && out.height <= h, `${w}x${h}`)
      if (Math.min(out.width, out.height) > 128) assert.ok(Math.abs(out.width / out.height / (w / h) - 1) < 0.02, `${w}x${h}`)
    }
  }
})

test('layout centres and pads', () => {
  const full = { width: 1280, height: 720 }
  assert.deepEqual(layoutInside(full, full, 0), { x: 0, y: 0, ...full })
  assert.deepEqual(layoutInside(full, full, 5), { x: 32, y: 18, width: 1216, height: 684 })
  // A window that became narrower sits between black bars instead of being stretched.
  assert.deepEqual(layoutInside({ width: 600, height: 720 }, full, 0), { x: 340, y: 0, width: 600, height: 720 })
  assert.deepEqual(layoutInside({ width: 1001, height: 701 }, { width: 1000, height: 700 }, 0), { x: 0, y: 0, width: 1000, height: 700 })
  assert.equal(sizeDrifted({ width: 1000, height: 700 }, { width: 1040, height: 700 }), false)
  assert.equal(sizeDrifted({ width: 1000, height: 700 }, { width: 1600, height: 900 }), true)
})

function tone(frequency: number, rate: number, frames: number): Float32Array {
  return Float32Array.from({ length: frames }, (_, i) => 0.5 * Math.sin((2 * Math.PI * frequency * i) / rate))
}

test('resampler: exact rate, clean tone, attenuates what 44.1 kHz cannot carry', () => {
  const run = (frequency: number): Float32Array => {
    const input = tone(frequency, 48000, 48000)
    const silence = new Float32Array(128)
    const resampler = new StereoResampler(48000, 44100)
    const out: number[] = []
    for (let i = 0; i < 48000; i += 128) {
      resampler.process(input.subarray(i, i + 128), silence, (l, r) => {
        out.push(l)
        assert.equal(r, 0)
      })
    }
    return Float32Array.from(out)
  }
  for (const frequency of [100, 1000, 15000]) {
    const out = run(frequency)
    assert.equal(out.length, 44100)
    // Fit amplitude and phase of the expected tone, then look at what is left over.
    let s = 0
    let c = 0
    const from = 2000
    const n = 39690 // whole periods of every test tone
    const w = (2 * Math.PI * frequency) / 44100
    for (let i = from; i < from + n; i++) {
      s += out[i]! * Math.sin(w * i)
      c += out[i]! * Math.cos(w * i)
    }
    s *= 2 / n
    c *= 2 / n
    let error = 0
    for (let i = from; i < from + n; i++) error += (out[i]! - s * Math.sin(w * i) - c * Math.cos(w * i)) ** 2
    const db = 10 * Math.log10(error / n / 0.125)
    assert.ok(Math.abs(Math.hypot(s, c) - 0.5) < 0.01, `${frequency} Hz amplitude ${Math.hypot(s, c)}`)
    assert.ok(db < -60, `${frequency} Hz residual ${db.toFixed(1)} dB`)
  }
  const aliased = run(23500).subarray(2000, 42000)
  assert.ok(aliased.every(v => Math.abs(v) < 0.01))
})

test('pcm blocks: exact multiples, gapless index, silence flag', () => {
  for (const [outputRate, blockFrames] of [[44100, 352], [48000, 480], [44100, 4096]] as const) {
    const messages: PcmMessage[] = []
    const blocker = new PcmBlocker({ inputRate: 48000, outputRate, blockFrames }, m => messages.push(m))
    const silence = new Float32Array(128)
    const loud = tone(440, 48000, 128).fill(0.25)
    for (let i = 0; i < 750; i++) blocker.push(i < 375 ? silence : loud, i < 375 ? silence : loud)
    let expected = 0
    for (const m of messages) {
      assert.equal(m.frames % blockFrames, 0)
      assert.equal(m.data.byteLength, m.frames * 4)
      assert.equal(m.frameIndex, expected)
      expected += m.frames
      assert.equal(m.silent, new Int16Array(m.data).every(v => v === 0))
    }
    assert.ok(expected > outputRate * 2 - blockFrames * 4 && expected <= outputRate * 2)
    assert.equal(messages[0]!.silent, true)
    assert.equal(messages.at(-1)!.silent, false)
  }
  assert.throws(() => new PcmBlocker({ inputRate: 48000, outputRate: 44100, blockFrames: 0 }, () => undefined), RangeError)
  assert.equal(toInt16(2), 32767)
  assert.equal(toInt16(-2), -32768)
  assert.equal(toInt16(Number.NaN), 0)
})

test('chunks keep their order although reads finish out of order', async () => {
  const got: Array<[RecorderChunkMeta, number]> = []
  const order = new ChunkOrder((meta, data) => got.push([meta, data[0]!]), () => 0)
  const read = (value: number, ms: number) => () =>
    new Promise<ArrayBuffer>(resolve => setTimeout(() => resolve(Uint8Array.of(value).buffer), ms))
  const g0 = order.begin()
  order.push(g0, read(1, 30))
  order.push(g0, read(2, 1))
  order.push(g0, async () => new ArrayBuffer(0)) // empty chunks do not count
  order.push(g0, read(3, 10))
  await order.settled()
  assert.deepEqual(got.map(([m, v]) => [m.generation, m.seq, m.init, v]), [[0, 0, true, 1], [0, 1, false, 2], [0, 2, false, 3]])

  order.push(g0, read(4, 20)) // still being read when the recorder restarts
  const g1 = order.begin()
  order.push(g0, read(5, 1))
  order.push(g1, read(6, 1))
  await order.settled()
  assert.deepEqual(got.slice(3).map(([m, v]) => [m.generation, m.seq, m.init, v]), [[1, 0, true, 6]])

  order.push(g1, () => Promise.reject(new Error('gone')))
  order.push(g1, read(7, 1))
  await order.settled()
  assert.equal(got.at(-1)![1], 7)
  order.push(g1, read(8, 5))
  order.close()
  await order.settled()
  assert.equal(got.at(-1)![1], 7)
})

test('recorder formats', () => {
  const formats = listFormats(() => true)
  assert.deepEqual(
    [formats[0]!.container, formats[0]!.videoCodec, formats[0]!.audioCodec, formats[0]!.mimeType],
    ['mp4', 'h264', 'aac', 'video/mp4;codecs=avc1.640028,mp4a.40.2'],
  )
  assert.equal(pickMime('mp4', 'h264', 'aac', m => m.includes('42E01F')), 'video/mp4;codecs=avc1.42E01F,mp4a.40.2')
  assert.equal(pickMime('mp4', null, 'aac', () => true), 'audio/mp4;codecs=mp4a.40.2')
  assert.equal(pickMime('webm', 'vp8', null, () => false), null)
  assert.equal(pickMime('mp4', null, null, () => true), null)
  assert.equal(audioBitsPerSecond('aac', 256), 192000)
  assert.equal(audioBitsPerSecond('aac', 100), 96000)
  assert.equal(audioBitsPerSecond('opus', 100), 100000)
})

test('codec order and answer tuning', () => {
  const codecs = [
    { mimeType: 'video/VP8' },
    { mimeType: 'video/rtx' },
    { mimeType: 'video/H264', sdpFmtpLine: 'packetization-mode=1;profile-level-id=42001f' },
    { mimeType: 'video/H264', sdpFmtpLine: 'packetization-mode=0;profile-level-id=42e01f' },
    { mimeType: 'video/H264', sdpFmtpLine: 'packetization-mode=1;profile-level-id=42e01f' },
    { mimeType: 'video/AV1' },
    { mimeType: 'video/VP9' },
  ]
  const ordered = orderVideoCodecs(codecs)
  assert.equal(ordered[0], codecs[4])
  assert.equal(ordered.length, codecs.length)
  assert.equal(ordered.at(-1), codecs[1])
  assert.deepEqual(codecNames(codecs), ['H264', 'VP8', 'VP9', 'AV1'])

  const answer = [
    'v=0', 'm=video 9 UDP/TLS/RTP/SAVPF 102 96 103', 'a=rtpmap:102 H264/90000', 'a=fmtp:102 packetization-mode=1',
    'a=rtpmap:96 VP8/90000', 'a=rtpmap:103 rtx/90000', 'a=fmtp:103 apt=102',
    'm=audio 9 UDP/TLS/RTP/SAVPF 111 0', 'a=rtpmap:111 opus/48000/2', 'a=fmtp:111 minptime=10;useinbandfec=1', 'a=rtpmap:0 PCMU/8000', '',
  ].join('\r\n')
  const tuned = tuneAnswer(answer, { startVideoKbps: 2000 }).split('\r\n')
  assert.ok(tuned.includes('a=fmtp:102 packetization-mode=1;x-google-start-bitrate=2000'))
  assert.ok(tuned.includes('a=fmtp:96 x-google-start-bitrate=2000'))
  assert.ok(tuned.includes('a=fmtp:103 apt=102'))
  const opus = tuned.find(l => l.startsWith('a=fmtp:111'))!
  assert.match(opus, /minptime=10/)
  assert.match(opus, /stereo=1/)
  assert.equal(opus.match(/useinbandfec/g)!.length, 1)
  assert.equal(tuned.at(-1), '')
})
