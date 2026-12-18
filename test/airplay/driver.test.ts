/** The AirPlay driver against mock receivers: discovery, authentication, playback, events, audio. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { createServer as createTcpServer } from 'node:net'
import { makeAirplayDriver, AIRPLAY_TYPE, RAOP_TYPE } from '../../src/main/receivers/airplay/index.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import type { LoadRequest, MdnsService, PcmSink, ReceiverConnection, ReceiverDriver, StoredCredential } from '../../src/main/core/types.ts'
import type { RaopClient, RaopSession, RaopTarget } from '../../src/main/core/wiring.ts'
import { FarscreenError, errorCode } from '../../src/shared/model.ts'
import type { PlaybackStatus, Receiver } from '../../src/shared/model.ts'
import { profileOf } from '../../src/main/receivers/airplay/profile.ts'
import { canStream, planFor } from '../../src/main/receivers/raop/plan.ts'
import { MockReceiver } from './mock.ts'
import type { MockOptions } from './mock.ts'

interface FakeRaop extends RaopClient {
  opened: Array<{ target: RaopTarget; options: { volume: number; clientName: string } }>
  written: number
  volumes: number[]
  closeSession?: (reason: string) => void
}

function fakeRaop(): FakeRaop {
  const raop: FakeRaop = {
    opened: [],
    written: 0,
    volumes: [],
    canStream: txt => (txt.pw === 'true' ? { ok: false, reason: 'needs a password', needs: 'password' }
      : /^AppleTV/.test(txt.am ?? txt.model ?? '') ? { ok: false, reason: 'AirPlay 2 audio needs pairing.', needs: 'pairing' }
        : { ok: true }),
    async open(target, options) {
      raop.opened.push({ target, options })
      let onClosed: (reason: string, info?: { byReceiver: boolean }) => void = () => undefined
      const sink: PcmSink = {
        write: block => { raop.written += block.length },
        flush: () => undefined,
        close: async () => undefined,
      }
      const session: RaopSession = {
        sink,
        setVolume: async v => { raop.volumes.push(v) },
        onClosed: l => { onClosed = l },
        close: async () => undefined,
      }
      raop.closeSession = r => onClosed(r, { byReceiver: true })
      return session
    },
  }
  return raop
}

function setup(raop: RaopClient = fakeRaop(), probePort?: number, loadMs = 8000): { driver: ReceiverDriver; values: Map<string, unknown> } {
  const values = new Map<string, unknown>()
  const store = {
    getValue: <T>(k: string, fallback: T): T => (values.has(k) ? (values.get(k) as T) : fallback),
    setValue: (k: string, v: unknown) => values.set(k, v),
  }
  const deps = { log: nullLogger, store, app: { deviceName: () => 'Desk PC' }, raop }
  return { driver: makeAirplayDriver(deps as never, { timings: { pollMs: 25, retryMs: 10, startPolls: 40, requestMs: 3000, loadMs }, probePort }), values }
}

const service = (type: string, name: string, port: number, txt: Record<string, string>): MdnsService => ({
  type, name, hostName: 'mock.local', addresses: ['127.0.0.1'], port, txt,
})

function receiverOf(driver: ReceiverDriver, mock: MockReceiver, name = 'Mock'): Receiver {
  const draft = driver.fromMdns!(service(AIRPLAY_TYPE, name, mock.port, mock.txt()), undefined)!
  return { ...draft, online: true, lastSeen: Date.now(), paired: false, source: 'mdns' }
}

async function withMock(options: MockOptions, run: (mock: MockReceiver) => Promise<void>): Promise<void> {
  const mock = new MockReceiver(options)
  await mock.start()
  try {
    await run(mock)
  } finally {
    await mock.close()
  }
}

const until = async (ok: () => boolean, what = 'condition'): Promise<void> => {
  for (let i = 0; i < 400 && !ok(); i++) await new Promise(r => setTimeout(r, 10))
  assert.ok(ok(), `${what} not reached`)
}

function watch(conn: ReceiverConnection): { states: PlaybackStatus[]; closed: Array<{ byReceiver: boolean }>; last(): PlaybackStatus | undefined } {
  const states: PlaybackStatus[] = []
  const closed: Array<{ byReceiver: boolean }> = []
  conn.on('playback', s => states.push(s))
  conn.on('closed', c => closed.push(c))
  return { states, closed, last: () => states[states.length - 1] }
}

const video = (url: string, extra: Partial<LoadRequest> = {}): LoadRequest => ({
  url, mime: 'video/mp4', kind: 'video', live: false, title: 'Film', seekable: true, durationSec: 100, ...extra,
})

async function rejects(p: Promise<unknown>, code: string): Promise<FarscreenError> {
  try {
    await p
  } catch (err) {
    assert.equal(errorCode(err), code, String(err))
    assert.ok(err instanceof FarscreenError)
    assert.ok(/^[A-Z]/.test(err.message) && err.message.endsWith('.'), `plain sentence: ${err.message}`)
    return err
  }
  assert.fail(`expected ${code}`)
}

// ---- discovery ------------------------------------------------------------------------------------

test('merges _airplay._tcp and _raop._tcp of one device and derives capabilities', () => {
  const { driver } = setup()
  const ap = driver.fromMdns!(service(AIRPLAY_TYPE, 'Living Room', 7000, {
    deviceid: '58:55:CA:1A:E2:88', features: '0x4A7FDFD5,0x3C155FDE', flags: '0x244', model: 'AppleTV6,2',
  }), undefined)!
  assert.equal(ap.id, 'airplay:5855CA1AE288')
  assert.equal(ap.kind, 'tv')
  assert.equal(ap.auth, 'pin')
  // Screen mirroring (feature bit 7) makes the live screen real-time.
  assert.ok(ap.capabilities.mediaVideo && ap.capabilities.liveVideo && ap.capabilities.liveLatency === 'realtime')
  assert.equal(ap.capabilities.subtitles, false)
  assert.equal(driver.idFromMdns!(RAOP_TYPE, '5855CA1AE288@Living Room'), 'airplay:5855CA1AE288')
  assert.equal(driver.idFromMdns!(AIRPLAY_TYPE, 'Living Room'), null)
  const existing = { ...ap, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  const merged = driver.fromMdns!(service(RAOP_TYPE, '5855CA1AE288@Living Room', 7000, { am: 'AppleTV6,2', ft: '0x4A7FDFD5,0x3C155FDE', sf: '0x244' }), existing)!
  assert.equal(merged.id, ap.id)
  assert.equal(merged.name, 'Living Room')
  assert.equal(merged.meta.airplayPort, '7000')
  assert.equal(merged.meta.raopPort, '7000')
  assert.ok(merged.meta.airplayTxt && merged.meta.raopTxt)
  // Real-time mirroring (sound as ALAC) first, HLS of the screen with AAC sound next; audio alone
  // goes the HLS way since AirPlay 2 RAOP is not available.
  const r = { ...merged, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  const screen = driver.liveFormats(r, { video: true, audio: true })
  assert.deepEqual(screen[0], { transport: 'airplay-mirror', videoCodec: 'h264', audioCodec: 'alac' })
  assert.deepEqual(driver.liveFormats(r, { video: true, audio: false })[0], { transport: 'airplay-mirror', videoCodec: 'h264', audioCodec: null })
  assert.deepEqual(screen[1], { transport: 'hls', segments: 'mpegts', videoCodec: 'h264', audioCodec: 'aac' })
  assert.deepEqual(driver.liveFormats(r, { video: false, audio: true }), [{ transport: 'hls', segments: 'mpegts', videoCodec: null, audioCodec: 'aac' }])

  // A speaker announced only as RAOP first, then nothing else.
  const speaker = driver.fromMdns!(service(RAOP_TYPE, '001122334455@Kitchen', 5000, { am: 'AirPort10,115', cn: '0,1', et: '0,1', sf: '0x4' }), undefined)!
  assert.equal(speaker.id, 'airplay:001122334455')
  assert.equal(speaker.name, 'Kitchen')
  assert.equal(speaker.kind, 'speaker')
  assert.equal(speaker.port, 5000)
  assert.ok(speaker.capabilities.liveAudio && !speaker.capabilities.liveVideo && speaker.capabilities.volume)
  const sr = { ...speaker, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  assert.deepEqual(driver.liveFormats(sr, { video: false, audio: true }), [{ transport: 'pcm', sampleRate: 44100, blockFrames: 352 }])
  assert.deepEqual(driver.liveFormats(sr, { video: true, audio: true }), [])
  const song = { id: 's', path: 'x', name: 'a.flac', title: 'a', kind: 'audio' as const, sizeBytes: 1, mime: 'audio/flac', subtitles: [] }
  // Speakers take files live: played here, sound sent as it plays.
  assert.equal(driver.mediaSupport(sr, song).mode, 'live')
  const clip = { ...song, name: 'b.mkv', kind: 'video' as const, mime: 'video/x-matroska' }
  assert.equal(driver.mediaSupport(sr, clip).mode, 'live')
  // Restricted and FairPlay-only devices are shown with a reason.
  const locked = driver.fromMdns!(service(AIRPLAY_TYPE, 'Locked', 7000, { deviceid: 'AA:AA:AA:AA:AA:AA', features: '0x4A7FDFD5,0x3C155FDE', acl: '1' }), undefined)!
  assert.equal(locked.auth, 'unsupported')
  assert.ok(locked.note)
  const ap2speaker = driver.fromMdns!(service(RAOP_TYPE, '0A0B0C0D0E0F@Bedroom TV', 7000, { am: 'AppleTV11,1', ft: '0x4A7FDFD5,0x3C155FDE' }), undefined)!
  assert.equal(ap2speaker.auth, 'unsupported')
})

test('AirPlay 2 devices known only from _airplay._tcp are not offered RAOP audio', () => {
  // The real RAOP planner: it reads the model as 'am', which the _airplay._tcp record calls 'model'.
  const { driver } = setup({ ...fakeRaop(), canStream })
  const atv = driver.fromMdns!(service(AIRPLAY_TYPE, 'Den', 7000, {
    deviceid: '58:55:CA:1A:E2:99', features: '0x4A7FDFD5,0x3C155FDE', flags: '0x4', model: 'AppleTV6,2',
  }), undefined)!
  const r = { ...atv, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  const audioOnly = driver.liveFormats(r, { video: false, audio: true })
  assert.ok(!audioOnly.some(f => f.transport === 'pcm'), JSON.stringify(audioOnly))
  assert.deepEqual(audioOnly, [{ transport: 'hls', segments: 'mpegts', videoCodec: null, audioCodec: 'aac' }])
  const homepod = driver.fromMdns!(service(AIRPLAY_TYPE, 'Kitchen', 7000, {
    deviceid: '58:55:CA:1A:E2:AA', features: '0x4A7FCA00,0xBC354BD0', flags: '0x4', model: 'AudioAccessory5,1',
  }), undefined)!
  assert.ok(!homepod.capabilities.liveAudio && !homepod.capabilities.mediaAudio)
  const hp = { ...homepod, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  assert.deepEqual(driver.liveFormats(hp, { video: false, audio: true }), [])
  // Third-party receivers in the same situation keep RAOP audio.
  const other = driver.fromMdns!(service(AIRPLAY_TYPE, 'Speaker', 7000, {
    deviceid: '58:55:CA:1A:E2:BB', features: '0x40000A00', flags: '0x4', model: 'Acme,1',
  }), undefined)!
  assert.ok(other.capabilities.liveAudio)
  const plan = planFor(profileOf(other.meta).raop!.txt)
  assert.ok(plan.ok && plan.plan.crypto === 'rsa', 'unchanged RAOP plan for third-party devices')
})

test('media support decisions', () => {
  const { driver } = setup()
  const tv = driver.fromMdns!(service(AIRPLAY_TYPE, 'TV', 7000, { deviceid: '01:02:03:04:05:06', features: '0x20F7', model: 'Xbmc,1' }), undefined)!
  const r = { ...tv, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  const item = (o: Record<string, unknown>) => ({ id: 'i', path: 'p', name: 'n', title: 't', sizeBytes: 1, subtitles: [], ...o }) as never
  assert.deepEqual(driver.mediaSupport(r, item({ kind: 'video', mime: 'video/mp4', videoCodec: 'h264', audioCodec: 'aac' })), { mode: 'direct', mime: 'video/mp4' })
  const converted = driver.mediaSupport(r, item({ kind: 'video', mime: 'video/x-matroska', videoCodec: 'h264' }))
  assert.equal(converted.mode, 'convert')
  // AirPlay players read files with byte ranges.
  assert.equal(converted.mode === 'convert' && converted.target.needsRanges, true)
  assert.equal(driver.mediaSupport(r, item({ kind: 'video', mime: 'video/mp4', videoCodec: 'vp9' })).mode, 'convert')
  assert.equal(driver.mediaSupport(r, item({ kind: 'audio', mime: 'audio/mpeg', audioCodec: 'mp3' })).mode, 'direct')
  assert.equal(driver.mediaSupport(r, item({ kind: 'image', mime: 'image/jpeg' })).mode, 'direct')
  assert.equal(driver.mediaSupport(r, item({ kind: 'image', mime: 'image/webp' })).mode, 'unsupported')
})

// ---- legacy ---------------------------------------------------------------------------------------

test('legacy receiver: play, start offset, pause, seek, events, stopped on the device, ended, stop, close', async () => {
  await withMock({ variant: 'legacy', fail500: 2 }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    assert.equal(r.auth, 'none')
    const conn = await driver.connect(r, null)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4', { startSec: 30 }))
    assert.equal(mock.plays.length, 1)
    assert.equal(mock.plays[0]!['Content-Location'], 'http://10.0.0.5:4747/media/t/film.mp4')
    assert.equal(mock.plays[0]!['Start-Position'], 0)
    assert.equal(mock.plays[0]!.userAgent, 'MediaControl/1.0')
    assert.equal(mock.log.filter(l => l === 'POST /play').length, 3, 'two 500 answers were retried')
    assert.ok(mock.log.includes('POST /reverse'))
    await until(() => mock.log.includes('POST /scrub?position=30.000000'), 'seek to the start offset')
    await until(() => w.last()?.state === 'playing', 'playing')
    assert.ok(w.states.some(s => s.state === 'loading'))
    await conn.pause()
    assert.ok(mock.log.includes('POST /rate?value=0.000000'))
    await until(() => w.last()?.state === 'paused', 'paused')
    await conn.play()
    await conn.seek(50)
    assert.ok(mock.log.includes('POST /scrub?position=50.000000'))
    // Stopped with the TV's remote halfway: idle (not ended), the connection stays.
    mock.endPlayback(false)
    await until(() => w.last()?.state === 'idle', 'idle after stop on the device')
    assert.equal(w.closed.length, 0)
    // Next item plays to its end.
    await conn.load(video('http://10.0.0.5:4747/media/t/two.mp4'))
    await until(() => w.last()?.state === 'playing', 'second item playing')
    mock.endPlayback(true)
    await until(() => w.last()?.state === 'ended', 'ended')
    await conn.load(video('http://10.0.0.5:4747/media/t/three.mp4'))
    await conn.stop()
    assert.ok(mock.log.includes('POST /stop'))
    assert.equal(w.last()?.state, 'idle')
    await conn.setVolume(0.25)
    assert.equal(mock.volume, 0.25)
    await conn.close()
    await conn.close()
    assert.deepEqual(w.closed, [{ byReceiver: false, reason: 'closed' }] as never)
    await until(() => mock.openConnections === 0, 'sockets closed')
  })
})

test('legacy receiver: live HLS has no duration and is judged by readiness', async () => {
  await withMock({ variant: 'legacy' }, async mock => {
    const { driver } = setup()
    const conn = await driver.connect(receiverOf(driver, mock), null)
    const w = watch(conn)
    await conn.load({ url: 'http://10.0.0.5:4747/live/x/index.m3u8', mime: 'application/vnd.apple.mpegurl', kind: 'video', live: true, title: 'Screen', seekable: false })
    await until(() => w.last()?.state === 'playing', 'playing')
    assert.equal(w.last()?.durationSec, null)
    await rejects(conn.seek(10), 'unsupported')
    await conn.close()
  })
})

test('legacy receiver with a password (HTTP Digest)', async () => {
  await withMock({ variant: 'legacy', password: 'hunter2' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    assert.equal(r.auth, 'password')
    await rejects(driver.connect(r, null), 'auth-required')
    await rejects(driver.connect(r, { password: 'wrong' }), 'auth-failed')
    const conn = await driver.connect(r, { password: 'hunter2' })
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4'))
    assert.equal(mock.plays.length, 1)
    await conn.close()
  })
})

test('legacy device verification: PIN pairing, wrong code, then verified sessions', async () => {
  await withMock({ variant: 'legacy', legacyPin: '2271' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    assert.equal(r.auth, 'pin')
    await rejects(driver.connect(r, null), 'auth-required')
    const bad = await driver.beginPairing!(r)
    assert.equal(mock.pinShown, 1)
    await rejects(bad.submit('1111'), 'auth-failed')
    const flow = await driver.beginPairing!(r)
    const credential = await flow.submit('2271')
    assert.equal(credential.pairing?.kind, 'legacy')
    assert.match(credential.pairing!.clientId!, /^[0-9A-F]{16}$/)
    const conn = await driver.connect(r, credential)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4'))
    await until(() => w.last()?.state === 'playing', 'playing')
    await conn.close()
    // Pairing with another computer invalidates ours.
    mock.legacyPaired = Buffer.alloc(32)
    await rejects(driver.connect(r, credential), 'auth-failed')
  })
})

test('legacy photos are fetched from our server and sent with PUT /photo', async () => {
  const jpeg = Buffer.concat([Buffer.from([0xff, 0xd8, 0xff]), Buffer.alloc(5000, 7)])
  const http = createServer((_req, res) => res.end(jpeg))
  await new Promise<void>(r => http.listen(0, '127.0.0.1', r))
  try {
    await withMock({ variant: 'legacy' }, async mock => {
      const { driver } = setup()
      const conn = await driver.connect(receiverOf(driver, mock), null)
      const w = watch(conn)
      await conn.load({ url: `http://127.0.0.1:${(http.address() as AddressInfo).port}/p/a.jpg`, mime: 'image/jpeg', kind: 'image', live: false, title: 'A', seekable: false })
      assert.deepEqual(mock.photos[0], jpeg)
      assert.equal(w.last()?.state, 'playing')
      await rejects(conn.load({ url: 'http://127.0.0.1:1/x.jpg', mime: 'image/jpeg', kind: 'image', live: false, title: 'B', seekable: false }), 'rejected')
      await conn.close()
    })
  } finally {
    await new Promise(r => http.close(r))
  }
})

test('a receiver that vanishes during playback is reported as lost, not as closed by the receiver', async () => {
  await withMock({ variant: 'legacy' }, async mock => {
    const { driver } = setup()
    const conn = await driver.connect(receiverOf(driver, mock), null)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4'))
    await until(() => w.last()?.state === 'playing', 'playing')
    mock.dropAll()
    await until(() => w.closed.length === 1, 'closed')
    // A dropped connection is a network loss: the session may reconnect.
    assert.equal(w.closed[0]!.byReceiver, false)
    await rejects(conn.load(video('http://x/y.mp4')), 'closed')
  })
})

// ---- AirPlay 2 ------------------------------------------------------------------------------------

test('AirPlay 2 Apple TV: PIN pairing, pair-verify, encrypted session, /play, polling, pause, close', async () => {
  await withMock({ variant: 'atv', pin: '4821' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    assert.equal(r.auth, 'pin')
    await rejects(driver.connect(r, null), 'auth-required')
    const wrong = await driver.beginPairing!(r)
    assert.equal(mock.pinShown, 1)
    await rejects(wrong.submit('0000'), 'auth-failed')
    const flow = await driver.beginPairing!(r)
    const credential = await flow.submit('4821')
    assert.equal(credential.pairing?.kind, 'hap')
    assert.equal(mock.paired.size, 1)

    const conn = await driver.connect(r, credential)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4', { startSec: 12 }))
    const play = mock.plays[0]!
    assert.equal(play['Content-Location'], 'http://10.0.0.5:4747/media/t/film.mp4')
    assert.equal(play['Start-Position-Seconds'], 12)
    assert.equal(play.mediaType, 'file')
    assert.equal(play.protocol, 'HTTP/1.1')
    assert.ok(mock.setups[0]!.timingPort && mock.setups[0]!.deviceID)
    assert.ok(mock.log.some(l => l.startsWith('RECORD rtsp://')))
    assert.ok(mock.log.includes('POST /rate?value=1.000000'))
    assert.ok(mock.log.includes('PUT /setProperty?actionAtItemEnd'))
    await until(() => w.last()?.state === 'playing', 'playing')
    // The event channel answered the receiver's updateInfo.
    await until(() => mock.log.some(l => l.startsWith('event-reply RTSP/1.0 200')), 'event reply')
    await conn.pause()
    await until(() => w.last()?.state === 'paused', 'paused')
    await until(() => mock.log.includes('POST /feedback'), 'feedback keep-alive')
    // stop() ends the AirPlay session; the next load builds a new verified one.
    await conn.stop()
    await conn.load(video('http://10.0.0.5:4747/media/t/two.mp4'))
    assert.equal(mock.plays.length, 2)
    await conn.close()
    await until(() => mock.openConnections === 0, 'sockets closed')

    // Credentials the receiver no longer knows are rejected and must be renewed.
    mock.paired.clear()
    await rejects(driver.connect(r, credential), 'auth-failed')
    // A forged accessory key is caught by the signature check.
    const forged: StoredCredential = { pairing: { ...credential.pairing!, accessoryLtpk: '11'.repeat(32) } }
    await rejects(driver.connect(r, forged), 'auth-failed')
  })
})

test('AirPlay 2 transient pairing needs no code; a refusal (470) asks for a code', async () => {
  await withMock({ variant: 'atv', transient: true, pin: '1234' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    const conn = await driver.connect(r, null)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4'))
    await until(() => w.last()?.state === 'playing', 'playing')
    assert.equal(mock.paired.size, 0)
    await conn.close()
  })
  await withMock({ variant: 'atv', transient: false, pin: '1234' }, async mock => {
    const { driver } = setup()
    // Advertised as transient-capable, but the device insists on PIN pairing.
    const draft = driver.fromMdns!(service(AIRPLAY_TYPE, 'TV', mock.port, { ...mock.txt(), flags: '0x4' }), undefined)!
    const r = { ...draft, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
    assert.equal(r.auth, 'pin')
    await rejects(driver.connect(r, null), 'auth-required')
    const credential = await (await driver.beginPairing!(r)).submit('1234')
    const conn = await driver.connect(r, credential)
    await conn.close()
  })
})

test('AirPlay 2 with a password: SRP pairing with the password', async () => {
  await withMock({ variant: 'atv', password: 'pw123' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    assert.equal(r.auth, 'password')
    await rejects(driver.connect(r, null), 'auth-required')
    await rejects(driver.connect(r, { password: 'nope' }), 'auth-failed')
    const conn = await driver.connect(r, { password: 'pw123' })
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4'))
    assert.equal(mock.plays.length, 1)
    await conn.close()
  })
})

test('AirPlay 2 TV without /play: play-queue commands, HLS as streaming, events, end of item', async () => {
  await withMock({ variant: 'tv', pin: '5555' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    const credential = await (await driver.beginPairing!(r)).submit('5555')
    const conn = await driver.connect(r, credential)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/film.mp4'))
    const stream = mock.setups.find(s => Array.isArray(s.streams))!
    assert.match(String((stream.streams as Array<Record<string, unknown>>)[0]!.channelID), /^AA:BB:CC:00:11:22-RCS-2$/)
    const insert = mock.commands.find(c => c.type === 'insertPlayQueueItem')!
    const item = insert.item as Record<string, unknown>
    assert.equal(item['Content-Location'], 'http://10.0.0.5:4747/media/t/film.mp4')
    assert.equal(item.mediaType, 'file')
    assert.deepEqual(mock.commands.map(c => c.type), ['insertPlayQueueItem', 'setProperty', 'setRate'])
    await until(() => w.last()?.state === 'playing', 'playing from the event channel')
    await conn.pause()
    await until(() => w.last()?.state === 'paused', 'paused')
    mock.endPlayback(true)
    await until(() => w.last()?.state === 'ended', 'ended')
    // The receiver saying so ends an item even when its length was never known.
    await conn.load(video('http://10.0.0.5:4747/media/t/clip.mp4', { durationSec: undefined }))
    await until(() => w.last()?.state === 'playing', 'clip playing')
    mock.endPlayback(true)
    await until(() => w.last()?.state === 'ended', 'clip ended without a duration')

    await conn.load({ url: 'http://10.0.0.5:4747/live/s/index.m3u8', mime: 'application/vnd.apple.mpegurl', kind: 'video', live: true, title: 'Screen', seekable: false })
    const hls = mock.commands.filter(c => c.type === 'insertPlayQueueItem').at(-1)!.item as Record<string, unknown>
    assert.equal(hls.mediaType, 'streaming')
    assert.equal(hls['Start-Position'], undefined)
    assert.ok(hls.timeToPausePlayback)
    await until(() => w.last()?.state === 'playing', 'live playing')
    await conn.close()
  })
})

// ---- audio-only endpoints -----------------------------------------------------------------------

test('audio-only AirPlay speaker: live PCM through the RAOP client, volume, receiver-side end', async () => {
  const raop = fakeRaop()
  const { driver } = setup(raop)
  const draft = driver.fromMdns!(service(RAOP_TYPE, '001122334455@Kitchen', 5000, { am: 'AirPort10,115', cn: '0,1', sf: '0x4' }), undefined)!
  const r = { ...draft, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  const conn = await driver.connect(r, null)
  const w = watch(conn)
  await rejects(conn.load(video('http://x/y.mp4')), 'unsupported')
  const sink = await conn.openPcm!({ sampleRate: 44100, blockFrames: 352 })
  assert.deepEqual(raop.opened[0]!.target, { host: '127.0.0.1', port: 5000, name: 'Kitchen', txt: { am: 'AirPort10,115', cn: '0,1', sf: '0x4' }, password: undefined })
  assert.equal(raop.opened[0]!.options.clientName, 'Desk PC')
  sink.write(Buffer.alloc(1408), { frames: 352 } as never)
  assert.equal(raop.written, 1408)
  await conn.setVolume(0.3)
  await conn.setMuted(true)
  assert.deepEqual(raop.volumes, [0.3, 0])
  raop.closeSession!('the speaker was switched off')
  assert.equal(w.closed[0]?.byReceiver, true)

  // Password-protected speakers ask for it before anything is opened.
  const locked = driver.fromMdns!(service(RAOP_TYPE, '0099AABBCCDD@Den', 5000, { am: 'AirPort10,115', pw: 'true' }), undefined)!
  const lr = { ...locked, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  assert.equal(lr.auth, 'password')
  await rejects(driver.connect(lr, null), 'auth-required')
  const c2 = await driver.connect(lr, { password: 'x' })
  await c2.openPcm!({ sampleRate: 44100, blockFrames: 352 })
  assert.equal(raop.opened[1]!.target.password, 'x')
  await c2.close()
})

// ---- robustness --------------------------------------------------------------------------------------

test('unreachable, silent and garbage-speaking receivers fail cleanly', async () => {
  const { driver } = setup()
  const base = driver.fromMdns!(service(AIRPLAY_TYPE, 'Ghost', 1, { deviceid: '0A:0A:0A:0A:0A:0A', features: '0x20F7' }), undefined)!
  const ghost = { ...base, online: true, lastSeen: 0, paired: false, source: 'mdns' as const }
  await rejects(driver.connect(ghost, null), 'unreachable')

  for (const behaviour of ['garbage', 'huge-header', 'silent', 'huge-body']) {
    const server = createTcpServer(socket => {
      socket.on('error', () => undefined)
      socket.on('data', () => {
        if (behaviour === 'garbage') socket.write('\x00\x01\x02 not http at all\r\n\r\n')
        if (behaviour === 'huge-header') socket.write('HTTP/1.1 200 OK\r\nX: ' + 'a'.repeat(70_000))
        if (behaviour === 'huge-body') socket.write('HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n')
      })
    })
    await new Promise<void>(r => server.listen(0, '127.0.0.1', r))
    const r = { ...ghost, port: (server.address() as AddressInfo).port }
    const { driver: fast } = setup()
    const started = Date.now()
    const err = await driver.connect(r, null).then(() => null, (e: unknown) => e)
    assert.ok(err instanceof FarscreenError, `${behaviour}: ${String(err)}`)
    assert.ok(['closed', 'unreachable'].includes(err.code), `${behaviour}: ${err.code}`)
    assert.ok(Date.now() - started < 9000)
    void fast
    await new Promise(r2 => server.close(r2))
  }
})

test('probe by address reads /info of an AirPlay 2 receiver and /server-info of a legacy one', async () => {
  await withMock({ variant: 'atv', pin: '1' }, async mock => {
    const { driver } = setup(undefined, mock.port)
    const [found] = await driver.probe!('127.0.0.1', new AbortController().signal)
    assert.ok(found)
    assert.equal(found.id, 'airplay:AABBCC001122')
    assert.equal(found.name, 'Mock TV')
    assert.equal(found.auth, 'pin')
    assert.ok(found.capabilities.mediaVideo)
    // The probed draft connects like a discovered one.
    await rejects(driver.connect({ ...found, online: true, lastSeen: 0, paired: false, source: 'manual' }, null), 'auth-required')
  })
  await withMock({ variant: 'legacy' }, async mock => {
    const { driver } = setup(undefined, mock.port)
    const [found] = await driver.probe!('127.0.0.1', new AbortController().signal)
    assert.equal(found?.auth, 'none')
    assert.equal(found?.kind, 'computer')
  })
  const { driver } = setup(undefined, 1)
  assert.deepEqual(await driver.probe!('127.0.0.1', new AbortController().signal), [])
})

test('receivers that want a fresh code every time do not accept old pairings', async () => {
  await withMock({ variant: 'atv', pin: '2468' }, async mock => {
    const { driver } = setup()
    const draft = driver.fromMdns!(service(AIRPLAY_TYPE, 'TV', mock.port, { ...mock.txt(), flags: '0x8' }), undefined)!
    const r = { ...draft, online: true, lastSeen: 0, paired: true, source: 'mdns' as const }
    const fresh = await (await driver.beginPairing!(r)).submit('2468')
    const conn = await driver.connect(r, fresh)
    await conn.close()
    const old: StoredCredential = { pairing: { ...fresh.pairing!, issued: '1' } }
    await rejects(driver.connect(r, old), 'auth-required')
    // A cancelled flow releases its connection.
    const flow = await driver.beginPairing!(r)
    flow.cancel()
    await until(() => mock.openConnections === 0, 'pairing connection closed')
    await rejects(flow.submit('2468'), 'rejected')
  })
})

test('a pairing revoked between two items ends the connection so the session can ask again', async () => {
  await withMock({ variant: 'atv', pin: '9999' }, async mock => {
    const { driver } = setup()
    const r = receiverOf(driver, mock)
    const credential = await (await driver.beginPairing!(r)).submit('9999')
    const conn = await driver.connect(r, credential)
    const w = watch(conn)
    await conn.load(video('http://10.0.0.5:4747/media/t/a.mp4'))
    await conn.stop()
    mock.paired.clear()
    await rejects(conn.load(video('http://10.0.0.5:4747/media/t/b.mp4')), 'closed')
    assert.deepEqual(w.closed.map(c => c.byReceiver), [false])
    await rejects(driver.connect(r, credential), 'auth-failed')
  })
})

test('legacy: stop() while /play is unanswered stops the item the receiver then starts', async () => {
  await withMock({ variant: 'legacy', playDelayMs: 300 }, async mock => {
    const { driver } = setup()
    const conn = await driver.connect(receiverOf(driver, mock), null)
    const w = watch(conn)
    const loading = conn.load(video('http://10.0.0.5:4747/media/t/a.mp4')).then(() => 'ok', err => errorCode(err))
    await until(() => mock.plays.length === 1, '/play received')
    await conn.stop()
    assert.equal(await loading, 'cancelled')
    await until(() => mock.log.includes('POST /stop'), 'POST /stop after the late /play answer')
    assert.equal(mock.phase, 'idle')
    assert.equal(w.last()!.state, 'idle')
    await conn.close()
  })
})

test('legacy: the load deadline passing while /play is unanswered stops the item too', async () => {
  await withMock({ variant: 'legacy', playDelayMs: 500 }, async mock => {
    const { driver } = setup(undefined, undefined, 250)
    const conn = await driver.connect(receiverOf(driver, mock), null)
    await rejects(conn.load(video('http://10.0.0.5:4747/media/t/a.mp4')), 'unreachable')
    await until(() => mock.log.includes('POST /stop'), 'POST /stop after the late /play answer')
    assert.equal(mock.phase, 'idle')
    await conn.close()
  })
})

test('legacy: a newer load is not stopped by the late answer to the one it replaced', async () => {
  await withMock({ variant: 'legacy', playDelayMs: 200 }, async mock => {
    const { driver } = setup()
    const conn = await driver.connect(receiverOf(driver, mock), null)
    const w = watch(conn)
    const first = conn.load(video('http://10.0.0.5:4747/media/t/a.mp4')).catch(() => undefined)
    await until(() => mock.plays.length === 1, 'first /play received')
    await conn.load(video('http://10.0.0.5:4747/media/t/b.mp4'))
    await first
    await until(() => w.last()?.state === 'playing', 'second item playing')
    assert.ok(!mock.log.includes('POST /stop'))
    await conn.close()
  })
})

test('load() gives up within its deadline and nothing of it lingers', async () => {
  await withMock({ variant: 'legacy', hangPlay: true }, async mock => {
    const { driver } = setup(undefined, undefined, 300)
    const conn = await driver.connect(receiverOf(driver, mock), null)
    const started = Date.now()
    await rejects(conn.load(video('http://10.0.0.5:4747/media/t/a.mp4')), 'unreachable')
    assert.ok(Date.now() - started < 2000)
    await conn.close()
  })
})
