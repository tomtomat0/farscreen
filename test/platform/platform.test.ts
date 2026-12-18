import { test } from 'node:test'
import assert from 'node:assert/strict'
import { connect } from 'node:net'
import { AppCommandBus } from '../../src/main/core/command-bus.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { NoticeBoard } from '../../src/main/core/notices.ts'
import { AppStateHub } from '../../src/main/core/state-hub.ts'
import type { AppInfo, Store, StoreEvents } from '../../src/main/core/types.ts'
import {
  VDD_WINGET, adapterKind, classifyDisplay, classifyMonitor, deriveVirtualDisplayInfo, isVirtualLabel, parseInventory,
} from '../../src/main/platform/classify.ts'
import type { Inventory, InventoryMonitor } from '../../src/main/platform/classify.ts'
import { firewallVerdict, parseFirewallFacts } from '../../src/main/platform/firewall.ts'
import { CAST_FALLBACK_URI, CAST_URI, Platform, createPlatformService } from '../../src/main/platform/index.ts'
import { InputHelper } from '../../src/main/platform/input-helper.ts'
import { encodeCommand, lastJsonLine, psQuote, runElevated } from '../../src/main/platform/powershell.ts'
import type { RunScript, ScriptResult, SpawnLike } from '../../src/main/platform/powershell.ts'
import { VddClient } from '../../src/main/platform/vdd.ts'
import { DEFAULT_SETTINGS, FarscreenError } from '../../src/shared/model.ts'
import type { Settings } from '../../src/shared/model.ts'
import { FakeChild, fakeSpawner, mockVddPipe, tick, until } from './fakes.ts'

// ---- classification ------------------------------------------------------------------------

const mon = (p: Partial<InventoryMonitor>): InventoryMonitor => ({
  instance: 'DISPLAY\\DEL4321\\5&1&0&UID1_0',
  manufacturer: 'DEL',
  product: '4321',
  name: 'DELL U2720Q',
  outputTechnology: 10,
  active: true,
  parent: 'PCI\\VEN_10DE&DEV_25A0\\4&1',
  ...p,
})

test('virtual monitor names of known drivers are recognised, ordinary monitors are not', () => {
  for (const name of ['VDD by MTT', 'ParsecVDA', 'SudoMakerVDD', 'vdd by mtt ']) assert.ok(isVirtualLabel(name), name)
  for (const name of ['DELL U2720Q', 'LQ144P1JX01', '', 'LG TV', 'Virtualis 27']) assert.ok(!isVirtualLabel(name), name)
})

test('monitors are classified by PnP id, output technology and parent device', () => {
  assert.equal(classifyMonitor(mon({})), 'physical')
  assert.equal(classifyMonitor(mon({ outputTechnology: 0x80000000 })), 'internal')
  assert.equal(classifyMonitor(mon({ instance: 'DISPLAY\\MTT1337\\5&2&0&UID0_0', name: '' })), 'virtual')
  assert.equal(classifyMonitor(mon({ instance: 'DISPLAY\\SMKD1CE\\1&2_0', name: 'Pixel 9' })), 'virtual')
  assert.equal(classifyMonitor(mon({ instance: 'DISPLAY\\PSCCDD0\\1&2_0' })), 'virtual')
  assert.equal(classifyMonitor(mon({ outputTechnology: 17 })), 'virtual')
  assert.equal(classifyMonitor(mon({ outputTechnology: 15 })), 'wireless')
  assert.equal(classifyMonitor(mon({ parent: 'ROOT\\DISPLAY\\0000' })), 'virtual')
  assert.equal(classifyMonitor(mon({ parent: 'USB\\VID_17E9\\1' })), 'physical')
  // Root-enumerated but not virtual: the basic display driver and the RDP adapter drive real screens.
  const basic = { name: 'Microsoft Basic Display Adapter', instanceId: 'ROOT\\BasicDisplay\\0000', status: 'OK', problem: 0, hardwareIds: [] }
  assert.equal(classifyMonitor(mon({ parent: 'ROOT\\BASICDISPLAY\\0000' }), [basic]), 'physical')
  assert.equal(classifyMonitor(mon({ parent: 'ROOT\\DISPLAY\\0003' }), [basic]), 'virtual')
})

