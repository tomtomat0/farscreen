import { test } from 'node:test'
import type { TestContext } from 'node:test'
import assert from 'node:assert/strict'
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { nullLogger } from '../../src/main/core/log.ts'
import { delay } from '../../src/main/core/ids.ts'
import { createStore, JsonStore } from '../../src/main/shell/store.ts'
import type { Encryptor } from '../../src/main/shell/store.ts'
import { isValidShortcut, normaliseSettings, rejectedKeys } from '../../src/main/shell/settings.ts'
import { DEFAULT_SETTINGS } from '../../src/shared/model.ts'
import type { Settings } from '../../src/shared/model.ts'

const flip = (b: Buffer): Buffer => Buffer.from(b.map(v => v ^ 0x5a))
const fakeEncryptor = (state = { on: true }): Encryptor => ({
  available: () => state.on,
  encrypt: s => flip(Buffer.from(s)),
  decrypt: b => flip(b).toString(),
})

function setup(t: TestContext): { dir: string; file: string; open: (e?: Encryptor) => JsonStore } {
  const dir = mkdtempSync(join(tmpdir(), 'farscreen-store-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const file = join(dir, 'sub', 'farscreen.json')
  return {
    dir,
    file,
    open: (encryptor = fakeEncryptor()) => new JsonStore({ file, log: nullLogger, defaultDeviceName: 'Desk', encryptor, debounceMs: 10 }),
  }
}

test('settings survive a restart and only valid values are taken', t => {
  const { file, open } = setup(t)
  const store = open()
  const events: Array<[Settings, string[]]> = []
  store.on('settings', (s, changed) => events.push([s, changed]))
  store.updateSettings({ quality: 'sharp', frameRate: 24 as never, underscanPercent: 99, serverPort: 80, bogus: 1 } as never)
  assert.equal(events.length, 1)
  assert.deepEqual(events[0][1].sort(), ['quality', 'underscanPercent'])
  store.updateSettings({ quality: 'sharp' })
  assert.equal(events.length, 1, 'no event without a change')
  store.flush()
  const again = open()
  assert.equal(again.settings.quality, 'sharp')
  assert.equal(again.settings.underscanPercent, 10)
  assert.equal(again.settings.frameRate, 30)
  assert.equal(again.settings.serverPort, 0)
  assert.ok(!readFileSync(file, 'utf8').includes('bogus'))
  assert.deepEqual(readdirSync(join(file, '..')), ['farscreen.json'], 'no temp file left')
})

test('settings that were removed are ignored when read back and dropped when written', t => {
  const { file, open } = setup(t)
  const seed = open()
  seed.setValue('x', 1)
  seed.flush()
  const old = JSON.parse(readFileSync(file, 'utf8'))
  old.settings = { ...old.settings, showCursor: false, castRealtimeExperiment: true, quality: 'sharp' }
  writeFileSync(file, JSON.stringify(old))
  const store = open()
  assert.equal(store.settings.quality, 'sharp')
  assert.ok(!('showCursor' in store.settings) && !('castRealtimeExperiment' in store.settings))
  const events: string[][] = []
  store.on('settings', (_s, changed) => events.push(changed))
  store.updateSettings({ showCursor: true, castRealtimeExperiment: false } as never)
  assert.deepEqual(events, [], 'nothing changes, so nothing restarts')
  store.updateSettings({ quality: 'max' })
  store.flush()
  assert.doesNotMatch(readFileSync(file, 'utf8'), /showCursor|castRealtimeExperiment/)
})

test('device name falls back to the computer name', t => {
  const { file, open } = setup(t)
  const store = open()
  assert.equal(store.settings.deviceName, 'Desk')
  store.updateSettings({ deviceName: '  Studio\n PC ' })
  assert.equal(store.settings.deviceName, 'Studio  PC')
  store.updateSettings({ deviceName: '   ' })
  assert.equal(store.settings.deviceName, 'Desk')
  store.flush()
  assert.equal(JSON.parse(readFileSync(file, 'utf8')).settings.deviceName, '')
})

test('writes are debounced and happen on their own', async t => {
  const { file, open } = setup(t)
  const store = open()
  store.setValue('a', 1)
  assert.equal(existsSync(file), false)
  // The store's timer is unref'd, so hold the loop open with our own.
  await delay(120)
  assert.equal(open().getValue('a', 0), 1)
})

test('a damaged file is kept aside and defaults are used', t => {
  const { file, open } = setup(t)
  open().updateSettings({ quality: 'max' })
  const first = open()
  first.updateSettings({ quality: 'max' })
  first.flush()
  writeFileSync(file, '{"settings": {"quality": "ma')
  const store = open()
  assert.equal(store.settings.quality, 'auto')
  assert.equal(readFileSync(`${file}.bad`, 'utf8'), '{"settings": {"quality": "ma')
  store.updateSettings({ quality: 'balanced' })
  store.flush()
  assert.equal(open().settings.quality, 'balanced')
})

test('valid JSON of the wrong shape does not crash', t => {
  const { file, open } = setup(t)
  const seed = open()
  seed.setValue('x', 1)
  seed.flush()
  for (const text of ['[]', 'null', '{"settings":[],"credentials":4,"pinned":{"a":1},"values":[]}', '{"pinned":[null,{"address":"tv","receivers":[{},1]}]}']) {
    writeFileSync(file, text)
    const store = open()
    assert.equal(store.settings.quality, 'auto')
    assert.equal(store.getValue('x', 7), 7)
    for (const p of store.getPinned()) assert.deepEqual(p.receivers, [])
  }
})

test('credentials are encrypted on disk and can be removed', t => {
  const { file, open } = setup(t)
  const store = open()
  store.setCredential('airplay:1', { password: 'hunter2-secret', pairing: { key: 'topsecretkey' } })
  store.flush()
  const text = readFileSync(file, 'utf8')
  assert.ok(!text.includes('hunter2') && !text.includes('topsecret'))
  const again = open()
  assert.deepEqual(again.getCredential('airplay:1'), { password: 'hunter2-secret', pairing: { key: 'topsecretkey' } })
  assert.equal(again.getCredential('airplay:2'), null)
  again.setCredential('airplay:1', null)
  again.flush()
  assert.equal(open().getCredential('airplay:1'), null)
})

test('without encryption nothing secret reaches the disk, and nothing stored is lost', t => {
  const { file, open } = setup(t)
  const state = { on: true }
  const store = open(fakeEncryptor(state))
  store.setCredential('a', { password: 'first-secret' })
  store.flush()
  state.on = false
  const locked = open(fakeEncryptor(state))
  assert.equal(locked.getCredential('a'), null)
  locked.setCredential('b', { password: 'second-secret' })
  assert.deepEqual(locked.getCredential('b'), { password: 'second-secret' })
  locked.flush()
  assert.ok(!readFileSync(file, 'utf8').includes('secret'))
  state.on = true
  assert.deepEqual(open(fakeEncryptor(state)).getCredential('a'), { password: 'first-secret' })
})

test('returned objects are copies', t => {
  const store = setup(t).open()
  store.setPinned([{ address: 'tv.local', receivers: [] }])
  store.getPinned()[0].address = 'x'
  store.settings.quality = 'max'
  const list = [1]
  store.setValue('list', list)
  list.push(2)
  assert.equal(store.getPinned()[0].address, 'tv.local')
  assert.equal(store.settings.quality, 'auto')
  assert.deepEqual(store.getValue('list', []), [1])
})

test('the factory works without Electron', t => {
  const { dir } = setup(t)
  const store = createStore({ userDataDir: dir, log: nullLogger, defaultDeviceName: 'Desk' })
  store.setCredential('a', { password: 'p' })
  assert.deepEqual(store.getCredential('a'), { password: 'p' })
  store.flush()
})

test('shortcut validation', () => {
  for (const ok of ['CommandOrControl+Shift+F', 'Alt+F4', 'F9', 'Ctrl+Plus', 'MediaStop', 'Ctrl+Alt+numadd']) assert.ok(isValidShortcut(ok), ok)
  for (const bad of ['', 'F', 'Shift+A', 'Ctrl', 'Ctrl+', 'Ctrl+Ctrl+A', 'Ctrl+Banana', 'A+B']) assert.ok(!isValidShortcut(bad), bad)
  assert.deepEqual(rejectedKeys({ panelShortcut: 'A', quality: 'max', serverPort: 1 }), ['serverPort', 'panelShortcut'])
})

test('defaults are themselves valid', () => {
  assert.deepEqual(normaliseSettings(DEFAULT_SETTINGS), DEFAULT_SETTINGS)
})

test('a reset keeps the port, the remote switch and start at sign-in', t => {
  const { open } = setup(t)
  const store = open()
  store.updateSettings({ serverPort: 4811, remoteEnabled: false, remoteInputEnabled: true, launchAtLogin: true, quality: 'sharp', deviceName: 'Studio' })
  const events: Array<Array<keyof Settings>> = []
  store.on('settings', (_s, changed) => events.push(changed))
  store.resetSettings()
  const s = store.settings
  // A changed port would stop every session and move the addresses; an enabled remote would let paired phones back in.
  assert.deepEqual([s.serverPort, s.remoteEnabled, s.launchAtLogin], [4811, false, true])
  assert.deepEqual([s.quality, s.remoteInputEnabled, s.deviceName], [DEFAULT_SETTINGS.quality, false, 'Desk'])
  assert.equal(events.length, 1)
  for (const key of ['serverPort', 'remoteEnabled', 'launchAtLogin'] as const) assert.ok(!events[0].includes(key), key)
})
