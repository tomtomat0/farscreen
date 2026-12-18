import assert from 'node:assert/strict'
import { test } from 'node:test'
import { Mp4Error, Mp4StreamParser, parseAudioSpecificConfig, parseInit } from '../../src/main/streams/fmp4.ts'
import { adtsHeader, crc32mpeg, TS_BASE } from '../../src/main/streams/mpegts.ts'
import { Mp4Packetizer, TsPacketizer, WebmPacketizer } from '../../src/main/streams/packets.ts'
import type { Packet, Packetizer } from '../../src/main/streams/packets.ts'
import { WebmStreamParser } from '../../src/main/streams/webm.ts'
import {
  A, MetaSource, PPS, SPS, V, aac, frame, makeFragment, makeInit, makeSecond, nals, readTs, webmBlock, webmCluster, webmHeader,
} from './synth.ts'

const run = (p: Packetizer, meta: MetaSource, data: Buffer): ReturnType<Packetizer['push']> => p.push(meta.next(), data)
const packets = (items: ReturnType<Packetizer['push']>): Packet[] => items.flatMap(i => (i.type === 'packet' ? [i.packet] : []))

test('init segment: codecs, parameter sets, defaults', () => {
  const init = parseInit(makeInit())
  assert.deepEqual(init.tracks.map(t => t.codec), ['avc1.64002a', 'mp4a.40.2'])
  assert.deepEqual(init.tracks[0].avc, { nalLengthSize: 4, sps: [SPS], pps: [PPS], width: 1920, height: 1080 })
  assert.equal(init.tracks[1].aac?.sampleRate, 48000)
  assert.equal(init.tracks[0].defaultDuration, 1000)
  assert.equal(init.signature, parseInit(makeInit()).signature)
  assert.notEqual(init.signature, parseInit(makeInit({ width: 1280 })).signature)
})

test('AudioSpecificConfig with explicit SBR describes the core', () => {
  // AOT 5, 24 kHz, stereo, extension 48 kHz, core AOT 2
  assert.deepEqual(parseAudioSpecificConfig(Buffer.from([0x2b, 0x11, 0x88, 0x00])), {
    objectType: 2, sampleRateIndex: 6, sampleRate: 24000, channels: 2,
  })
  assert.throws(() => parseAudioSpecificConfig(Buffer.from([0x11])), Mp4Error)
})

test('stream parser copes with any chunking and returns exact samples', () => {
  const stream = Buffer.concat([makeInit(), makeSecond(0), makeSecond(1)])
  for (const step of [1, 7, 1000, stream.length]) {
    const parser = new Mp4StreamParser()
    const items = []
    for (let i = 0; i < stream.length; i += step) items.push(...parser.push(stream.subarray(i, i + step)))
    assert.deepEqual(items.map(i => i.type), ['init', 'fragment', 'fragment', 'fragment', 'fragment'])
    const last = items[4]
    assert.ok(last.type === 'fragment')
    const r = last.fragment.runs[0]
    assert.equal(r.baseTime, 30000)
    assert.equal(r.duration, 30000)
    assert.equal(r.samples[0].key, true)
    assert.equal(r.samples[1].key, false)
    assert.deepEqual(r.samples[3].data, frame(false, 33).data)
  }
})

test('damaged MP4 is rejected instead of read out of bounds', () => {
  const good = makeFragment([{ track: V, time: 0, samples: [frame(true, 1)] }])
  let rejected = 0
  for (let i = 0; i < good.length - 320; i++) {
    const bad = Buffer.from(good)
    bad[i] ^= 0xff
    const parser = new Mp4StreamParser()
    parser.push(makeInit())
    try {
      parser.push(bad)
    } catch (err) {
      assert.ok(err instanceof Mp4Error, String(err))
      rejected++
    }
  }
  assert.ok(rejected > 5)
})

test('continuous MP4: a restart with the same configuration continues the timeline', () => {
  for (const tfdt64 of [true, false]) {
    const p = new Mp4Packetizer(true)
    const meta = new MetaSource()
    const frag = (n: number): Buffer => makeFragment([{ track: V, time: n * 30000, samples: Array.from({ length: 30 }, (_, i) => frame(i === 0, i)) }], { tfdt64 })
    run(p, meta, makeInit())
    run(p, meta, frag(0))
    run(p, meta, frag(1))
    meta.restart()
    const restarted = run(p, meta, makeInit())
    assert.equal(restarted[0].type === 'header' && restarted[0].compatible, true)
    const [after] = packets(run(p, meta, frag(0)))
    assert.equal(after.time, 2)
    assert.equal(after.start, true)
    const parser = new Mp4StreamParser()
    parser.push(makeInit())
    const [item] = parser.push(after.data)
    assert.ok(item.type === 'fragment')
    assert.equal(item.fragment.runs[0].baseTime, 60000)
    meta.restart()
    const changed = run(p, meta, makeInit({ width: 800 }))
    assert.equal(changed[0].type === 'header' && changed[0].compatible, false)
  }
})

