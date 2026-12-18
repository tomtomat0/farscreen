import { test } from 'node:test'
import assert from 'node:assert/strict'
import type { LoadRequest } from '../../src/main/core/types.ts'
import { BrowserDriver, browserReceiverId, guessKind } from '../../src/main/receivers/browser/index.ts'
import type { BrowserDriverLimits, BrowserDriverTimings } from '../../src/main/receivers/browser/index.ts'
import { PROBES, browserMediaSupport } from '../../src/main/receivers/browser/formats.ts'
import type { MediaItem, PlaybackStatus } from '../../src/shared/model.ts'
import { BYE_DUPLICATE } from '../../src/web/receiver/bye.ts'
import { CAPS, FakeClient, FakeHub, FakeRegistry, Page, createRig, receiverHello, sleep, until } from './helpers.ts'
import type { Rig } from './helpers.ts'

const DEVICE = 'device-0123456789abcdef'
const ID = browserReceiverId(DEVICE)

interface DriverRig {
  rig: Rig
  hub: FakeHub
  registry: FakeRegistry
  driver: BrowserDriver
  open(address?: string, deviceId?: string): FakeClient
}

async function withDriver(
  run: (r: DriverRig) => Promise<void>,
  timings: Partial<BrowserDriverTimings> = {},
  limits: Partial<BrowserDriverLimits> = {},
): Promise<void> {
  const rig = await createRig()
  const hub = new FakeHub()
  const registry = new FakeRegistry()
  const driver = new BrowserDriver(
    { ...rig.deps, http: rig.http, hub, registry: () => registry },
    { graceMs: 300, challengeMs: 100, resumeMs: 100, ...timings },
    limits,
  )
  const open = (address?: string, deviceId = DEVICE): FakeClient => {
    const c = new FakeClient(address)
    hub.receiver(receiverHello(deviceId), c)
    return c
  }
  try {
    await run({ rig, hub, registry, driver, open })
  } finally {
    driver.dispose()
    driver.dispose()
    await rig.stop()
  }
}

const request = (over: Partial<LoadRequest> = {}): LoadRequest => ({
  url: 'http://127.0.0.1:1/x.mp4', mime: 'video/mp4', kind: 'video', live: false, title: 'Trip', seekable: true, durationSec: 100, ...over,
})

test('a page becomes a receiver, can be renamed and goes offline after the grace period', () =>
  withDriver(async ({ registry, driver, open }) => {
    const page = open()
    const r = registry.get(ID)!
    assert.equal(r.name, 'Kitchen')
    assert.equal(r.capabilities.liveVideo, true)
    assert.equal(r.capabilities.subtitles, r.capabilities.mediaVideo, 'pages that play video show <track> subtitles')
    assert.equal(page.last('welcome')?.receiverId, ID)
    assert.ok(page.last('idle'))
    assert.deepEqual(driver.liveFormats(r, { video: true, audio: true }), [{ transport: 'webrtc' }])
    assert.deepEqual(driver.liveFormats({ ...r, meta: {} }, { video: true, audio: true }), [])
    page.say({ t: 'rename', name: 'Den' })
    assert.equal(registry.get(ID)!.name, 'Den')
    page.drop()
    assert.equal(registry.get(ID)!.online, true)
    await until(() => !registry.get(ID)!.online)
    await assert.rejects(driver.connect(r), { code: 'unreachable' })
  }))

test('a live page cannot be displaced, a dead one can', () =>
  withDriver(async ({ registry, driver, open }) => {
    const page = open()
    const connection = await driver.connect(registry.get(ID)!)
    let closed = 0
    connection.on('closed', () => closed++)

    const intruder = open('192.168.1.66')
    const second = open('192.168.1.67')
    assert.equal(second.last('bye')?.reason, BYE_DUPLICATE)
    await until(() => !intruder.open)
    assert.equal(intruder.last('bye')?.reason, BYE_DUPLICATE)
    assert.equal(intruder.last('welcome'), undefined)
    assert.ok(page.open)
    intruder.say({ t: 'rename', name: 'Stolen' })
    assert.equal(registry.get(ID)!.name, 'Kitchen')

    page.answerPings = false
    const back = open()
    await until(() => back.last('welcome') !== undefined)
    assert.equal(page.open, false)
    assert.equal(closed, 0, 'the session survives')

    // The old socket closing during the challenge lets the new page in at once.
    back.answerPings = false
    const third = open()
    back.drop()
    await sleep(0)
    assert.ok(third.last('welcome'))
    assert.equal(closed, 0)
  }))