test('Electron displays are joined to the inventory by EDID name', () => {
  const inv: Inventory = { monitors: [mon({ name: 'Pixel 9', instance: 'DISPLAY\\SMKD1CE\\1_0' }), mon({})], adapters: [] }
  assert.equal(classifyDisplay({ label: 'Built-in', internal: true }, inv), 'internal')
  assert.equal(classifyDisplay({ label: 'VDD by MTT', internal: false }, null), 'virtual')
  assert.equal(classifyDisplay({ label: 'Pixel 9', internal: false }, inv), 'virtual')
  assert.equal(classifyDisplay({ label: 'DELL U2720Q', internal: false }, inv), 'physical')
  assert.equal(classifyDisplay({ label: 'Mystery', internal: false }, inv), 'unknown')
  assert.equal(classifyDisplay({ label: 'Mystery', internal: false }, null), 'physical')
})

test('virtual display adapters are recognised by hardware id or name', () => {
  assert.equal(adapterKind({ name: 'Virtual Display Driver', hardwareIds: ['Root\\MttVDD', 'MttVDD'] }), 'vdd')
  assert.equal(adapterKind({ name: 'IddSampleDriver Device HDR', hardwareIds: [] }), 'vdd')
  assert.equal(adapterKind({ name: 'SudoMaker Virtual Display Adapter', hardwareIds: ['root\\sudomaker\\sudovda'] }), 'sudovda')
  assert.equal(adapterKind({ name: 'Parsec Virtual Display Adapter', hardwareIds: ['Root\\Parsec\\VDA'] }), 'parsec')
  assert.equal(adapterKind({ name: 'USB Mobile Monitor Virtual Display', hardwareIds: [] }), 'usbmmidd')
  assert.equal(adapterKind({ name: 'NVIDIA GeForce RTX 3050 Ti Laptop GPU', hardwareIds: ['PCI\\VEN_10DE&DEV_25A0'] }), null)
})

test('the inventory parser accepts PowerShell single-object quirks and rejects junk', () => {
  // ConvertTo-Json turns one-element arrays into plain objects (and escapes & as \u0026).
  const raw = JSON.parse(
    '{"monitors":{"instance":"DISPLAY\\\\MTT1337\\\\1\\u00262_0","manufacturer":"MTT","product":"1337","name":"VDD by MTT","outputTechnology":5,"active":true,"parent":null},' +
      '"adapters":{"name":"Virtual Display Driver","instanceId":"ROOT\\\\DISPLAY\\\\0000","status":"OK","problem":0,"hardwareIds":"Root\\\\MttVDD"}}',
  )
  const inv = parseInventory(raw)!
  assert.equal(inv.monitors.length, 1)
  assert.equal(inv.monitors[0]!.instance, 'DISPLAY\\MTT1337\\1&2_0')
  assert.deepEqual(inv.adapters[0]!.hardwareIds, ['Root\\MttVDD'])
  assert.equal(parseInventory(null), null)
  assert.equal(parseInventory('x'), null)
  assert.deepEqual(parseInventory({ monitors: [1, null, { instance: 5 }], adapters: 'nope' }), { monitors: [], adapters: [] })
  const many = parseInventory({ monitors: Array.from({ length: 500 }, (_, n) => ({ instance: `DISPLAY\\X\\${n}` })) })!
  assert.equal(many.monitors.length, 64)
})

const VDD_ADAPTER = { name: 'Virtual Display Driver', instanceId: 'ROOT\\DISPLAY\\0001', status: 'OK', problem: 0, hardwareIds: ['Root\\MttVDD'] }
const VDD_MONITOR = mon({ instance: 'DISPLAY\\MTT1337\\5&1&0&UID0_0', name: 'VDD by MTT', outputTechnology: 5, parent: null })