test('MP4 packets: audio stays with the key frame that follows; stale generations are dropped', () => {
  const p = new Mp4Packetizer(true)
  const meta = new MetaSource()
  run(p, meta, makeInit())
  const out = packets(run(p, meta, makeSecond(0)))
  assert.equal(out.length, 1)
  assert.equal(out[0].start, true)
  assert.equal(out[0].data.length, makeSecond(0).length)
  meta.restart()
  run(p, meta, makeInit())
  assert.deepEqual(p.push({ seq: 5, generation: 0, init: false, timecodeMs: 0 }, makeSecond(1)), [])
})

test('MPEG-TS output parses back: tables, continuity, timestamps, NAL units, ADTS', () => {
  const p = new TsPacketizer()
  const meta = new MetaSource()
  const out: Packet[] = []
  run(p, meta, makeInit())
  for (let n = 0; n < 4; n++) out.push(...packets(run(p, meta, makeSecond(n))))
  const firstStart = out.findIndex(x => x.start)
  const ts = readTs(Buffer.concat(out.slice(firstStart).map(x => x.data)))
  assert.deepEqual(ts.firstPids.slice(0, 3), [0, 0x1000, 0x100])
  assert.deepEqual(ts.pmt, [{ type: 0x1b, pid: 0x100 }, { type: 0x0f, pid: 0x101 }])
  const video = ts.pes.filter(x => x.pid === 0x100)
  const audio = ts.pes.filter(x => x.pid === 0x101)
  assert.ok(video.length >= 90 && audio.length >= 130)
  assert.equal(video[0].pts, TS_BASE)
  assert.equal(video[30].pts, TS_BASE + 90000)
  assert.deepEqual(nals(video[0].data).map(n => n[0] & 31), [9, 7, 8, 5])
  assert.deepEqual(nals(video[1].data).map(n => n[0] & 31), [9, 1])
  assert.deepEqual(nals(video[1].data)[1], frame(false, 1).data.subarray(4))
  assert.equal(video[0].randomAccess, true)
  assert.equal(video[1].randomAccess, false)
  const a = audio[0].data
  assert.deepEqual([a[0], a[1]], [0xff, 0xf1])
  assert.equal(((a[3] & 3) << 11) | (a[4] << 3) | (a[5] >> 5), a.length)
  assert.equal(a.length, 207)
  // The clock must never run ahead of the data and never pause for long.
  for (let i = 1; i < ts.pcrs.length; i++) {
    assert.ok(ts.pcrs[i] > ts.pcrs[i - 1])
    assert.ok(ts.pcrs[i] - ts.pcrs[i - 1] <= 9000)
  }
  // Audio and video are interleaved, not one second of one after the other.
  const order = ts.pes.map(x => x.pid)
  assert.ok(order.slice(0, 20).includes(0x100) && order.slice(0, 20).includes(0x101))
})

test('MPEG-TS: B-frame offsets, restart keeps time and continuity, audio only', () => {
  const p = new TsPacketizer()
  const meta = new MetaSource()
  run(p, meta, makeInit({ audio: false }))
  const frag = (cto: number): Buffer => makeFragment([{ track: V, time: 0, samples: [{ ...frame(true, 1), cto }, frame(false, 2)] }])
  const out = packets(run(p, meta, frag(2000)))
  meta.restart()
  const header = run(p, meta, makeInit({ audio: false, width: 640 }))
  assert.equal(header[0].type === 'header' && header[0].compatible, true)
  out.push(...packets(run(p, meta, frag(0))))
  const ts = readTs(Buffer.concat(out.map(x => x.data)))
  assert.equal(ts.pes[0].pts - ts.pes[0].dts, 6000)
  assert.deepEqual(ts.pes.map(x => x.dts - TS_BASE), [0, 3000, 6000, 9000])

  const q = new TsPacketizer()
  const m2 = new MetaSource()
  run(q, m2, makeInit({ video: false }))
  const audio = packets(run(q, m2, makeSecond(0, { video: false })))
  assert.equal(audio[0].start, true)
  assert.ok(audio.filter(x => x.start).length >= 2)
  const parsed = readTs(Buffer.concat(audio.map(x => x.data)))
  assert.deepEqual(parsed.pmt, [{ type: 0x0f, pid: 0x101 }])
  assert.ok(parsed.pcrs.length >= 10)
})

test('MPEG-TS does not wait forever for a silent track', () => {
  const p = new TsPacketizer()
  const meta = new MetaSource()
  run(p, meta, makeInit())
  let count = 0
  for (let n = 0; n < 4; n++) count += packets(run(p, meta, makeSecond(n, { audio: false }))).length
  assert.ok(count >= 60)
})

