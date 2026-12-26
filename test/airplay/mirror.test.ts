/**
 * AirPlay screen mirroring sender against the mock receiver (mirror-mock.ts): FairPlay, SETUP
 * order, both picture ciphers, NTP/PTP timestamps, heartbeat, /feedback, TEARDOWN, losses.
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import { nullLogger } from '../../src/main/core/log.ts'
import type { MirrorFormat, MirrorSink } from '../../src/main/core/types.ts'
import type { RaopClient } from '../../src/main/core/wiring.ts'
import type { EncodedChunkMeta } from '../../src/shared/engine.ts'
import { errorCode } from '../../src/shared/model.ts'
import { encryptControl } from '../../src/main/receivers/airplay/pairing.ts'
import { Wire } from '../../src/main/receivers/airplay/wire.ts'
import { MirrorSession, PtpUnavailable, displayOf, displayRate, mirrorFormat, mirrorPolicy } from '../../src/main/receivers/airplay/mirror/session.ts'
import type { MirrorOptions } from '../../src/main/receivers/airplay/mirror/session.ts'
import { codecPayload, parseAvcc, toFourByteLengths } from '../../src/main/receivers/airplay/mirror/stream.ts'
import { compactTimestamp, nowMs, timestampMs } from '../../src/main/receivers/airplay/mirror/clock.ts'
import { makeAirplayDriver } from '../../src/main/receivers/airplay/index.ts'
import { MirrorMock, timestampToMs } from './mirror-mock.ts'
import type { MirrorMockOptions } from './mirror-mock.ts'

const SPS = Buffer.from('6764002aacd940780227e5c05a808080a0000003002000000781e30632c0', 'hex')
const PPS = Buffer.from('68ebe3cb22c0', 'hex')
const WANT: MirrorFormat = { width: 1920, height: 1080, fps: 30, maxVideoKbps: 6000 }

/** avcC as WebCodecs hands it out (4-byte NAL lengths). */
function avcc(sps = SPS, pps = PPS): Buffer {
  return Buffer.concat([Buffer.from([1, sps[1]!, sps[2]!, sps[3]!, 0xff, 0xe1]), u16(sps.length), sps, Buffer.from([1]), u16(pps.length), pps])
}
function u16(n: number): Buffer {
  const b = Buffer.alloc(2)
  b.writeUInt16BE(n)
  return b
}
/** One picture: optional SEI, then one slice of `size` bytes (IDR or not), AVCC framed. */
function picture(key: boolean, size: number): Buffer {
  const nals = [Buffer.concat([Buffer.from([0x06]), randomBytes(9)]), Buffer.concat([Buffer.from([key ? 0x65 : 0x41]), randomBytes(size - 1)])]
  return Buffer.concat(nals.flatMap(n => {
    const len = Buffer.alloc(4)
    len.writeUInt32BE(n.length)
    return [len, n]
  }))
}
const meta = (kind: 'config' | 'video', key: boolean): EncodedChunkMeta => ({ kind, key, captureMs: Date.now(), encodedMs: Date.now(), width: 1280, height: 720 })