test('virtual display state: none, VDD off, VDD on, other drivers, other platforms', () => {
  const none = deriveVirtualDisplayInfo({ platform: 'win32', inventory: { monitors: [], adapters: [] }, vddPipe: false })
  assert.deepEqual({ ...none, hint: undefined }, { driverInstalled: false, controllable: false, active: false, hint: undefined })
  assert.ok(none.hint!.includes(VDD_WINGET))
  assert.ok(none.hint!.includes('VirtualDrivers.Virtual-Display-Driver'))

  const off = deriveVirtualDisplayInfo({
    platform: 'win32',
    inventory: { monitors: [], adapters: [{ ...VDD_ADAPTER, status: 'Error', problem: 22 }] },
    vddPipe: false,
  })
  assert.equal(off.driverInstalled, true)
  assert.equal(off.controllable, true)
  assert.equal(off.active, false)
  assert.match(off.hint!, /switched off/)

  const on = deriveVirtualDisplayInfo({ platform: 'win32', inventory: { monitors: [VDD_MONITOR], adapters: [VDD_ADAPTER] }, vddPipe: true })
  assert.deepEqual([on.driverInstalled, on.controllable, on.active, on.driverName], [true, true, true, 'Virtual Display Driver'])

  const sudo = deriveVirtualDisplayInfo({
    platform: 'win32',
    inventory: { monitors: [], adapters: [{ ...VDD_ADAPTER, name: 'SudoMaker Virtual Display Adapter', hardwareIds: ['root\\sudomaker\\sudovda'] }] },
    vddPipe: false,
  })
  assert.deepEqual([sudo.driverInstalled, sudo.controllable, sudo.active], [true, false, false])
  assert.match(sudo.hint!, /Apollo/)

  const mac = deriveVirtualDisplayInfo({ platform: 'darwin', inventory: null, vddPipe: false })
  assert.equal(mac.driverInstalled, false)
  assert.match(mac.hint!, /Windows only/)
})

// ---- firewall --------------------------------------------------------------------------------

test('firewall verdict: block rules for the network in use win, unknown is undecided', () => {
  const base = {
    networks: [{ category: 'Public', ipv4: 'Internet' }, { category: 'Private', ipv4: 'NoTraffic' }],
    profiles: [{ name: 'Domain', enabled: true }, { name: 'Private', enabled: true }, { name: 'Public', enabled: true }],
  }
  assert.equal(firewallVerdict({ ...base, rules: [] }), 'undecided')
  assert.equal(firewallVerdict({ ...base, rules: [{ action: 'Block', profile: 'Public' }, { action: 'Allow', profile: 'Public' }] }), 'blocked')
  assert.equal(firewallVerdict({ ...base, rules: [{ action: 'Allow', profile: 'Private, Public' }] }), 'allowed')
  assert.equal(firewallVerdict({ ...base, rules: [{ action: 'Allow', profile: 'Any' }] }), 'allowed')
  // A block for a network without connectivity (e.g. a VMware adapter) does not count.
  assert.equal(firewallVerdict({ ...base, rules: [{ action: 'Block', profile: 'Private' }] }), 'undecided')
  // Firewall switched off for the profile in use.
  assert.equal(
    firewallVerdict({ ...base, profiles: [{ name: 'Public', enabled: false }], rules: [{ action: 'Block', profile: 'Public' }] }),
    'allowed',
  )
  assert.equal(firewallVerdict({ ...base, networks: [{ category: 'DomainAuthenticated', ipv4: 'Internet' }], rules: [{ action: 'Block', profile: 'Domain' }] }), 'blocked')
  assert.equal(firewallVerdict({ networks: [], profiles: [], rules: [] }), 'undecided')
  // Single objects instead of arrays (ConvertTo-Json) parse too.
  const facts = parseFirewallFacts({ networks: { category: 'Private', ipv4: 'Internet' }, profiles: [], rules: { action: 'Block', profile: 'Private' } })!
  assert.equal(firewallVerdict(facts), 'blocked')
  assert.equal(parseFirewallFacts(42), null)
})

