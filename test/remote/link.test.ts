/** The remote page's connection and controller against a fake computer over a real WebSocket. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { RemoteController } from '../../src/web/remote/controller.ts'
import type { ControllerEnv } from '../../src/web/remote/controller.ts'
import { LOST, NO_ANSWER } from '../../src/web/remote/link.ts'
import type { SocketLike } from '../../src/web/remote/link.ts'
import { keyStore } from '../../src/web/remote/pairing.ts'
import type { KeyStore } from '../../src/web/remote/pairing.ts'
import { BYE_RELOAD, BYE_SHUTDOWN } from '../../src/web/receiver/bye.ts'
import { sleep, until } from '../server/helpers.ts'
import { FakeComputer } from './fake.ts'
import type { FakeOptions } from './fake.ts'

const timers = {
  set: (fn: () => void, ms: number): unknown => {
    const t = setTimeout(fn, ms)
    t.unref()
    return t
  },
  clear: (h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>),
}

function memoryKeys(): KeyStore & { map: Map<string, string> } {
  const map = new Map<string, string>()
  return Object.assign(keyStore({ getItem: k => map.get(k) ?? null, setItem: (k, v) => void map.set(k, v), removeItem: k => void map.delete(k) }), { map })
}

interface Rig {
  fake: FakeComputer
  ctl: RemoteController
  keys: ReturnType<typeof memoryKeys>
  reloads: number
  stop(): Promise<void>
}

async function rig(over: Partial<ControllerEnv> = {}, fakeOptions: FakeOptions = {}, linkOptions: ControllerEnv['link'] = {}): Promise<Rig> {
  const fake = await new FakeComputer(fakeOptions).start()
  const keys = memoryKeys()
  const r: Rig = {
    fake,
    keys,
    reloads: 0,
    ctl: null as unknown as RemoteController,
    async stop() {
      r.ctl.dispose()
      r.ctl.dispose()
      await fake.stop()
    },
  }
  r.ctl = new RemoteController({
    url: fake.url,
    socket: url => new WebSocket(url) as unknown as SocketLike,
    keys,
    hashKey: fake.pairingKey,
    name: 'Test phone',
    timers,
    reload: () => {
      r.reloads++
      return r.reloads === 1
    },
    link: { firstDelayMs: 40, maxDelayMs: 200, connectTimeoutMs: 1000, ...linkOptions },
    ...over,
  })
  return r
}

const hellos = (fake: FakeComputer) => fake.peers.map(p => p.received.find(m => m.t === 'hello')).filter(Boolean) as Array<{ key?: string; code?: string }>

test('pairs with the QR key once, then reconnects with the issued key', async () => {
  const r = await rig()
  const { fake, ctl } = r
  try {
    ctl.setPreviews(['screen:0:0', 'screen:1:0'])
    ctl.start()
    await until(() => ctl.current.phase === 'online')
    const key = r.keys.get()
    assert.match(key ?? '', /^ISSUED_/)
    assert.equal(ctl.current.key, key)
    assert.equal(ctl.current.state?.hostName, 'Study PC')
    assert.equal(hellos(fake)[0]?.key, fake.pairingKey)
    // Previews are asked for right after the welcome, and pictures arrive.
    await until(() => fake.peers[0]!.previews.length === 2)
    await until(() => ctl.current.previews['screen:0:0'] !== undefined, 3000)

    // A command round trip changes the state, which is pushed back.
    const result = await ctl.run({ type: 'receiver.connect', receiverId: 'cast:living' })
    assert.deepEqual(result, { ok: true })
    await until(() => ctl.current.state?.sessions.length === 1)

    // The computer goes away: offline, then back with the issued key (never the QR key again).
    fake.dropAll()
    await until(() => ctl.current.phase === 'offline')
    assert.ok(ctl.current.state, 'the last state stays on screen while offline')
    await until(() => ctl.current.phase === 'online')
    assert.equal(hellos(fake)[1]?.key, key)
    assert.equal(fake.issued.size, 1, 'no extra keys were issued')
    await until(() => fake.peers[1]!.previews.length === 2)

    // Hidden page: previews stop; shown again: they resume.
    ctl.setVisible(false)
    await until(() => fake.peers[1]!.previews.length === 0)
    ctl.setVisible(true)
    await until(() => fake.peers[1]!.previews.length === 2)
  } finally {
    await r.stop()
  }
})

test('a notice that was hidden here comes back when the computer makes it again', async () => {
  const r = await rig()
  const { fake, ctl } = r
  const show = (...notices: Array<[string, number]>): void => fake.update(state => {
    state.notices = notices.map(([id, at]) => ({ id, level: 'info' as const, text: 'Not typed: ß', at }))
  })
  try {
    ctl.start()
    await until(() => ctl.current.phase === 'online')
    show(['a', 1], ['b', 1])
    await until(() => ctl.current.state?.notices.length === 2)
    ctl.dismissNotice('a')
    ctl.dismissNotice('b')
    // Another change of the state is no reason, more lost text is.
    show(['b', 1], ['a', 1])
    await until(() => ctl.current.state?.notices[0]?.id === 'b')
    assert.deepEqual(ctl.current.dismissed, ['a', 'b'])
    show(['a', 1], ['b', 2])
    await until(() => ctl.current.state?.notices[1]?.at === 2)
    assert.deepEqual(ctl.current.dismissed, ['a'])
  } finally {
    await r.stop()
  }
})

test('denied is final: the bye and close that follow do not restart anything', async () => {
  const r = await rig({ hashKey: null })
  const { fake, ctl } = r
  try {
    ctl.start()
    assert.equal(ctl.current.phase, 'pair', 'without a key the page asks for the code and does not connect')
    assert.equal(fake.peers.length, 0)

    assert.match(ctl.submitCode('12') ?? '', /six digits/)
    assert.equal(ctl.submitCode('111 111'), null)
    await until(() => ctl.current.phase === 'pair' && ctl.current.reason !== null)
    assert.match(ctl.current.reason!, /code is not right/)
    await sleep(400)
    assert.equal(fake.peers.length, 1, 'no automatic retry after a refusal')

    // "Try again" without a new code has nothing to send: the code is never sent twice.
    ctl.retry()
    await sleep(100)
    assert.equal(fake.peers.length, 1)
    assert.equal(ctl.current.phase, 'pair')

    ctl.submitCode(fake.code)
    await until(() => ctl.current.phase === 'online')
    assert.deepEqual(hellos(fake).map(h => h.code), ['111111', fake.code])

    // Reconnects use the key; the used code is not repeated.
    fake.dropAll()
    await until(() => fake.online.length === 1 && ctl.current.phase === 'online')
    assert.equal(hellos(fake)[2]?.code, undefined)
    assert.match(hellos(fake)[2]?.key ?? '', /^ISSUED_/)

    // The phone remote is switched off: bye, a retry, a refusal, then quiet.
    fake.remoteEnabled = false
    fake.online[0]!.bye('The phone remote was switched off.')
    await until(() => ctl.current.phase === 'pair')
    assert.match(ctl.current.reason!, /switched off/)
    const count = fake.peers.length
    await sleep(400)
    assert.equal(fake.peers.length, count)
    assert.match(r.keys.get() ?? '', /^ISSUED_/, 'a refusal does not throw away a good key')

    fake.remoteEnabled = true
    ctl.retry()
    await until(() => ctl.current.phase === 'online')
  } finally {
    await r.stop()
  }
})

test('a stored key that stopped working falls back to the QR key, and is kept when both fail', async () => {
  const r = await rig()
  const { fake, ctl } = r
  try {
    r.keys.set('STALE_KEY_123456')
    ctl.start()
    await until(() => ctl.current.phase === 'online')
    assert.deepEqual(hellos(fake).map(h => h.key), ['STALE_KEY_123456', fake.pairingKey])
    assert.match(r.keys.get() ?? '', /^ISSUED_/)
  } finally {
    await r.stop()
  }

  const r2 = await rig()
  try {
    r2.keys.set('GOOD_KEY_1234567')
    r2.fake.remoteEnabled = false
    r2.ctl.start()
    await until(() => r2.ctl.current.phase === 'pair' && hellos(r2.fake).length === 2)
    assert.equal(r2.keys.get(), 'GOOD_KEY_1234567')
  } finally {
    await r2.stop()
  }
})

test('bye reasons: reload once, then ask; shutdown retries', async () => {
  const r = await rig()
  const { fake, ctl } = r
  try {
    ctl.start()
    await until(() => ctl.current.phase === 'online')
    fake.online[0]!.bye(BYE_SHUTDOWN)
    await until(() => ctl.current.phase === 'offline')
    assert.equal(ctl.current.reason, BYE_SHUTDOWN)
    await until(() => ctl.current.phase === 'online', 6000)

    fake.online[0]!.bye(BYE_RELOAD)
    await until(() => r.reloads === 1)
    const count = fake.peers.length
    await sleep(300)
    assert.equal(fake.peers.length, count, 'no reconnect while the page reloads')

    // The reload guard refuses a second reload: the page asks instead.
    ctl.retry()
    await until(() => ctl.current.phase === 'online')
    fake.online[0]!.bye(BYE_RELOAD)
    await until(() => ctl.current.phase === 'reload')
  } finally {
    await r.stop()
  }
})

test('requests: timeout, failure on disconnect, latest value only, input errors shown once', async () => {
  const r = await rig({}, { commandDelayMs: 60 }, { commandTimeoutMs: 300 })
  const { fake, ctl } = r
  try {
    ctl.start()
    await until(() => ctl.current.phase === 'online')

    fake.silent.add('media.next')
    const late = await ctl.run({ type: 'media.next' }, true)
    assert.deepEqual(late, { ok: false, error: NO_ANSWER, errorCode: 'unreachable' })

    const pending = ctl.run({ type: 'media.next' })
    await sleep(30)
    fake.dropAll()
    assert.equal((await pending).error, LOST)
    await until(() => ctl.current.toasts.some(t => t.text === LOST))
    await until(() => ctl.current.phase === 'online')

    // A volume slider: only the first and the newest value travel.
    await ctl.run({ type: 'receiver.connect', receiverId: 'cast:living' })
    const before = fake.commands.length
    for (const level of [0.1, 0.2, 0.3, 0.4, 0.5]) {
      ctl.runLatest('volume:cast:living', { type: 'receiver.setVolume', receiverId: 'cast:living', level })
    }
    await until(() => fake.state.sessions[0]?.volume === 0.5)
    await sleep(150)
    const levels = fake.commands.slice(before).map(c => (c.type === 'receiver.setVolume' ? c.level : null))
    assert.deepEqual(levels, [0.1, 0.5])

    // Input while the computer does not allow it: one toast, not one per motion.
    fake.update(s => {
      s.settings.remoteInputEnabled = false
    })
    const toasts = ctl.current.toasts.length
    for (let i = 0; i < 10; i++) assert.equal(ctl.input({ type: 'input.pointerMove', dx: 1, dy: 1 }), true)
    await until(() => fake.commands.filter(c => c.type === 'input.pointerMove').length === 10)
    await sleep(200)
    assert.equal(ctl.current.toasts.length, toasts + 1)
    assert.match(ctl.current.toasts[ctl.current.toasts.length - 1]!.text, /switched off/)
  } finally {
    await r.stop()
  }
})

test('a silent connection is replaced', async () => {
  const r = await rig({}, { pingMs: 60_000 }, { silenceMs: 300 })
  const { fake, ctl } = r
  try {
    ctl.start()
    await until(() => ctl.current.phase === 'online')
    await until(() => fake.peers.length >= 2, 3000)
    await until(() => ctl.current.phase === 'online')
    assert.equal(fake.issued.size, 1)
  } finally {
    await r.stop()
  }
})

test('the computer cannot be reached: keeps trying with growing pauses', async () => {
  const fake = await new FakeComputer().start()
  const url = fake.url
  await fake.stop()
  const downs: number[] = []
  const ctl = new RemoteController({
    url,
    socket: u => new WebSocket(u) as unknown as SocketLike,
    keys: memoryKeys(),
    hashKey: 'PAIRINGKEY_0123456789ab',
    name: 'Test phone',
    timers,
    link: { firstDelayMs: 20, maxDelayMs: 120, connectTimeoutMs: 500 },
  })
  const off = ctl.subscribe(v => {
    if (v.retryInMs !== null && downs[downs.length - 1] !== v.retryInMs) downs.push(v.retryInMs)
  })
  try {
    ctl.start()
    await until(() => ctl.current.attempts >= 5, 5000)
    assert.equal(ctl.current.phase, 'connecting')
    assert.ok(downs.every(d => d <= 120 * 1.2 + 1), 'pauses stay under the cap')
    assert.ok(downs[downs.length - 1]! > downs[0]!, 'pauses grow')
  } finally {
    off()
    ctl.dispose()
  }
})

test('a QR key that arrives while the page is open pairs it', async () => {
  const r = await rig({ hashKey: null })
  const { fake, ctl } = r
  try {
    r.keys.set('REVOKED_KEY_1234')
    ctl.start()
    await until(() => ctl.current.phase === 'pair' && ctl.current.reason !== null)
    ctl.pairWithKey(fake.pairingKey)
    await until(() => ctl.current.phase === 'online')
    assert.deepEqual(hellos(fake).map(h => h.key), ['REVOKED_KEY_1234', 'REVOKED_KEY_1234', fake.pairingKey])
    assert.match(r.keys.get() ?? '', /^ISSUED_/)
    ctl.pairWithKey(fake.pairingKey)
    await sleep(100)
    assert.equal(fake.issued.size, 1, 'an online phone ignores it')
  } finally {
    await r.stop()
  }
})
