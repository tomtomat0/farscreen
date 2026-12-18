import { test } from 'node:test'
import assert from 'node:assert/strict'
import { Emitter } from '../../src/main/core/emitter.ts'
import { emptyAppState } from '../../src/main/core/state-hub.ts'
import type { EngineClient, EngineClientEvents, SourcesEvents, SourcesService } from '../../src/main/core/types.ts'
import { Pairing } from '../../src/main/server/pairing.ts'
import { projectState, scrubPaths } from '../../src/main/server/projection.ts'
import { PhoneRemoteService } from '../../src/main/server/remote.ts'
import type { HubLimits } from '../../src/main/server/hub.ts'
import type { RemoteToServer } from '../../src/shared/web.ts'
import { MemoryStore, Page, createRig, raw, until } from './helpers.ts'
import type { Rig } from './helpers.ts'

const wrong = (p: Pairing): string => (p.code === '000000' ? '000001' : '000000')

test('code entry: lock per address, rotation, one-time use', () => {
  let now = 1_000_000
  const p = new Pairing(new MemoryStore(), {}, () => now)
  p.setCodeEntryOpen(true)
  const first = p.code
  for (let i = 0; i < 4; i++) assert.deepEqual(p.tryCode(wrong(p), 'a'), { ok: false, reason: 'wrong', retryInMs: 0 })
  assert.equal(p.code, first)
  assert.equal((p.tryCode(wrong(p), 'a') as { reason: string }).reason, 'locked')
  assert.notEqual(p.code, first, 'code rotates after repeated failures')
  assert.equal(p.tryCode(p.code, 'a').ok, false, 'even the right code is refused while locked')
  const used = p.code
  assert.equal(p.tryCode(used, 'b').ok, true, 'other phones are not affected')
  assert.equal(p.tryCode(used, 'b').ok, false, 'a code works once')
  now += 61_000
  assert.equal(p.tryCode(p.code, 'a').ok, true)
})

test('code entry: lock for everybody grows; keys keep working', () => {
  let now = 1_000_000
  const store = new MemoryStore()
  const p = new Pairing(store, {}, () => now)
  p.setCodeEntryOpen(true)
  const key = p.issue('Phone')
  for (let i = 0; i < 20; i++) p.tryCode(wrong(p), `10.0.0.${i}`)
  const locked = p.tryCode(p.code, '10.0.1.1')
  assert.deepEqual(locked, { ok: false, reason: 'locked', retryInMs: 5 * 60_000 })
  assert.equal(p.isIssuedKey(key), true)
  now += 5 * 60_000
  for (let i = 0; i < 20; i++) p.tryCode(wrong(p), `10.0.2.${i}`)
  assert.equal((p.tryCode(p.code, '10.0.1.1') as { retryInMs: number }).retryInMs, 10 * 60_000)

  // Persistence: only hashes of issued keys are stored, and the long key only sealed.
  assert.equal(JSON.stringify([...store.values]).includes(key), false)
  assert.equal(JSON.stringify([...store.values]).includes(p.pairingKey), false, 'the plain values do not hold the pairing key')
  const again = new Pairing(store)
  assert.equal(again.pairingKey, p.pairingKey)
  assert.equal(again.isIssuedKey(key), true)
  again.reset()
  assert.equal(again.isIssuedKey(key), false)
  assert.notEqual(again.pairingKey, p.pairingKey)
  assert.equal(new Pairing(store).pairingKey, again.pairingKey)
  store.setValue('remote.issuedKeys', 'corrupt')
  store.credentials.clear()
  assert.ok(new Pairing(store).pairingKey.length >= 20)
})

test('a pairing key kept in plain text by older versions is sealed and removed', () => {
  const store = new MemoryStore()
  store.setValue('remote.pairingKey', 'OLDPLAINKEY_0123456789ab')
  const p = new Pairing(store)
  assert.equal(p.pairingKey, 'OLDPLAINKEY_0123456789ab', 'phones holding the old QR code still pair')
  assert.equal(store.values.has('remote.pairingKey'), false)
  assert.equal(new Pairing(store).pairingKey, 'OLDPLAINKEY_0123456789ab')
  store.setValue('remote.pairingKey', 5)
  assert.equal(new Pairing(store).pairingKey, 'OLDPLAINKEY_0123456789ab')
  assert.equal(store.values.has('remote.pairingKey'), false)
})