test('reference values: CRC-32/MPEG-2 and ADTS header', () => {
  assert.equal(crc32mpeg(Buffer.from('123456789')), 0x0376e6e7)
  assert.equal(adtsHeader({ objectType: 2, sampleRateIndex: 3, sampleRate: 48000, channels: 2 }, 100).toString('hex'), 'fff14c800d7ffc')
})

test('WebM: late joining at key frames and seamless restart', () => {
  const p = new WebmPacketizer()
  const meta = new MetaSource()
  // Boundaries of chunks fall inside elements, as MediaRecorder does it.
  const all = Buffer.concat([
    webmHeader(), webmCluster(0), webmBlock(1, 0, true, 1), webmBlock(2, 10, true, 2), webmBlock(1, 33, false, 3),
    webmCluster(1000), webmBlock(1, 0, true, 4), webmBlock(1, 33, false, 5),
  ])
  const items = []
  const cut = [0, 60, 130, 250, all.length]
  for (let i = 1; i < cut.length; i++) items.push(...run(p, meta, all.subarray(cut[i - 1], cut[i])))
  const out = packets(items)
  assert.equal(items[0].type, 'header')
  assert.deepEqual(out.map(x => x.start), [true, false, false, true, false])
  assert.deepEqual(out.map(x => x.time), [0, 0.01, 0.033, 1, 1.033])
  meta.restart()
  const again = run(p, meta, Buffer.concat([webmHeader(100, 9), webmCluster(0), webmBlock(1, 0, true, 6), webmBlock(1, 33, false, 7)]))
  assert.equal(again[0].type === 'header' && again[0].compatible, true)
  // What a receiver gets is again valid WebM with rising times.
  const header = items[0].type === 'header' ? items[0].data! : Buffer.alloc(0)
  const parser = new WebmStreamParser()
  const blocks = parser.push(Buffer.concat([header, ...out.slice(3).map(x => x.data), ...packets(again).map(x => x.data)]))
    .flatMap(i => (i.type === 'block' ? [i.block] : []))
  assert.deepEqual(blocks.map(b => b.time), [1000, 1033, 1053, 1086])
  assert.deepEqual(blocks.map(b => b.data[b.data.length - 1]), [4, 5, 6, 7])
  meta.restart()
  const changed = run(p, meta, webmHeader(50))
  assert.equal(changed[0].type === 'header' && changed[0].compatible, false)
})

test('samples of two tracks in one moof', () => {
  const parser = new Mp4StreamParser()
  parser.push(makeInit())
  const [item] = parser.push(makeFragment([
    { track: V, time: 0, samples: [frame(true, 5)] }, { track: A, time: 0, samples: [aac(6), aac(7)] },
  ]))
  assert.ok(item.type === 'fragment')
  assert.deepEqual(item.fragment.runs.map(r => r.samples.length), [1, 2])
  assert.deepEqual(item.fragment.runs[1].samples[1].data, aac(7).data)
})

test('restart with swapped track numbers, as Chromium does it when audio delivers first', () => {
  const p = new Mp4Packetizer(true)
  const meta = new MetaSource()
  const [first] = run(p, meta, makeInit())
  run(p, meta, makeSecond(0))
  meta.restart()
  const [header] = run(p, meta, makeInit({ swapIds: true }))
  assert.ok(first.type === 'header' && header.type === 'header' && header.compatible)
  // Late joiners get the header that matches the ids in the fragments.
  assert.deepEqual(header.data, first.data)
  const swapped = makeFragment([{ track: A, time: 0, samples: [frame(true, 1)] }, { track: V, time: 0, samples: [aac(2)] }])
  const [packet] = packets(run(p, meta, swapped))
  assert.equal(packet.start, true)
  const parser = new Mp4StreamParser()
  parser.push(header.data!)
  const [item] = parser.push(packet.data)
  assert.ok(item.type === 'fragment')
  assert.deepEqual(item.fragment.runs.map(r => r.trackId), [V, A])
  assert.deepEqual(item.fragment.runs[1].samples[0].data, aac(2).data)

  const w = new WebmPacketizer()
  const m2 = new MetaSource()
  const [a] = run(w, m2, Buffer.concat([webmHeader(), webmCluster(0), webmBlock(1, 0, true, 1)]))
  m2.restart()
  const items = run(w, m2, Buffer.concat([webmHeader(100, 5, 2), webmCluster(0), webmBlock(2, 0, true, 2), webmBlock(1, 5, true, 3)]))
  assert.ok(a.type === 'header' && items[0].type === 'header' && items[0].compatible)
  assert.deepEqual(items[0].data, a.data)
  const blocks = new WebmStreamParser().push(Buffer.concat([a.data!, ...packets(items).map(x => x.data)]))
    .flatMap(i => (i.type === 'block' ? [i.block.track] : []))
  assert.deepEqual(blocks, [1, 2])
})