test('files: load, events, transport control, errors, stop, volume', () =>
  withDriver(async ({ rig, registry, driver, open }) => {
    const page = open()
    page.say({ t: 'volume', level: 0.4, muted: true })
    const c = await driver.connect(registry.get(ID)!)
    const events: PlaybackStatus[] = []
    const volumes: unknown[] = []
    c.on('playback', s => events.push(s))
    c.on('volume', (level, muted) => volumes.push([level, muted]))
    await until(() => volumes.length === 1)
    assert.deepEqual(volumes, [[0.4, true]])
    await assert.rejects(c.play(), { code: 'invalid' })

    const own = rig.http.publishBuffer('x', { mime: 'video/mp4', name: 'a.mp4' })
    const sub = rig.http.publishBuffer('WEBVTT', { mime: 'text/vtt', name: 'a.vtt' })
    const loading = c.load(request({ url: own.urlFor(null), startSec: 5, subtitles: [{ url: sub.urlFor(null), label: 'English' }], activeSubtitle: 0 }))
    const msg = page.last('media.load')!
    assert.equal(msg.url, own.path, 'own URLs are sent as paths')
    assert.deepEqual(msg.subtitles, [{ url: sub.path, label: 'English' }])
    assert.equal(msg.startSec, 5)
    const s = msg.sessionId
    let done = false
    void loading.then(() => (done = true))
    page.say({ t: 'media.state', sessionId: s, state: 'loading', positionSec: 0, durationSec: null })
    await sleep(10)
    assert.equal(done, false)
    page.say({ t: 'media.state', sessionId: 'other', state: 'playing', positionSec: 0, durationSec: null })
    page.say({ t: 'media.state', sessionId: s, state: 'playing', positionSec: 5, durationSec: null })
    await loading
    assert.equal(events.length, 2)
    assert.equal(events[1]!.durationSec, 100)

    await c.pause()
    await c.seek(50)
    await c.setSubtitle!(null)
    await assert.rejects(c.setSubtitle!(4), { code: 'invalid' })
    await c.setVolume(3)
    assert.deepEqual(page.sent.slice(-4).map(m => m.t), ['media.pause', 'media.seek', 'media.subtitle', 'volume'])
    assert.deepEqual(page.last('volume'), { t: 'volume', level: 1, muted: true })

    const superseded = c.load(request())
    const failing = c.load(request())
    await assert.rejects(superseded, { code: 'cancelled' })
    page.say({ t: 'media.state', sessionId: page.last('media.load')!.sessionId, state: 'error', positionSec: 0, durationSec: null, error: 'No decoder.' })
    await assert.rejects(failing, { code: 'rejected', message: 'No decoder.' })

    const pending = c.load(request({ seekable: false, startSec: 9 }))
    assert.equal(page.last('media.load')!.startSec, 0)
    page.say({ t: 'media.state', sessionId: page.last('media.load')!.sessionId, state: 'playing', positionSec: 0, durationSec: null })
    await pending
    await assert.rejects(c.seek(3), { code: 'unsupported' })
    await c.stop()
    assert.ok(page.last('media.stop'))
    let info: unknown
    c.on('closed', i => (info = i))
    await c.close()
    await c.close()
    assert.equal((info as { byReceiver: boolean }).byReceiver, false)
    assert.equal(page.sent.at(-1)!.t, 'idle')
    await assert.rejects(c.load(request()), { code: 'closed' })
  }))

test('files: a reloaded page continues where it was; a surviving one is left alone', () =>
  withDriver(async ({ registry, driver, open }) => {
    let page = open()
    const c = await driver.connect(registry.get(ID)!)
    const events: PlaybackStatus[] = []
    c.on('playback', s => events.push(s))
    const loading = c.load(request())
    const id = page.last('media.load')!.sessionId
    page.say({ t: 'media.state', sessionId: id, state: 'playing', positionSec: 30, durationSec: 100 })
    await loading
    page.drop()
    assert.equal(events.at(-1)!.state, 'buffering')

    page = open()
    page.say({ t: 'media.state', sessionId: id, state: 'playing', positionSec: 31, durationSec: 100 })
    await sleep(400)
    assert.equal(page.last('media.load'), undefined, 'the page kept playing')

    page.drop()
    await c.pause() // while the page is away
    page = open()
    await until(() => page.last('media.load') !== undefined)
    const again = page.last('media.load')!
    assert.ok(again.startSec >= 31 && again.startSec < 34, String(again.startSec))
    assert.equal(again.autoplay, false)
  }, { graceMs: 5000 }))

