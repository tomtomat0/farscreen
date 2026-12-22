import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { FarscreenError, Receiver, Settings } from '../../src/shared/model.ts'
import { DEFAULT_SETTINGS } from '../../src/shared/model.ts'
import { AppCommandBus } from '../../src/main/core/command-bus.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { capabilities } from '../../src/main/core/types.ts'
import type { LanAddress, PinnedReceiver, ReceiverDraft, ReceiverDriver, StoreEvents, StoredCredential } from '../../src/main/core/types.ts'
import { Discovery, otherNetworkHint, parseAddress } from '../../src/main/discovery/index.ts'
import type { DiscoveryOptions } from '../../src/main/discovery/index.ts'
import { DROP_AFTER_MS, Registry, WEB_DROP_AFTER_MS } from '../../src/main/discovery/registry.ts'

const tick = (ms = 5): Promise<void> => new Promise(r => setTimeout(r, ms))
const draft = (id: string, extra: Partial<ReceiverDraft> = {}): ReceiverDraft => ({
  id, family: 'cast', name: id, kind: 'tv', host: '10.0.0.2', port: 8009, capabilities: capabilities({}), auth: 'none', meta: {}, ...extra,
})

class FakeStore extends Emitter<StoreEvents> {
  settings: Settings = { ...DEFAULT_SETTINGS }
  credentials = new Map<string, StoredCredential>()
  pinned: PinnedReceiver[] = []
  getCredential(id: string): StoredCredential | null { return this.credentials.get(id) ?? null }
  setCredential(id: string, c: StoredCredential | null): void { if (c) this.credentials.set(id, c); else this.credentials.delete(id) }
  getPinned(): PinnedReceiver[] { return structuredClone(this.pinned) }
  setPinned(p: PinnedReceiver[]): void { this.pinned = structuredClone(p) }
  updateSettings(patch: Partial<Settings>): void {
    this.settings = { ...this.settings, ...patch }
    this.emit('settings', this.settings, Object.keys(patch) as Array<keyof Settings>)
  }
}

function setup(drivers: Array<Partial<ReceiverDriver>>, options: Partial<DiscoveryOptions> = {}, store = new FakeStore(), lan: LanAddress[] = []) {
  const bus = new AppCommandBus(nullLogger, () => store.settings)
  let invalidations = 0
  const discovery = new Discovery({
    log: nullLogger, store, bus,
    state: { provide() {}, invalidate: () => void invalidations++ },
    net: { on: () => () => {}, addresses: () => lan }, // none by default: no sockets in unit tests
    drivers: { all: () => drivers },
  } as never, { sweepMs: 10, probeTimeoutMs: 40, dropAfterMs: 20, resolveHost: async () => ['10.0.0.2'], ...options })
  return { discovery, registry: discovery.registry, store, bus, invalidations: () => invalidations }
}

test('registry: events, ageing, use and pinning', async () => {
  const store = new FakeStore()
  const reg = new Registry(store, 15)
  const log: string[] = []
  reg.on('change', l => log.push(`change ${l.length}`))
  reg.on('online', r => log.push(`online ${r.id}`))
  reg.on('offline', r => log.push(`offline ${r.id}`))
  reg.upsert(draft('a'), 'mdns')
  reg.upsert(draft('a'), 'mdns')
  assert.deepEqual(log, ['change 1', 'online a'])
  reg.upsert(draft('a', { name: 'New' }), 'mdns')
  assert.equal(log.length, 3)
  reg.setInUse('a', true)
  reg.markOffline('a')
  await tick(30)
  assert.equal(reg.get('a')?.online, false)
  reg.setInUse('a', false)
  await tick(30)
  assert.equal(reg.get('a'), undefined)
  reg.upsert(draft('b'), 'manual')
  reg.setPinned('b', true)
  reg.markOffline('b')
  await tick(30)
  assert.equal(reg.get('b')?.pinned, true)
  reg.setPinned('b', false)
  await tick(30)
  assert.equal(reg.get('b'), undefined)
  reg.upsert(draft('c'), 'web')
  store.setCredential('c', { password: 'x' })
  reg.refreshPaired('c')
  assert.equal(reg.get('c')?.paired, true)
})