test('code entry: the longest lock-out stays in force while guessing goes on', () => {
  let now = 1_000_000
  const p = new Pairing(new MemoryStore(), {}, () => now)
  p.setCodeEntryOpen(true)
  let address = 0
  const burst = (): number => {
    for (let i = 0; i < 20; i++) p.tryCode(wrong(p), `10.0.${address}.${i}`)
    address++
    return (p.tryCode(wrong(p), `10.1.${address}.1`) as { retryInMs: number }).retryInMs
  }
  const locks: number[] = []
  for (let i = 0; i < 7; i++) {
    const lock = burst()
    locks.push(lock / 60_000)
    now += lock + 1 // the moment the lock ends
  }
  assert.deepEqual(locks, [5, 10, 20, 40, 60, 60, 60])
  // A quiet day forgets everything.
  now += 24 * 60 * 60_000 + 1
  assert.equal(burst() / 60_000, 5)
})

test('projection hides paths, addresses, meta and secrets', () => {
  const s = emptyAppState()
  s.server = { ...s.server, localKey: 'LOCALSECRET', remoteUrl: 'http://x/remote#k=KEYSECRET', remoteCode: '123456' }
  s.receivers = [{
    id: 'cast:1', family: 'cast', name: 'TV', kind: 'tv', host: '192.168.1.77', port: 8009, auth: 'none', paired: false, source: 'mdns',
    online: true, lastSeen: 1, meta: { secret: 'METASECRET' },
    capabilities: { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds' },
  }]
  s.queue.items = [{ id: 'm', path: 'C:\\Users\\jo\\Videos\\trip.mp4', name: 'trip.mp4', title: 'trip', kind: 'video', sizeBytes: 1, mime: 'video/mp4', subtitles: [], error: 'Cannot open C:\\Users\\jo\\Videos\\trip.mp4' }]
  s.notices = [{ id: 'n', level: 'error', text: 'Could not read "\\\\nas\\share\\a b\\x.mkv" now', at: 1 }]
  s.sources = [{ kind: 'window', sourceId: 'window:1:0', name: 'C:\\Users\\jo\\secret.txt - Notepad', thumbVersion: 1 }]
  assert.equal(projectState(s, 'x').sources[0]!.name, 'secret.txt - Notepad')
  const text = JSON.stringify(projectState(s, 'Study PC'))
  for (const secret of ['LOCALSECRET', 'KEYSECRET', '123456', 'METASECRET', '192.168.1.77', 'Users', 'share']) {
    assert.equal(text.includes(secret), false, secret)
  }
  assert.ok(text.includes('trip.mp4') && text.includes('x.mkv'))
  assert.equal(scrubPaths('open /home/jo/a/b.mp3 failed'), 'open b.mp3 failed')
  assert.equal(scrubPaths('See https://example.com/a/b for 5/6 of it'), 'See https://example.com/a/b for 5/6 of it')
})

class FakeEngine extends Emitter<EngineClientEvents> {
  previews: string[][] = []
  setPreviewSources(ids: string[]): void {
    this.previews.push(ids)
  }
  getPreview(id: string): { jpeg: Buffer; version: number } | null {
    return id === 'screen:0:0' ? { jpeg: Buffer.from('preview'), version: 9 } : null
  }
}
class FakeSources extends Emitter<SourcesEvents> {
  watching: boolean[] = []
  setWatching(v: boolean): void {
    this.watching.push(v)
  }
  getThumbnail(id: string): Buffer | null {
    return id === 'window:12:0' ? Buffer.from('thumb') : null
  }
}

async function remoteRig(
  limits?: Partial<HubLimits>, open = true,
): Promise<Rig & { engine: FakeEngine; sources: FakeSources; remote: PhoneRemoteService; phone(hello: Partial<RemoteToServer>): Promise<Page> }> {
  const rig = await createRig(limits)
  const engine = new FakeEngine()
  const sources = new FakeSources()
  const remote = new PhoneRemoteService({
    ...rig.deps, http: rig.http, hub: rig.hub,
    engine: engine as unknown as EngineClient, sources: sources as unknown as SourcesService,
  })
  if (open) await rig.bus.execute({ type: 'remote.setCodeEntryOpen', open: true }, 'panel')
  return Object.assign(rig, {
    engine, sources, remote,
    async phone(hello: Partial<RemoteToServer>) {
      const p = await new Page(rig.http.port).opened()
      p.send({ t: 'hello', role: 'remote', v: 1, name: 'Phone', ...hello })
      return p
    },
  })
}

test('pairing over the wire, state, commands, previews, revocation', async () => {
  const rig = await remoteRig()
  const { remote, engine, sources, bus } = rig
  try {
    const info = remote.pairingInfo()
    assert.match(info.url, new RegExp(`^http://127\\.0\\.0\\.1:${rig.http.port}/remote#k=[\\w-]{24}$`))
    const pairingKey = info.url.split('#k=')[1]!

    const nobody = await rig.phone({})
    assert.match((await nobody.next('denied')).reason, /six-digit/)
    const bad = await rig.phone({ key: 'nope' })
    assert.match((await bad.next('denied')).reason, /not paired/)

    const a = await rig.phone({ code: info.code.slice(0, 3) + ' ' + info.code.slice(3) })
    const welcomeA = await a.next('welcome')
    assert.equal(welcomeA.state.hostName, 'Study PC')
    assert.notEqual(welcomeA.key, pairingKey)
    const b = await rig.phone({ key: pairingKey })
    const welcomeB = await b.next('welcome')
    assert.notEqual(welcomeB.key, welcomeA.key)
    assert.equal(remote.connected, 2)
    b.ws.close()
    await until(() => remote.connected === 1)
    const back = await rig.phone({ key: welcomeB.key })
    assert.equal((await back.next('welcome')).key, welcomeB.key)

    const ran: unknown[] = []
    bus.register('media.seek', c => void ran.push(c))
    bus.register('media.pause', () => {
      throw new Error('Cannot read C:\\secret\\x.mp4')
    })
    bus.register('app.quit', c => void ran.push(c))
    a.send({ t: 'command', id: 1, command: { type: 'media.seek', positionSec: 4, junk: true } })
    assert.deepEqual(await a.next('result'), { t: 'result', id: 1, result: { ok: true } })
    a.send({ t: 'command', id: 2, command: { type: 'app.quit' } })
    assert.equal((await a.next('result')).result.ok, false)
    a.send({ t: 'command', id: 3, command: { type: 'media.pause' } })
    assert.equal((await a.next('result')).result.error, 'Cannot read x.mp4')
    assert.deepEqual(ran, [{ type: 'media.seek', positionSec: 4 }])

    let selected: 'audio' | 'media' = 'audio'
    rig.state.provide('selectedSource', () => ({ kind: selected }))
    await until(() => a.messages.some(m => m.t === 'state' && m.state.selectedSource?.kind === 'audio'))
    selected = 'media'
    rig.state.invalidate()
    await until(() => back.messages.some(m => m.t === 'state' && m.state.selectedSource?.kind === 'media'))

    a.send({ t: 'previews', sourceIds: ['screen:0:0'] })
    back.send({ t: 'previews', sourceIds: ['screen:0:0', 'screen:1:0'] })
    await until(() => engine.previews.at(-1)?.length === 2)
    engine.emit('preview', 'screen:0:0', Buffer.alloc(0), 1, 1)
    assert.deepEqual(await a.next('preview'), { t: 'preview', sourceId: 'screen:0:0', version: 9 })
    back.ws.close()
    await until(() => engine.previews.at(-1)?.length === 1)
    assert.deepEqual(sources.watching, [true])

    await bus.execute({ type: 'remote.resetPairing' }, 'settings')
    assert.match((await a.next('bye')).reason, /reset/)
    assert.equal(remote.connected, 0)
    assert.deepEqual(engine.previews.at(-1), [])
    assert.deepEqual(sources.watching, [true, false])
    const revoked = await rig.phone({ key: welcomeA.key })
    await revoked.next('denied')
    const oldKey = await rig.phone({ key: pairingKey })
    await oldKey.next('denied')

    const c = await rig.phone({ code: remote.pairingInfo().code })
    await c.next('welcome')
    rig.store.updateSettings({ remoteEnabled: false })
    await c.next('bye')
    const off = await rig.phone({ code: remote.pairingInfo().code })
    assert.match((await off.next('denied')).reason, /switched off/)
  } finally {
    remote.dispose()
    remote.dispose()
    await rig.stop()
  }
})

test('a phone turned away for lack of room uses up neither keys nor the code', async () => {
  const rig = await remoteRig({ maxPerAddress: 40, maxClients: 40 })
  const { remote, store } = rig
  try {
    const info = remote.pairingInfo()
    const pairingKey = info.url.split('#k=')[1]!
    const own = await rig.phone({ key: pairingKey })
    const ownKey = (await own.next('welcome')).key
    own.ws.close()
    await until(() => remote.connected === 0)
    for (let i = 0; i < 16; i++) await (await rig.phone({ key: pairingKey })).next('welcome')
    assert.equal(remote.connected, 16)
    const issued = (): number => (store.getValue<unknown[]>('remote.issuedKeys', [])).length
    const before = issued()
    for (let i = 0; i < 5; i++) assert.match((await (await rig.phone({ key: pairingKey })).next('denied')).reason, /Too many/)
    const code = remote.pairingInfo().code
    assert.match((await (await rig.phone({ code })).next('denied')).reason, /Too many/)
    assert.equal(issued(), before, 'no keys were issued')
    assert.equal(remote.pairingInfo().code, code, 'the code was not used up')
    assert.equal(remote.isValidKey(ownKey), true)
  } finally {
    remote.dispose()
    await rig.stop()
  }
})

test('code entry is open only while the pairing card is shown, and for ten minutes after', () => {
  let now = 1_000_000
  const p = new Pairing(new MemoryStore(), {}, () => now)
  const code = p.code
  for (let i = 0; i < 30; i++) assert.deepEqual(p.tryCode(wrong(p), 'a'), { ok: false, reason: 'closed', retryInMs: 0 })
  assert.deepEqual(p.tryCode(code, 'a'), { ok: false, reason: 'closed', retryInMs: 0 })
  assert.equal(p.code, code, 'refused attempts neither rotate the code nor count towards a lock-out')
  p.setCodeEntryOpen(true)
  now += 60 * 60_000
  assert.equal(p.codeEntryOpen, true, 'open as long as the card is shown')
  p.setCodeEntryOpen(false)
  now += 10 * 60_000 - 1
  assert.equal(p.tryCode(code, 'a').ok, true, 'still open just before the ten minutes are over')
  now += 2
  assert.equal((p.tryCode(p.code, 'a') as { reason: string }).reason, 'closed')
})

test('over the wire: codes need the pairing card, the QR key does not', async () => {
  const rig = await remoteRig(undefined, false)
  const { remote, bus } = rig
  try {
    const { code, url } = remote.pairingInfo()
    assert.match((await (await rig.phone({ code })).next('denied')).reason, /Open "Phone remote"/)
    await (await rig.phone({ key: url.split('#k=')[1]! })).next('welcome')
    // The panel and the settings window both show the card: open while either does.
    await bus.execute({ type: 'remote.setCodeEntryOpen', open: true }, 'panel')
    await bus.execute({ type: 'remote.setCodeEntryOpen', open: true }, 'settings')
    await bus.execute({ type: 'remote.setCodeEntryOpen', open: false }, 'panel')
    await (await rig.phone({ code })).next('welcome')
    const denied = await bus.execute({ type: 'remote.setCodeEntryOpen', open: true }, 'remote')
    assert.equal(denied.ok, false, 'phones cannot open code entry')
  } finally {
    remote.dispose()
    await rig.stop()
  }
})

test('thumbnail and preview routes need a key', async () => {
  const rig = await remoteRig()
  const { remote } = rig
  const key = remote.pairingInfo().url.split('#k=')[1]!
  const get = async (path: string, headers?: Record<string, string>): Promise<[number, string]> => {
    const r = await raw(rig.http.port, path, { headers })
    return [r.status, r.body.toString()]
  }
  try {
    assert.equal((await get('/api/thumb/window:12:0'))[0], 403)
    assert.equal((await get('/api/thumb/window:12:0?k=wrong'))[0], 403)
    assert.deepEqual(await get(`/api/thumb/window:12:0?k=${key}`), [200, 'thumb'])
    assert.deepEqual(await get(`/api/thumb/${encodeURIComponent('window:12:0')}?k=${remote.localKey}`), [200, 'thumb'])
    assert.deepEqual(await get(`/api/preview/screen:0:0?k=${key}&v=3`), [200, 'preview'])
    assert.equal((await get(`/api/preview/screen:5:0?k=${key}`))[0], 404)
    assert.equal((await get(`/api/thumb/%zz?k=${key}`))[0], 404)
    assert.equal((await get(`/api/thumb/window:12:0?k=${key}`, { Host: 'evil.example' }))[0], 403)
    assert.equal(remote.isValidKey(remote.localKey), false, 'the local key is not a remote key')
    assert.equal(remote.isValidKey(''), false)
    rig.store.updateSettings({ remoteEnabled: false })
    assert.equal((await get(`/api/thumb/window:12:0?k=${key}`))[0], 403)
    assert.equal((await get(`/api/thumb/window:12:0?k=${remote.localKey}`))[0], 200)
  } finally {
    remote.dispose()
    await rig.stop()
  }
})