test('live: signaling, stale channels, reload, leave', () =>
  withDriver(async ({ registry, driver, open }) => {
    let page = open()
    const c = await driver.connect(registry.get(ID)!)
    const one = await c.openRtc!({ sessionId: 'same', audio: true, video: true })
    const idOne = page.last('rtc.start')!.sessionId
    one.send({ type: 'offer', sdp: 'a' })
    assert.deepEqual(page.last('rtc.signal'), { t: 'rtc.signal', sessionId: idOne, signal: { type: 'offer', sdp: 'a' } })

    const two = await c.openRtc!({ sessionId: 'same', audio: true, video: true })
    const idTwo = page.last('rtc.start')!.sessionId
    assert.notEqual(idOne, idTwo)
    one.close()
    one.send({ type: 'offer', sdp: 'late' })
    assert.equal(page.last('rtc.stop'), undefined, 'closing the old channel does not stop the new one')
    const signals: unknown[] = []
    const states: string[] = []
    two.on('signal', x => signals.push(x))
    two.on('state', x => states.push(x))
    page.say({ t: 'rtc.signal', sessionId: idOne, signal: { type: 'answer', sdp: 'stale' } })
    page.say({ t: 'rtc.signal', sessionId: idTwo, signal: { type: 'answer', sdp: 'b' } })
    page.say({ t: 'rtc.state', sessionId: idTwo, state: 'connected' })
    assert.deepEqual(signals, [{ type: 'answer', sdp: 'b' }])
    two.setPaused(true)
    assert.equal(page.last('paused')!.paused, true)

    // Socket hiccup: the peer connection survived.
    page.drop()
    page = open()
    page.say({ t: 'rtc.state', sessionId: idTwo, state: 'connected' })
    assert.equal(page.last('paused')!.paused, true)
    await sleep(400)
    assert.deepEqual(states, ['connected', 'connected'])

    // Reload: it did not.
    page.drop()
    page = open()
    await until(() => states.at(-1) === 'failed')
    const three = await c.openRtc!({ sessionId: 'same', audio: false, video: true })
    let info: { byReceiver: boolean } | undefined
    c.on('closed', i => (info = i))
    page.say({ t: 'leave', sessionId: page.last('rtc.start')!.sessionId })
    assert.equal(info?.byReceiver, true)
    three.close()
    three.send({ type: 'end-of-candidates' })
    assert.equal(page.sent.at(-1)!.t, 'idle')
  }, { graceMs: 5000 }))

test('connect waits for a page that is reloading; a vanished page closes the session', () =>
  withDriver(async ({ registry, driver, open }) => {
    let page = open()
    const r = registry.get(ID)!
    page.drop()
    const connecting = driver.connect(r)
    page = open()
    const c = await connecting
    let info: { byReceiver: boolean } | undefined
    c.on('closed', i => (info = i))
    const loading = c.load(request())
    page.drop()
    await assert.rejects(loading, { code: 'closed' })
    assert.equal(info?.byReceiver, true)
    open(undefined, 'another-device-0123456').drop()
    await assert.rejects(driver.connect(registry.get(browserReceiverId('another-device-0123456'))!), { code: 'unreachable' })
  }))

test('the device id stays secret: receiver ids cannot be used to take over a page that is away', () =>
  withDriver(async ({ registry, driver, open }) => {
    const page = open()
    const r = registry.get(ID)!
    assert.ok(r.id.startsWith('browser:'))
    assert.equal(r.id.includes(DEVICE), false, 'the receiver id does not reveal the device id')
    assert.equal(JSON.stringify(registry.list()).includes(DEVICE), false)
    assert.equal(page.last('welcome')?.receiverId, ID)
    const c = await driver.connect(r)
    await c.openRtc!({ sessionId: 's', audio: true, video: true })
    page.drop() // the TV reloads

    // Someone who saw the receiver id (a phone's state) tries it as a device id.
    const intruder = open('192.168.1.66', ID.slice('browser:'.length))
    assert.notEqual(intruder.last('welcome')?.receiverId, ID)
    assert.equal(intruder.last('rtc.start'), undefined)
    const back = open()
    assert.equal(back.last('welcome')?.receiverId, ID, 'the real page gets its place back')
  }, { graceMs: 5000 }))

test('new pages are limited per address and in total; known pages may always return', () =>
  withDriver(async ({ registry, open }) => {
    const ids = (n: number): string => `flood-device-${String(n).padStart(6, '0')}`
    for (let i = 0; i < 3; i++) open('192.168.1.66', ids(i)).drop()
    const refused = open('192.168.1.66', ids(3))
    assert.equal(refused.open, false)
    assert.match(refused.last('bye')?.reason ?? '', /Too many screens/)
    assert.equal(refused.last('welcome'), undefined)
    assert.equal(registry.get(browserReceiverId(ids(3))), undefined, 'no receiver for a refused page')
    assert.ok(open('192.168.1.66', ids(1)).last('welcome'), 'a known page from that address may come back')
    assert.ok(open('192.168.1.67', ids(10)).last('welcome'), 'other addresses are not affected')
    assert.ok(open('192.168.1.68', ids(11)).last('welcome'))
    const full = open('192.168.1.69', ids(12))
    assert.equal(full.last('welcome'), undefined, 'the total is limited as well')
    assert.equal(registry.list().length, 5)
  }, { graceMs: 5000 }, { devicesPerAddress: 3, devices: 5 }))