// ---- PowerShell helpers ------------------------------------------------------------------------

test('PowerShell helpers: quoting, encoding, JSON extraction, elevation outcomes', async () => {
  assert.equal(psQuote("C:\\it's\\x.exe"), "'C:\\it''s\\x.exe'")
  assert.equal(Buffer.from(encodeCommand('ä'), 'base64').toString('utf16le'), 'ä')
  assert.deepEqual(lastJsonLine('noise\r\n{"a":1}\r\n{"b":2}\r\n#< CLIXML\r\n'), { b: 2 })
  assert.equal(lastJsonLine('{broken'), null)
  const scripts: string[] = []
  const answer = (stdout: string): RunScript => async script => {
    scripts.push(script)
    return { code: 0, stdout, stderr: '', timedOut: false }
  }
  assert.equal(await runElevated(answer('{"code":0}'), 'C:\\x.exe', '/a "b"'), 'ok')
  assert.equal(await runElevated(answer('{"code":3010}'), 'C:\\x.exe', ''), 'ok')
  assert.equal(await runElevated(answer('{"code":1223}'), 'C:\\x.exe', ''), 'cancelled')
  assert.equal(await runElevated(answer('{"code":5}'), 'C:\\x.exe', ''), 'failed')
  assert.equal(await runElevated(answer(''), 'C:\\x.exe', ''), 'failed')
  assert.match(scripts[0]!, /Start-Process -FilePath 'C:\\x\.exe' -ArgumentList '\/a "b"' -Verb RunAs/)
})

// ---- VDD control pipe (mock driver) ---------------------------------------------------------

test('VDD client speaks UTF-16LE commands, one per connection, serialised', async () => {
  const pipe = await mockVddPipe(cmd => (cmd === 'PING' ? 'PONG' : cmd.startsWith('SETDISPLAYCOUNT') ? null : 'ERROR unknown'))
  try {
    const vdd = new VddClient({ path: pipe.path })
    assert.equal(await vdd.ping(), true)
    await Promise.all([vdd.setCount(0), vdd.setCount(3), vdd.reload()])
    assert.deepEqual(pipe.commands, ['PING', 'SETDISPLAYCOUNT 1', 'SETDISPLAYCOUNT 3', 'RELOAD_DRIVER'])
    await assert.rejects(vdd.command('SETGPU "x"'), /invalid/)
    const missing = new VddClient({ path: pipe.path + '-missing' })
    assert.equal(await missing.ping(200), false)
  } finally {
    await pipe.close()
  }
})

// ---- the service against a mock Windows machine -------------------------------------------------

interface Machine {
  adapterEnabled: boolean
  monitors: number
  uacAnswer: number
  elevated: string[]
  firewall: unknown
  scripts: number
}