test('browser pages that are gone leave the list within seconds, other receivers after a minute', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const reg = new Registry(new FakeStore())
  reg.upsert(draft('page'), 'web')
  reg.upsert(draft('tv'), 'mdns')
  reg.markOffline('page')
  reg.markOffline('tv')
  t.mock.timers.tick(WEB_DROP_AFTER_MS)
  assert.equal(reg.get('page'), undefined, 'the page is removed')
  assert.equal(reg.get('tv')?.online, false, 'the TV may just be restarting')
  t.mock.timers.tick(DROP_AFTER_MS)
  assert.equal(reg.get('tv'), undefined)
  // A page that is still in use stays until its session lets go.
  reg.upsert(draft('page'), 'web')
  reg.setInUse('page', true)
  reg.markOffline('page')
  t.mock.timers.tick(DROP_AFTER_MS)
  assert.equal(reg.get('page')?.online, false)
  reg.setInUse('page', false)
  t.mock.timers.tick(WEB_DROP_AFTER_MS)
  assert.equal(reg.get('page'), undefined)
  assert.ok(WEB_DROP_AFTER_MS <= 5000)
  reg.dispose()
})

test('a receiver stays while one of its services is advertised, and drivers can merge', () => {
  const driver: Partial<ReceiverDriver> = {
    family: 'airplay',
    mdnsTypes: ['_airplay._tcp.local', '_raop._tcp.local'],
    fromMdns: (s, existing) => draft('airplay:1', { family: 'airplay', meta: { ...existing?.meta, [s.type]: '1' } }),
  }
  const { discovery, registry } = setup([driver])
  const service = { name: 'TV', hostName: 'tv.local', addresses: ['10.0.0.2'], port: 7000, txt: {} }
  discovery.onMdnsUp({ ...service, type: '_airplay._tcp.local' })
  discovery.onMdnsUp({ ...service, type: '_raop._tcp.local' })
  assert.deepEqual(Object.keys(registry.get('airplay:1')!.meta).sort(), ['_airplay._tcp.local', '_raop._tcp.local'])
  discovery.onMdnsDown('_raop._tcp.local', 'TV')
  assert.equal(registry.get('airplay:1')?.online, true)
  discovery.onMdnsDown('_airplay._tcp.local', 'TV')
  assert.equal(registry.get('airplay:1')?.online, false)
  registry.dispose()
})

test('SSDP: one description fetch per device, goodbye, family switched off', async () => {
  let fetches = 0
  const target = 'urn:schemas-upnp-org:device:MediaRenderer:1'
  const { discovery, registry, store } = setup([{
    family: 'dlna', ssdpTargets: [target],
    fromSsdp: async d => { fetches++; return draft('dlna:1', { family: 'dlna', host: d.address }) },
  }])
  await discovery.start()
  const device = { address: '10.0.0.3', location: 'http://10.0.0.3/d.xml', target, usn: 'uuid:1::x', server: '', headers: {} }
  for (let i = 0; i < 4; i++) discovery.onSsdp({ kind: 'alive', searched: true, maxAgeSec: 60, device })
  await tick()
  discovery.onSsdp({ kind: 'alive', searched: true, maxAgeSec: 60, device })
  await tick()
  assert.equal(fetches, 1)
  assert.equal(registry.get('dlna:1')?.online, true)
  discovery.onSsdp({ kind: 'byebye', searched: false, maxAgeSec: 60, device })
  assert.equal(registry.get('dlna:1')?.online, false)
  discovery.onSsdp({ kind: 'alive', searched: true, maxAgeSec: 60, device })
  assert.equal(registry.get('dlna:1')?.online, true)
  registry.setInUse('dlna:1', true)
  store.updateSettings({ enableDlna: false })
  assert.equal(registry.get('dlna:1')?.online, true)
  registry.setInUse('dlna:1', false)
  assert.equal(registry.get('dlna:1'), undefined)
  discovery.onSsdp({ kind: 'alive', searched: true, maxAgeSec: 60, device })
  await tick()
  assert.equal(registry.get('dlna:1'), undefined)
  await discovery.stop()
})