async function until(cond: () => boolean, what: string, ms = 4000): Promise<void> {
  const end = Date.now() + ms
  while (!cond()) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`)
    await new Promise(r => setTimeout(r, 10))
  }
}

async function withMock(o: MirrorMockOptions, run: (mock: MirrorMock) => Promise<void>): Promise<void> {
  const mock = new MirrorMock(o)
  await mock.start()
  try {
    await run(mock)
  } finally {
    await mock.stop()
  }
}

async function openOn(mock: MirrorMock, extra: Partial<MirrorOptions> = {}): Promise<{ session: MirrorSession; wire: Wire; lost: Array<[boolean, string]> }> {
  const wire = await Wire.connect(mock.host, mock.port, 'Mock', 2000)
  if (mock.o.secret) encryptControl(wire, mock.o.secret)
  const lost: Array<[boolean, string]> = []
  const session = await MirrorSession.open({
    control: wire, secret: mock.o.secret ?? null, host: mock.host, port: mock.port, name: 'Mock', features: mock.features,
    sourceVersion: '770.8.1', sender: { deviceId: '02:11:22:33:44:55', name: 'Desk PC' }, log: nullLogger, want: WANT,
    requestTimeoutMs: 2000, onLost: (b, r) => lost.push([b, r]), ...extra,
  })
  return { session, wire, lost }
}

/** Sends a short stream: config, key picture, odd-sized pictures (AES-CTR continuity). */
function stream(sink: MirrorSink, count = 12): void {
  sink.write(meta('config', true), avcc())
  for (let i = 0; i < count; i++) sink.write(meta('video', i % 6 === 0), picture(i % 6 === 0, 1000 + i * 37))
}

test('codec packet, avcC parsing and NAL length rewriting', () => {
  const parsed = parseAvcc(avcc())!
  assert.ok(parsed.sps[0]!.equals(SPS) && parsed.pps[0]!.equals(PPS) && parsed.nalLengthSize === 4)
  const p = codecPayload(SPS, PPS)
  assert.deepEqual([...p.subarray(0, 6)], [1, 0x64, 0x00, 0x2a, 0xff, 0xe1])
  assert.deepEqual([...p.subarray(-4)], [2, 0, 0, 0])
  assert.equal(parseAvcc(Buffer.from([1, 2, 3])), null)
  // 2-byte lengths become 4-byte lengths.
  const two = Buffer.from([0, 2, 0x41, 0xaa, 0, 1, 0x06])
  assert.deepEqual([...toFourByteLengths(two, 2)!], [0, 0, 0, 2, 0x41, 0xaa, 0, 0, 0, 1, 0x06])
  assert.equal(toFourByteLengths(Buffer.from([0, 9, 1]), 2), null)
  assert.ok(Math.abs(timestampMs(compactTimestamp(1_700_000_000_123.5)) - 1_700_000_000_123.5) < 0.001)
})

test('policy and format negotiation', () => {
  const atv = (1n << 7n) | (1n << 14n) | (1n << 38n) | (1n << 41n) | (1n << 48n)
  assert.deepEqual(mirrorPolicy(atv, '770.8.1', true), {
    encrypted: true, coreUtils: true, fairPlay: true, timing: 'PTP', recordBeforeMediaSetup: true, audioStreamConnections: false,
  })
  assert.equal(mirrorPolicy(atv, '353.1', true).timing, 'NTP')
  assert.equal(mirrorPolicy(atv, '770.8.1', false).coreUtils, false)
  assert.equal(mirrorPolicy((1n << 7n) | (1n << 14n), null, false).recordBeforeMediaSetup, true)
  const display = displayOf({ displays: [{ widthPixels: 1280, heightPixels: 720, maxFPS: 30 }] })
  assert.deepEqual(display, { width: 1280, height: 720, fps: 30 })
  assert.deepEqual(mirrorFormat(WANT, display), { width: 1280, height: 720, fps: 30, maxVideoKbps: 6000 })
  assert.deepEqual(mirrorFormat({ ...WANT, width: 1280, height: 1024 }, { width: 1920, height: 1080, fps: 60 }), { width: 1280, height: 1024, fps: 30, maxVideoKbps: 6000 })
  // Apple TV 3 (AppleTV3,2, 220.68) gives only refreshRate, the time of one frame: 60 Hz, not 1 frame per second.
  const atv3 = displayOf({ displays: [{ widthPixels: 1280, heightPixels: 720, refreshRate: 0.016666666666666666 }] })
  assert.deepEqual(atv3, { width: 1280, height: 720, fps: 60 })
  assert.equal(mirrorFormat(WANT, atv3).fps, 30)
  assert.equal(displayRate(0, 1 / 50), 50)
  assert.equal(displayRate(0, 60), 60, 'a refreshRate in Hz')
  assert.equal(displayRate(60, 0.0333), 60, 'maxFPS wins')
  assert.equal(displayRate(0, 0), 30, 'unknown')
  assert.equal(displayRate(1, 2), 30, 'implausible rates are not believed')
  assert.equal(mirrorFormat(WANT, { width: 1280, height: 720, fps: 1 }).fps, 10, 'never a near-still stream')
  // Unknown display: the 720p configuration known to work.
  assert.deepEqual(mirrorFormat(WANT, null), { width: 1280, height: 720, fps: 30, maxVideoKbps: 6000 })
})

test('plaintext receiver with FairPlay: ekey at the session root, AES-CTR pictures, NTP timing, heartbeat, teardown', async () => {
  await withMock({ fairPlay: true }, async mock => {
    const { session, wire, lost } = await openOn(mock)
    assert.deepEqual(session.format, { width: 1920, height: 1080, fps: 30, maxVideoKbps: 6000 })
    // FairPlay ran and the receiver recovered the key from the ekey (shk is not sent in the clear).
    assert.ok(mock.fairPlayKey)
    const fpRequests = mock.requests.filter(r => r.uri === '/fp-setup')
    assert.equal(fpRequests.length, 2)
    assert.ok(fpRequests.every(r => r.headers['x-apple-et'] === '32'))
    const [control, audio, video] = mock.setups
    assert.equal(control!.body.isScreenMirroringSession, true)
    assert.equal(control!.body.timingProtocol, 'NTP')
    assert.equal(control!.body.et, 32)
    assert.ok(Buffer.isBuffer(control!.body.ekey) && (control!.body.ekey as Buffer).length === 72)
    assert.equal(((audio!.body.streams as Array<Record<string, unknown>>)[0]!).type, 96)
    const vs = (video!.body.streams as Array<Record<string, unknown>>)[0]!
    assert.equal(vs.type, 110)
    assert.equal(vs.shk, undefined)
    assert.equal(typeof vs.streamConnectionID, 'bigint')
    assert.match(video!.uri, new RegExp(`/${vs.streamConnectionID}$`))
    // RECORD before the media streams (plaintext control).
    const order = mock.requests.map(r => r.method).filter(m => m === 'SETUP' || m === 'RECORD')
    assert.deepEqual(order, ['SETUP', 'RECORD', 'SETUP', 'SETUP'])

    // The sender answers the receiver's NTP probe: reference = our transmit time.
    await until(() => mock.timingReplies.length > 0, 'timing reply')
    const reply = mock.timingReplies[0]!
    assert.equal(reply[1], 0xd3)
    assert.equal(reply.readUInt32BE(8), 0x12345678)

    const keyFrames: number[] = []
    session.on('keyFrame', () => keyFrames.push(1))
    // A picture before any key frame is dropped and a key frame asked for.
    session.write(meta('video', false), picture(false, 500))
    assert.equal(keyFrames.length, 1)
    stream(session)
    await until(() => mock.pictures.length === 12, 'pictures')
    assert.deepEqual(mock.errors, [])
    assert.equal(mock.codecs.length, 1)
    assert.ok(mock.codecs[0]!.sps.equals(SPS) && mock.codecs[0]!.pps.equals(PPS))
    assert.deepEqual([mock.codecs[0]!.width, mock.codecs[0]!.height], [1280, 720])
    assert.deepEqual(mock.pictures.map(p => p.key), [true, false, false, false, false, false, true, false, false, false, false, false])
    assert.deepEqual(mock.pictures[0]!.nalTypes, [6, 5])
    assert.deepEqual(mock.pictures[1]!.nalTypes, [6, 1])
    // NTP: Unix time a little ahead of capture, increasing, no time line.
    const ts = mock.pictures.map(p => p.timestamp)
    assert.ok(ts.every((t, i) => i === 0 || t > ts[i - 1]!))
    const lead = timestampToMs(ts[0]!) - Date.now()
    assert.ok(lead > 50 && lead < 200, `lead ${lead}`)
    assert.ok(mock.pictures.every(p => p.timeline === 0n))

    await until(() => mock.heartbeats >= 1 && mock.feedbacks >= 1, 'heartbeat and feedback', 3000)
    await session.close()
    assert.equal(mock.teardowns, 1)
    assert.deepEqual(lost, [])
    wire.close()
  })
})

test('CoreUtils receiver: encrypted control, ChaCha20-Poly1305 pictures, PTP time line, shk in the descriptor', async () => {
  await withMock({ secret: randomBytes(64), ptp: true }, async mock => {
    const { session, wire } = await openOn(mock)
    const [control, , video] = mock.setups
    assert.equal(control!.body.timingProtocol, 'PTP')
    assert.ok(control!.body.timingPeerInfo)
    // CoreUtils: no FairPlay root fields; the key travels in the (encrypted) descriptor.
    assert.equal(control!.body.ekey, undefined)
    const vs = (video!.body.streams as Array<Record<string, unknown>>)[0]!
    assert.ok(Buffer.isBuffer(vs.shk) && (vs.shk as Buffer).length === 16)
    stream(session, 6)
    await until(() => mock.pictures.length === 6, 'pictures')
    assert.deepEqual(mock.errors, [])
    assert.ok(mock.pictures.every(p => p.timeline === mock.clockId))
    // A newer time line from the event channel is used for the next pictures.
    mock.announceTimeline(0x99n)
    await new Promise(r => setTimeout(r, 100))
    session.write(meta('video', true), picture(true, 800))
    await until(() => mock.pictures.length === 7, 'picture on the new time line')
    assert.equal(mock.pictures[6]!.timeline, 0x99n)
    await session.close()
    wire.close()
  })
})

test('media-first receivers: a refused control SETUP moves the session root to the audio SETUP', async () => {
  await withMock({ fairPlay: true, refuseControlSetup: 455 }, async mock => {
    const { session, wire } = await openOn(mock)
    const [refused, audio, video] = mock.setups
    assert.equal(refused!.body.streams, undefined)
    assert.ok(audio!.body.sessionUUID && Buffer.isBuffer(audio!.body.ekey))
    assert.equal((video!.body.streams as Array<Record<string, unknown>>)[0]!.type, 110)
    stream(session, 3)
    await until(() => mock.pictures.length === 3, 'pictures')
    assert.deepEqual(mock.errors, [])
    await session.close()
    wire.close()
  })
})

test('a receiver that offers no PTP clock makes the sender fall back to NTP', async () => {
  await withMock({ secret: randomBytes(32), ptp: false }, async mock => {
    await assert.rejects(openOn(mock), (err: unknown) => err instanceof PtpUnavailable)
    // The session it had started is released.
    assert.equal(mock.teardowns, 1)
    const { session, wire } = await openOn(mock, { timing: 'NTP' })
    assert.equal(mock.setups.at(-3)!.body.timingProtocol, 'NTP')
    stream(session, 2)
    await until(() => mock.pictures.length === 2, 'pictures')
    await session.close()
    wire.close()
  })
})

test('the receiver ending mirroring is a receiver teardown; a broken connection is not', async () => {
  await withMock({ fairPlay: true }, async mock => {
    const a = await openOn(mock)
    stream(a.session, 1)
    await until(() => mock.pictures.length === 1, 'picture')
    mock.endMirroring()
    await until(() => a.lost.length === 1, 'loss')
    assert.equal(a.lost[0]![0], true)
    a.wire.close()

    const b = await openOn(mock)
    b.session.write(meta('config', true), avcc())
    b.session.write(meta('video', true), picture(true, 100))
    await until(() => mock.pictures.length === 2, 'second picture')
    mock.breakData()
    await until(() => b.lost.length === 1, 'loss')
    assert.equal(b.lost[0]![0], false)
    b.wire.close()
  })
})

test('driver: an AirPlay receiver probed by address mirrors through the connection; failures fall back to HLS', async () => {
  await withMock({ fairPlay: true }, async mock => {
    const raop: RaopClient = { canStream: () => ({ ok: true }), open: async () => { throw new Error('no audio') } }
    const values = new Map<string, unknown>()
    const store = { getValue: <T>(k: string, d: T): T => (values.has(k) ? values.get(k) as T : d), setValue: (k: string, v: unknown) => values.set(k, v) }
    const driver = makeAirplayDriver({ log: nullLogger, store, app: { deviceName: () => 'Desk PC' }, raop } as never, { probePort: mock.port })
    const [draft] = await driver.probe!(mock.host, new AbortController().signal)
    assert.ok(draft)
    assert.equal(draft.capabilities.liveLatency, 'realtime')
    const receiver = { ...draft, online: true, lastSeen: 0, paired: false, source: 'manual' as const }
    assert.equal(driver.liveFormats(receiver, { video: true, audio: false })[0]!.transport, 'airplay-mirror')
    const conn = await driver.connect(receiver, null)
    const closed: unknown[] = []
    conn.on('closed', c => closed.push(c))
    const sink = await conn.openMirror!({ ...WANT, width: 1280, height: 720 })
    stream(sink, 6)
    await until(() => mock.pictures.length === 6, 'pictures')
    assert.deepEqual(mock.errors, [])
    await sink.close()
    assert.equal(mock.teardowns, 1)
    // The connection stays usable: mirror again.
    const again = await conn.openMirror!(WANT)
    stream(again, 1)
    await until(() => mock.pictures.length === 7, 'picture of the second session')
    await conn.close()
    assert.equal(mock.teardowns, 2)
    assert.deepEqual(closed, [{ byReceiver: false, reason: 'closed' }])

    // A receiver that refuses mirroring: the error surfaces and HLS is offered from then on.
    mock.o.refuseControlSetup = 500
    const conn2 = await driver.connect(receiver, null)
    await assert.rejects(conn2.openMirror!(WANT), (err: unknown) => errorCode(err) === 'rejected')
    await conn2.close()
    assert.equal(driver.liveFormats(receiver, { video: true, audio: false })[0]!.transport, 'hls')
  })
})

// ---- sound ----------------------------------------------------------------------------------

/** A 440 Hz tone (left) and 660 Hz (right), s16le stereo, starting at sample `from`. */
function tone(frames: number, from: number): Buffer {
  const b = Buffer.alloc(frames * 4)
  for (let i = 0; i < frames; i++) {
    const t = (from + i) / 44100
    b.writeInt16LE(Math.round(Math.sin(2 * Math.PI * 440 * t) * 12000), i * 4)
    b.writeInt16LE(Math.round(Math.sin(2 * Math.PI * 660 * t) * 8000), i * 4 + 2)
  }
  return b
}

/**
 * Feeds `blocks` blocks of 352 frames in real time, like a capture does (a block when its last
 * sample is in, late ones together); returns the local times each was written.
 */
async function feedTone(session: MirrorSession, blocks: number, from = 0): Promise<number[]> {
  const written: number[] = []
  const start = nowMs()
  for (let i = 0; i < blocks;) {
    while (i < blocks && nowMs() >= start + ((i + 1) * 352 * 1000) / 44100) {
      const index = from + i * 352
      session.writeAudio(tone(352, index), { frameIndex: index, frames: 352, silent: false })
      written.push(nowMs())
      i++
    }
    await new Promise(r => setTimeout(r, 1))
  }
  return written
}

test('sound, FairPlay receiver: ALAC in AES-128-CBC with the FairPlay key, sync packets line sound up with the picture', async () => {
  await withMock({ fairPlay: true }, async mock => {
    const { session, wire } = await openOn(mock, { audio: true })
    assert.equal(session.audio, true)
    const desc = (mock.setups[1]!.body.streams as Array<Record<string, unknown>>)[0]!
    assert.deepEqual([desc.type, desc.ct, desc.spf, desc.sr, desc.audioFormat, desc.usingScreen, desc.latencyMax], [96, 2, 352, 44100, 0x40000, true, 6615])
    assert.equal(desc.shk, undefined)
    // Nothing before the first picture.
    await feedTone(session, 2)
    assert.equal(mock.audio.length, 0)
    stream(session, 1)
    await until(() => mock.pictures.length === 1, 'picture')
    const written = await feedTone(session, 40, 352 * 2)
    await until(() => mock.audio.length === 40, 'sound packets')
    assert.deepEqual(mock.errors, [])
    // Lossless: what the receiver decodes is exactly the tone.
    assert.ok(Buffer.concat(mock.audio.map(a => a.pcm)).equals(tone(40 * 352, 352 * 2)))
    assert.deepEqual(mock.audio.map(a => a.seq), Array.from({ length: 40 }, (_, i) => i + 1))
    assert.deepEqual(mock.audio.map(a => a.rtp), Array.from({ length: 40 }, (_, i) => 352 + i * 352))
    // The first sync packet (0x90) comes before the sound and maps its first sample.
    const sync = mock.syncs[0]!
    assert.equal(sync.first, true)
    assert.equal(sync.type, 0xd4)
    assert.equal((sync.rtpNow - sync.playhead) >>> 0, 6615)
    // A sample sounds when a picture captured at the same moment shows: capture + 150 ms.
    const capturedFirst = written[0]! - (352 * 1000) / 44100
    const plays = mock.audioPlayMs(mock.audio[0]!.rtp)!
    assert.ok(Math.abs(plays - (capturedFirst + 150)) < 15, `sound plays ${plays - capturedFirst} ms after capture`)
    // A/V: a picture and the last sample of a sound block captured at the same moment are due at
    // the same time on the receiver. The moment is that of block 42 on the time line that began with block 2:
    // the clock would add how long the packets took to arrive, and on Windows Date.now() moves in steps of 16 ms.
    const at = written[0]! + (40 * 352 * 1000) / 44100
    await until(() => nowMs() >= at, 'the moment')
    session.write({ ...meta('video', false), captureMs: at }, picture(false, 300))
    session.writeAudio(tone(352, 352 * 42), { frameIndex: 352 * 42, frames: 352, silent: false })
    await until(() => mock.pictures.length === 2 && mock.audio.length === 41, 'picture and sound of one moment')
    const shows = timestampToMs(mock.pictures[1]!.timestamp)
    const sounds = mock.audioPlayMs(mock.audio[40]!.rtp + 352)!
    assert.ok(Math.abs(shows - sounds) < 15, `picture due ${shows - at} ms, sound ${sounds - at} ms after capture`)
    // Retransmission: the receiver asks for packets 3..5 and gets the same datagrams back.
    mock.requestResend(3, 3)
    await until(() => mock.resent.length === 3, 'retransmissions')
    assert.deepEqual(mock.resent.map(p => p.readUInt16BE(2)), [3, 4, 5])
    await until(() => mock.syncs.length >= 2, 'periodic sync', 2500)
    assert.equal(mock.syncs[1]!.first, false)
    await session.close()
    wire.close()
  })
})

test('sound, CoreUtils receiver: ChaCha20-Poly1305 with the descriptor key, PTP sync packets on the time line', async () => {
  await withMock({ secret: randomBytes(64), ptp: true }, async mock => {
    const { session, wire } = await openOn(mock, { audio: true })
    const desc = mock.audioSetup!
    assert.ok(Buffer.isBuffer(desc.shk) && (desc.shk as Buffer).length === 32)
    stream(session, 1)
    await until(() => mock.pictures.length === 1, 'picture')
    await feedTone(session, 10)
    await until(() => mock.audio.length === 10, 'sound packets')
    assert.deepEqual(mock.errors, [])
    assert.ok(Buffer.concat(mock.audio.map(a => a.pcm)).equals(tone(3520, 0)))
    const sync = mock.syncs[0]!
    assert.equal(sync.type, 0xd7)
    assert.equal(sync.timeline, mock.clockId)
    // Nanoseconds on the receiver's time line, close to its "now" (ms + 1e6 offset in the mock).
    const remoteNowMs = performance.now() + 1_000_000
    const syncMs = Number(sync.networkTime) / 1e6
    assert.ok(Math.abs(syncMs - remoteNowMs) < 1000, `sync at ${syncMs}, receiver now ${remoteNowMs}`)
    await session.close()
    wire.close()
  })
})

test('sound: not asked for, or a receiver that takes no ALAC on screen, gives a picture-only session', async () => {
  await withMock({ fairPlay: true, screenFormats: 0x1000000 }, async mock => {
    const aac = await openOn(mock, { audio: true })
    assert.equal(aac.session.audio, false, 'AAC-ELD only')
    await aac.session.close()
    aac.wire.close()
  })
  await withMock({ fairPlay: true, screenFormats: 0x1040000 }, async mock => {
    const alac = await openOn(mock, { audio: true })
    assert.equal(alac.session.audio, true, 'ALAC offered')
    await alac.session.close()
    alac.wire.close()
  })
  await withMock({ fairPlay: true }, async mock => {
    const { session, wire } = await openOn(mock, { audio: false })
    assert.equal(session.audio, false)
    stream(session, 1)
    await feedTone(session, 3)
    await until(() => mock.pictures.length === 1, 'picture')
    await new Promise(r => setTimeout(r, 50))
    assert.equal(mock.audio.length, 0)
    await session.close()
    wire.close()
  })
})