test('a volume change made while the page was away is not undone by its welcome report', () =>
  withDriver(async ({ hub, registry, driver, open }) => {
    const page = open()
    page.say({ t: 'volume', level: 1, muted: false })
    const c = await driver.connect(registry.get(ID)!)
    const volumes: number[] = []
    c.on('volume', level => volumes.push(level ?? -1))
    await until(() => volumes.length === 1)
    page.drop()
    await c.setVolume(0.3)

    // Like the real page: it applies volume messages in order and reports its level on welcome.
    const fresh = new FakeClient()
    let level = 1
    const send = fresh.send.bind(fresh)
    fresh.send = m => {
      send(m)
      if (m.t === 'volume') level = m.level
      if (m.t === 'welcome') setImmediate(() => fresh.say({ t: 'volume', level, muted: false }))
    }
    hub.receiver(receiverHello(DEVICE), fresh)
    const order = fresh.sent.map(m => m.t)
    assert.ok(order.indexOf('volume') < order.indexOf('welcome'), order.join(','))
    await until(() => volumes.length >= 2)
    assert.equal(volumes.at(-1), 0.3)
    assert.equal(level, 0.3)
  }, { graceMs: 5000 }))

test('media support follows what the page can play', () => {
  const item = (over: Partial<MediaItem>): MediaItem => ({
    id: 'i', path: 'x', name: 'x', title: 'x', kind: 'video', sizeBytes: 1, mime: 'video/mp4', subtitles: [], ...over,
  })
  const mode = (over: Partial<MediaItem>, caps = CAPS) => browserMediaSupport('TV', caps, item(over)).mode
  assert.equal(mode({}), 'direct')
  assert.equal(mode({ videoCodec: 'h264', audioCodec: 'aac' }), 'direct')
  assert.deepEqual(browserMediaSupport('TV', CAPS, item({ mime: 'video/quicktime', videoCodec: 'h264', audioCodec: 'aac' })), { mode: 'direct', mime: 'video/mp4' })
  assert.equal(mode({ mime: 'video/quicktime', videoCodec: 'h264', audioCodec: 'pcm_s16le' }), 'convert')
  assert.equal(mode({ videoCodec: 'hevc' }), 'convert')
  assert.equal(mode({ videoCodec: 'h264', audioCodec: 'ac3' }), 'convert')
  assert.equal(mode({ mime: 'video/x-matroska', videoCodec: 'h264', audioCodec: 'aac' }), 'convert')
  assert.equal(mode({ mime: 'video/x-msvideo' }, { ...CAPS, playable: [] }), 'unsupported')
  assert.equal(mode({ kind: 'audio', mime: 'audio/mpeg', audioCodec: 'mp3' }), 'direct')
  const alac = browserMediaSupport('TV', CAPS, item({ kind: 'audio', mime: 'audio/x-m4a', audioCodec: 'alac' }))
  assert.ok(alac.mode === 'convert' && alac.target.container === 'mp3')
  assert.equal(mode({ kind: 'image', mime: 'image/jpeg' }), 'direct')
  assert.equal(mode({ kind: 'image', mime: 'image/heic' }), 'unsupported')
  assert.ok(PROBES.length <= 64 && PROBES.every(p => p.length <= 120), 'fits the hello limits')
  assert.equal(guessKind('Mozilla/5.0 (Linux; Android 9; AFTMM) AppleWebKit Silk/108'), 'tv')
  assert.equal(guessKind('Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)'), 'phone')
  assert.equal(guessKind('Mozilla/5.0 (Windows NT 10.0; Win64; x64)'), 'computer')
})

test('over a real WebSocket', async () => {
  const rig = await createRig()
  const registry = new FakeRegistry()
  const driver = new BrowserDriver({ ...rig.deps, http: rig.http, hub: rig.hub, registry: () => registry })
  try {
    const page = await new Page(rig.http.port, { origin: rig.base }).opened()
    page.send(receiverHello(DEVICE))
    assert.equal((await page.next('welcome')).hostName, 'Study PC')
    await page.next('idle')
    const c = await driver.connect(registry.get(ID)!)
    const loading = c.load(request())
    const { sessionId } = await page.next('media.load')
    page.send({ t: 'media.state', sessionId, state: 'playing', positionSec: 0, durationSec: 3 })
    await loading
    await c.close()
    await page.next('media.stop')
    await page.next('idle')
  } finally {
    driver.dispose()
    await rig.stop()
  }
})