async function mockWindows(initial: Partial<Machine> = {}) {
  const m: Machine = { adapterEnabled: true, monitors: 0, uacAnswer: 0, elevated: [], firewall: null, scripts: 0, ...initial }
  const pipe = await mockVddPipe(cmd => {
    if (cmd === 'PING') return 'PONG'
    if (cmd === 'RELOAD_DRIVER') m.monitors = Math.max(1, m.monitors)
    return null
  })
  const vdd = new VddClient({ connect: p => connect(m.adapterEnabled ? p : `${p}-disabled`), path: pipe.path })
  const runScript: RunScript = async (script): Promise<ScriptResult> => {
    m.scripts++
    const ok = (stdout: string): ScriptResult => ({ code: 0, stdout, stderr: '', timedOut: false })
    if (script.includes('Start-Process')) {
      m.elevated.push(script)
      if (m.uacAnswer === 0) {
        m.adapterEnabled = script.includes('/enable-device')
        m.monitors = m.adapterEnabled ? 1 : 0
      }
      return ok(`{"code":${m.uacAnswer}}`)
    }
    if (script.includes('WmiMonitorID')) {
      const monitors = [mon({ outputTechnology: 0x80000000, name: 'LQ144P1JX01' })]
      for (let n = 0; n < (m.adapterEnabled ? m.monitors : 0); n++) {
        monitors.push(mon({ instance: `DISPLAY\\MTT1337\\5&1&0&UID${n}_0`, name: n === 0 ? 'VDD by MTT' : 'Studio', parent: null }))
      }
      const adapters = [{ ...VDD_ADAPTER, status: m.adapterEnabled ? 'OK' : 'Error', problem: m.adapterEnabled ? 0 : 22 }]
      return ok(`progress noise\n${JSON.stringify({ monitors, adapters })}\n`)
    }
    if (script.includes('Get-NetFirewallProfile')) return ok(m.firewall === null ? '' : JSON.stringify(m.firewall))
    return { code: 1, stdout: '', stderr: 'unexpected script', timedOut: false }
  }
  return { m, pipe, vdd, runScript }
}

function platformOn(env: Awaited<ReturnType<typeof mockWindows>>, extra: Partial<ConstructorParameters<typeof Platform>[0]> = {}) {
  return new Platform({ platform: 'win32', log: nullLogger, runScript: env.runScript, vdd: env.vdd, sleep: () => tick(1), ...extra })
}

test('refresh reports the VDD state and learns virtual monitor names for source classification', async () => {
  const env = await mockWindows({ monitors: 2 })
  let renamed = 0
  const p = platformOn(env, { onVirtualNamesChanged: () => renamed++ })
  try {
    const events: unknown[] = []
    p.on('virtualDisplay', info => events.push(info))
    assert.equal(p.isVirtualMonitorName('Studio'), false)
    const [a, b] = await Promise.all([p.refreshVirtualDisplay(), p.refreshVirtualDisplay()])
    assert.equal(a, b)
    assert.equal(env.m.scripts, 1, 'concurrent refreshes share one inventory run')
    assert.deepEqual([a.driverInstalled, a.controllable, a.active], [true, true, true])
    assert.equal(events.length, 1)
    assert.equal(renamed, 1)
    assert.equal(p.isVirtualMonitorName('Studio'), true)
    assert.equal(p.isVirtualMonitorName('VDD by MTT'), true)
    assert.equal(p.isVirtualMonitorName('LQ144P1JX01'), false)
    await p.refreshVirtualDisplay()
    assert.equal(events.length, 1, 'no event when nothing changed')
    assert.equal(renamed, 1)
  } finally {
    p.dispose()
    await env.pipe.close()
  }
})