test('connect by address: probes all drivers, pins, survives a restart, can be forgotten', async () => {
  const probed: string[] = []
  const drivers: Array<Partial<ReceiverDriver>> = [
    { family: 'cast', probe: async host => { probed.push(host); return [draft('cast:1', { host })] } },
    { family: 'dlna', probe: async () => { throw new Error('refused') } },
    { family: 'airplay', probe: () => new Promise(() => {}) },
  ]
  const first = setup(drivers)
  const result = await first.bus.execute({ type: 'receiver.addByAddress', address: ' tv.lan:8009 ' }, 'panel')
  assert.deepEqual(result, { ok: true })
  assert.deepEqual(probed, ['10.0.0.2'])
  assert.equal(first.registry.get('cast:1')?.pinned, true)
  assert.equal(first.store.pinned[0].address, 'tv.lan:8009')

  let reachable = false
  const second = setup([{ family: 'cast', probe: async host => (reachable ? [draft('cast:1', { host, name: 'Renamed' })] : []) }], {}, first.store)
  await second.discovery.start()
  assert.equal(second.registry.get('cast:1')?.online, false)
  assert.equal(second.discovery.scanning, true)
  await second.discovery.rescan()
  assert.equal(second.discovery.scanning, false)
  reachable = true
  await second.discovery.rescan()
  assert.equal(second.registry.get('cast:1')?.online, true)
  assert.equal(second.store.pinned[0].receivers[0].name, 'Renamed')
  second.store.setCredential('cast:1', { password: 'x' })
  await second.bus.execute({ type: 'receiver.forget', receiverId: 'cast:1' }, 'panel')
  assert.deepEqual([second.store.pinned, second.store.credentials.size, second.registry.get('cast:1')], [[], 0, undefined])
  await second.discovery.stop()
})

test('connect by address: helpful errors', async () => {
  const { discovery } = setup([{ family: 'cast', probe: async () => [] }], { resolveHost: async () => [] })
  await assert.rejects(discovery.addByAddress('10.0.0.9'), (e: FarscreenError) => e.code === 'unreachable')
  await assert.rejects(discovery.addByAddress('nobody.local'), (e: FarscreenError) => e.code === 'unreachable' && /nobody\.local/.test(e.message))
  for (const bad of ['', '   ', 'two words', 'http://', '-x-', 'a..b']) {
    await assert.rejects(discovery.addByAddress(bad), (e: FarscreenError) => e.code === 'invalid', bad)
  }
  assert.equal(parseAddress('http://192.168.1.4:8008/path'), '192.168.1.4')
  assert.equal(parseAddress('[fe80::1]:80'), 'fe80::1')
  assert.equal(parseAddress('Living-Room.local.'), 'living-room.local')
})

test('connect by address: says when the address is on none of our networks', async () => {
  const wifi = { address: '172.16.30.105', netmask: '255.255.240.0', iface: 'Wi-Fi', virtual: false }
  const vm = { address: '192.168.69.1', netmask: '255.255.255.0', iface: 'VMnet8', virtual: true }
  const hint = otherNetworkHint('192.168.40.228', [wifi, vm])
  assert.match(hint ?? '', /at 192\.168\.40\.228\. That address is not on the network this PC is connected to \(Wi-Fi, 172\.16\.16\.0\/20\)/)
  // On one of our networks (virtual ones too), or no network known: the usual message.
  assert.equal(otherNetworkHint('172.16.20.9', [wifi, vm]), null)
  assert.equal(otherNetworkHint('192.168.69.7', [wifi, vm]), null)
  assert.equal(otherNetworkHint('192.168.40.228', [vm]), null)
  assert.equal(otherNetworkHint('192.168.40.228', []), null)

  const { discovery } = setup([{ family: 'cast', probe: async () => [] }], {}, undefined, [wifi])
  await assert.rejects(discovery.addByAddress('192.168.40.228'), (e: FarscreenError) => e.code === 'unreachable' && /another network/.test(e.message))
  await assert.rejects(discovery.addByAddress('172.16.20.9'), (e: FarscreenError) => /No supported receiver answered at 172\.16\.20\.9/.test(e.message))
})

test('stop during a sweep ends it at once; late description fetches are ignored', async () => {
  const target = 'urn:x'
  let finish: (d: ReceiverDraft) => void = () => {}
  const { discovery, registry } = setup([{ family: 'dlna', ssdpTargets: [target], fromSsdp: () => new Promise(r => { finish = r }) }], { sweepMs: 10_000 })
  await discovery.start()
  discovery.onSsdp({ kind: 'alive', searched: true, maxAgeSec: 60, device: { address: '10.0.0.3', location: 'http://10.0.0.3/', target, usn: 'uuid:1', server: '', headers: {} } })
  const before = Date.now()
  await discovery.stop()
  await discovery.stop()
  finish(draft('dlna:1', { family: 'dlna' }))
  await tick()
  assert.ok(Date.now() - before < 1000)
  assert.deepEqual(registry.list(), [] as Receiver[])
})