test('turning the virtual display on and off: pipe reload when running, elevated adapter switch otherwise', async () => {
  const env = await mockWindows({ adapterEnabled: true, monitors: 0 })
  const p = platformOn(env)
  try {
    let info = await p.setVirtualDisplay(true)
    assert.equal(info.active, true)
    assert.ok(env.pipe.commands.includes('RELOAD_DRIVER'), 'the running driver is re-initialised through its pipe')
    assert.equal(env.m.elevated.length, 0)

    info = await p.setVirtualDisplay(false)
    assert.equal(info.active, false)
    assert.equal(env.m.elevated.length, 1)
    assert.match(env.m.elevated[0]!, /pnputil\.exe' -ArgumentList '\/disable-device "ROOT\\DISPLAY\\0001"' -Verb RunAs/)
    assert.equal(env.m.adapterEnabled, false)

    info = await p.setVirtualDisplay(true)
    assert.equal(info.active, true)
    assert.match(env.m.elevated[1]!, /\/enable-device/)
    // Already in the wanted state: nothing happens.
    await p.setVirtualDisplay(true)
    assert.equal(env.m.elevated.length, 2)
  } finally {
    p.dispose()
    await env.pipe.close()
  }
})

test('a declined UAC prompt, a missing driver and other platforms give plain errors', async () => {
  const env = await mockWindows({ adapterEnabled: false, uacAnswer: 1223 })
  const p = platformOn(env)
  try {
    await assert.rejects(p.setVirtualDisplay(true), (err: FarscreenError) => err.code === 'cancelled' && /administrator permission/.test(err.message))
    const busy = p.setVirtualDisplay(true)
    await assert.rejects(p.setVirtualDisplay(false), (err: FarscreenError) => err.code === 'busy')
    await assert.rejects(busy)
  } finally {
    p.dispose()
    await env.pipe.close()
  }

  const bare: RunScript = async () => ({ code: 0, stdout: '{"monitors":[],"adapters":[]}', stderr: '', timedOut: false })
  const none = new Platform({ platform: 'win32', log: nullLogger, runScript: bare, vdd: new VddClient({ path: '\\\\.\\pipe\\farscreen-none-' + process.pid }) })
  await assert.rejects(none.setVirtualDisplay(true), (err: FarscreenError) => err.code === 'unsupported' && err.message.includes('winget'))
  none.dispose()

  const linux = new Platform({ platform: 'linux', log: nullLogger, runScript: bare })
  assert.match(linux.virtualDisplay.hint!, /Windows only/)
  await assert.rejects(linux.setVirtualDisplay(true), (err: FarscreenError) => err.code === 'unsupported')
  await assert.rejects(linux.openSystemCast(), (err: FarscreenError) => err.code === 'unsupported')
  assert.equal(await linux.checkInboundReachable(4806), true)
  linux.input({ type: 'input.key', key: 'Enter' })
  linux.dispose()
})

/** reg.exe answers with `regExit`; other programs start (or fail to when listed in `failing`). */
function castSpawner(regExit: number, failing: string[] = []) {
  const calls: string[] = []
  const spawn: SpawnLike = (command, args) => {
    calls.push(`${command} ${args.join(' ')}`)
    const c = new FakeChild()
    queueMicrotask(() => {
      if (command === 'reg.exe') return c.emit('exit', regExit, null)
      if (failing.includes(args[0]!)) return c.emit('error', new Error('ENOENT'))
      c.emit('spawn')
    })
    return c
  }
  return { spawn, calls }
}

test('openSystemCast starts the Windows Cast flyout through explorer when its URI is registered', async () => {
  assert.equal(CAST_URI, 'ms-settings-connectabledevices:devicediscovery')
  const ok = castSpawner(0)
  const p = new Platform({ platform: 'win32', log: nullLogger, spawn: ok.spawn })
  await p.openSystemCast()
  assert.deepEqual(ok.calls, ['reg.exe query HKCR\\ms-settings-connectabledevices', `explorer.exe ${CAST_URI}`])
  p.dispose()

  // Scheme missing (explorer would show a "find an app" dialog): go straight to Settings > Display.
  const missing = castSpawner(1)
  const q = new Platform({ platform: 'win32', log: nullLogger, spawn: missing.spawn })
  await q.openSystemCast()
  assert.deepEqual(missing.calls.slice(1), [`explorer.exe ${CAST_FALLBACK_URI}`])
  q.dispose()

  // Nothing can be started at all: a plain error with the keyboard hint.
  const broken = castSpawner(0, [CAST_URI, CAST_FALLBACK_URI])
  const r = new Platform({ platform: 'win32', log: nullLogger, spawn: broken.spawn })
  await assert.rejects(r.openSystemCast(), /Windows\+K/)
  r.dispose()
})

test('checkInboundReachable is false only for a block rule, cached, and true when unknown', async () => {
  const env = await mockWindows({
    firewall: {
      networks: [{ category: 'Public', ipv4: 'Internet' }],
      profiles: [{ name: 'Public', enabled: true }],
      rules: [{ action: 'Block', profile: 'Public' }],
    },
  })
  const p = platformOn(env, { execPath: "C:\\Apps\\Far'screen.exe" })
  try {
    assert.equal(await p.checkInboundReachable(4806), false)
    const before = env.m.scripts
    assert.equal(await p.checkInboundReachable(4806), false)
    assert.equal(env.m.scripts, before, 'cached')
    assert.equal(await p.checkInboundReachable(0), true)
  } finally {
    p.dispose()
    await env.pipe.close()
  }
  const silent = new Platform({ platform: 'win32', log: nullLogger, runScript: async () => ({ code: null, stdout: '', stderr: '', timedOut: true }) })
  assert.equal(await silent.checkInboundReachable(4806), true)
  silent.dispose()
})

// ---- factory: commands and state ---------------------------------------------------------------

class FakeStore extends Emitter<StoreEvents> {
  settings: Settings = { ...DEFAULT_SETTINGS, remoteInputEnabled: true }
  update(patch: Partial<Settings>): void {
    this.settings = { ...this.settings, ...patch }
    this.emit('settings', this.settings, Object.keys(patch) as Array<keyof Settings>)
  }
}

test('the factory registers its commands, provides its state slice and routes remote input', async () => {
  const store = new FakeStore()
  const state = new AppStateHub()
  const bus = new AppCommandBus(nullLogger, () => store.settings)
  const notices = new NoticeBoard(() => state.invalidate())
  const app: AppInfo = {
    version: '0.0.0', platform: 'linux', rootDir: '.', distDir: '.', userDataDir: '.', dev: false, deviceName: () => 'PC',
  }
  const platform = createPlatformService({ app, log: nullLogger, store: store as unknown as Store, state, bus, notices })
  try {
    assert.match(state.snapshot().virtualDisplay.hint!, /Windows only/)
    for (const type of ['virtualDisplay.enable', 'virtualDisplay.disable', 'app.openSystemCast'] as const) {
      const r = await bus.execute({ type }, 'panel')
      assert.equal(r.ok, false)
      assert.equal(r.errorCode, 'unsupported')
    }
    assert.deepEqual(await bus.execute({ type: 'virtualDisplay.refresh' }, 'panel'), { ok: true })
    assert.deepEqual(await bus.execute({ type: 'input.pointerMove', dx: 1, dy: 1 }, 'remote'), { ok: true })
    assert.deepEqual(await bus.execute({ type: 'input.text', text: 'hi' }, 'remote'), { ok: true })
    assert.deepEqual(await bus.execute({ type: 'input.key', key: 'VolumeUp', modifiers: ['ctrl'] }, 'remote'), { ok: true })
    assert.deepEqual(await bus.execute({ type: 'input.scroll', dx: 0, dy: 5 }, 'remote'), { ok: true })
    assert.deepEqual(await bus.execute({ type: 'input.pointerButton', button: 'left', action: 'click' }, 'remote'), { ok: true })
  } finally {
    platform.dispose()
    platform.dispose()
    state.dispose()
    notices.dispose()
  }
})

test('switching remote input off stops the Windows helper; on again re-allows it', async () => {
  const f = fakeSpawner()
  const helper = new InputHelper({ log: nullLogger, spawn: f.spawn, exe: 'powershell.exe' })
  const p = new Platform({ platform: 'win32', log: nullLogger, inputHelper: helper, runScript: async () => ({ code: 0, stdout: '', stderr: '', timedOut: false }) })
  p.input({ type: 'input.key', key: 'Enter' })
  const c = f.children[0]!
  c.ready()
  await until(() => c.events().length === 1)
  p.setInputAllowed(false)
  await until(() => c.ended)
  p.setInputAllowed(true)
  p.input({ type: 'input.key', key: 'Enter' })
  assert.equal(f.children.length, 2)
  p.dispose()
  await until(() => f.children[1]!.ended)
})
