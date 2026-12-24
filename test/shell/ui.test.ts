import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
// @ts-expect-error a script without types
import { drawMark } from '../../scripts/icons.mjs'
import { emptyAppState } from '../../src/main/core/state-hub.ts'
import { capabilities } from '../../src/main/core/types.ts'
import { isValidShortcut } from '../../src/main/shell/settings.ts'
import { DEFAULT_SETTINGS, portalSource } from '../../src/shared/model.ts'
import type { AppState, CaptureSource, MediaItem, PlaybackStatus, Receiver, Session } from '../../src/shared/model.ts'
import {
  addressParts, bluetoothNote, describeReceiver, describeSession, effectiveSource, extendedDisplayNote, extendedDisplayWarning, firewallCommands,
  fitFor, formatSize, formatTime, groupReceivers, HeldKeys, linuxUpdateHelp, missingNote, playOnDrop, portalNote, positionAt, releasePage, remoteInputHelp, shortcutClash, shortcutFrom, shortcutLabel, showReachable, sourcePhrase, specOf,
  targetPhrase,
} from '../../src/ui/logic.ts'
import type { KeyPress } from '../../src/ui/logic.ts'
import { ONLY_SCREENS, portalChoice } from '../../src/shared/sources.ts'
import { specOf as remoteSpecOf } from '../../src/web/remote/logic.ts'

const root = join(import.meta.dirname, '..', '..')

test('the windows can send every command except remote input', () => {
  const types = [...readFileSync(join(root, 'src/shared/commands.ts'), 'utf8').matchAll(/^ {2}\| \{ type: '([\w.]+)'/gm)]
    .map(m => m[1]).filter(t => !t.startsWith('input.'))
  assert.ok(types.length > 35)
  const ui = readdirSync(join(root, 'src/ui')).filter(f => /\.tsx?$/.test(f) && f !== 'mock.ts')
    .map(f => readFileSync(join(root, 'src/ui', f), 'utf8')).join('\n')
  const missing = types.filter(t => !ui.includes(`'${t}'`))
  assert.deepEqual(missing, [])
})

test('every setting can be changed in the settings window', () => {
  const ui = readFileSync(join(root, 'src/ui/settings.tsx'), 'utf8') + readFileSync(join(root, 'src/ui/sheets.tsx'), 'utf8')
  const offered = (k: string): boolean => ui.includes(`setting="${k}"`) || new RegExp(`update\\(\\{ ${k}|patch: \\{ ${k}`).test(ui)
  const missing = Object.keys(DEFAULT_SETTINGS).filter(k => !offered(k))
  assert.deepEqual(missing, [])
  // Settings that could not work were removed: Chromium on Windows always draws the pointer into a
  // captured screen, and nothing implemented a real-time Cast receiver.
  for (const gone of ['showCursor', 'castRealtimeExperiment']) {
    assert.ok(!(gone in DEFAULT_SETTINGS), gone)
    assert.ok(!offered(gone), gone)
  }
})

test('the page allows no inline code and only local pictures', () => {
  const html = readFileSync(join(root, 'src/ui/index.html'), 'utf8')
  assert.match(html, /default-src 'none'/)
  assert.ok(!/unsafe|<script>|\son\w+=/.test(html))
  assert.match(html, /img-src http:\/\/127\.0\.0\.1:\* data:/)
})

function receiver(id: string, extra: Partial<Receiver> = {}): Receiver {
  return {
    id, family: 'cast', name: id, kind: 'tv', host: '10.0.0.9', port: 8009, capabilities: capabilities({ liveVideo: true, liveAudio: true, mediaVideo: true }),
    auth: 'none', paired: false, source: 'mdns', online: true, lastSeen: 0, meta: {}, ...extra,
  }
}
const session = (receiverId: string, extra: Partial<Session> = {}): Session => ({
  id: receiverId, receiverId, source: { kind: 'audio' }, state: 'active', transport: 'hls', latency: 'seconds', startedAt: 1, volume: 1, muted: false, ...extra,
})
const item = (kind: MediaItem['kind']): MediaItem => ({ id: kind, path: '', name: `${kind}.x`, title: kind, kind, sizeBytes: 1, mime: '', subtitles: [] })
const withItem = (kind: MediaItem['kind']): AppState['queue'] => ({ ...emptyAppState().queue, items: [item(kind)] })

test('times and sizes', () => {
  assert.deepEqual([0, 59.9, 61, 3725, null, NaN, -1].map(formatTime), ['0:00', '0:59', '1:01', '1:02:05', '–:––', '–:––', '–:––'])
  assert.deepEqual([10, 4_100_000, 2_310_000_000].map(formatSize), ['1 KB', '4 MB', '2.3 GB'])
})

test('the position is carried forward only while playing and never past the end', () => {
  const p: PlaybackStatus = { state: 'playing', positionSec: 10, durationSec: 20, at: 1000 }
  assert.equal(positionAt(p, 4000), 13)
  assert.equal(positionAt(p, 60_000), 20)
  assert.equal(positionAt(p, 0), 10, 'a clock that went backwards')
  assert.equal(positionAt({ ...p, state: 'paused' }, 4000), 10)
  assert.equal(positionAt({ ...p, durationSec: null }, 61_000), 70)
})

test('the source sentence', () => {
  const state = emptyAppState()
  assert.equal(effectiveSource(state), null)
  state.sources = [
    { kind: 'window', sourceId: 'window:1:0', name: 'Notes', thumbVersion: 1 },
    { kind: 'display', sourceId: 'screen:0:0', name: 'Left', thumbVersion: 1 },
    { kind: 'display', sourceId: 'screen:1:0', name: 'Main', primary: true, thumbVersion: 1 },
  ]
  assert.deepEqual(effectiveSource(state), { kind: 'display', sourceId: 'screen:1:0' })
  assert.equal(sourcePhrase(effectiveSource(state), state), 'Main')
  // The display id goes along so main can tell when another monitor took the position.
  state.sources[2] = { ...state.sources[2]!, displayId: '2779098405' }
  assert.deepEqual(effectiveSource(state), { kind: 'display', sourceId: 'screen:1:0', displayId: '2779098405' })
  assert.deepEqual(specOf(state.sources[0]!), { kind: 'window', sourceId: 'window:1:0' })
  assert.deepEqual(remoteSpecOf(state.sources[2]!), { kind: 'display', sourceId: 'screen:1:0', displayId: '2779098405' })
  assert.equal(sourcePhrase({ kind: 'window', sourceId: 'window:9:0' }, state), 'a window')
  assert.equal(sourcePhrase({ kind: 'media' }, { ...state, queue: withItem('video') }), '1 file')
})

test('what a receiver can take', () => {
  const { queue } = emptyAppState()
  const speaker = receiver('s', { capabilities: capabilities({ liveAudio: true, mediaAudio: true }) })
  const filesOnly = receiver('f', { capabilities: capabilities({ mediaVideo: true, mediaAudio: true }) })
  assert.deepEqual(fitFor(speaker, { kind: 'display', sourceId: 'x' }, queue), { ok: true, note: 'Sound only' })
  assert.equal(fitFor(filesOnly, { kind: 'window', sourceId: 'x' }, queue).ok, false)
  assert.equal(fitFor(filesOnly, { kind: 'audio' }, queue).ok, false)
  assert.equal(fitFor(filesOnly, { kind: 'media' }, queue).ok, true)
  assert.equal(fitFor(speaker, { kind: 'media' }, withItem('image')).ok, false)
  assert.equal(fitFor(speaker, { kind: 'media' }, withItem('video')).note, 'Sound only')
  const locked = receiver('l', { auth: 'unsupported', note: 'Only accepts Apple devices' })
  assert.deepEqual(fitFor(locked, { kind: 'audio' }, queue), { ok: false, note: 'Only accepts Apple devices' })
  assert.equal(describeReceiver(locked, fitFor(locked, null, queue), null), 'Google Cast · Only accepts Apple devices')
  assert.match(describeReceiver(receiver('p', { auth: 'pin' }), { ok: true }, { kind: 'audio' }), /Asks for a code$/)
})

test('receivers only Bluetooth heard of say so, and Bluetooth being off is mentioned while AirPlay is on', () => {
  const atv = receiver('Meeting room', { family: 'airplay', model: 'AppleTV3,2', source: 'bluetooth' })
  assert.equal(describeReceiver(atv, { ok: true }, { kind: 'audio' }), 'AppleTV3,2 · Found over Bluetooth')
  assert.equal(describeReceiver({ ...atv, auth: 'pin' }, { ok: true }, null), 'AppleTV3,2 · Asks for a code · Found over Bluetooth')
  // Found by mDNS or added by address as well: the label goes.
  for (const source of ['mdns', 'manual'] as const) assert.doesNotMatch(describeReceiver({ ...atv, source }, { ok: true }, null), /Bluetooth/)
  assert.equal(describeReceiver({ ...atv, online: false }, { ok: true }, null), 'Not reachable right now')
  const base = emptyAppState()
  assert.match(bluetoothNote({ ...base, bluetooth: 'off' }) ?? '', /^Bluetooth is off, so Apple TVs on other networks nearby can't be found\.$/)
  assert.equal(bluetoothNote({ ...base, bluetooth: 'off', settings: { ...base.settings, enableAirplay: false } }), null)
  for (const bluetooth of ['on', 'none', undefined] as const) assert.equal(bluetoothNote({ ...base, bluetooth }), null)
})

test('receivers are grouped and connected ones listed first', () => {
  const receivers = [
    receiver('TV 10'), receiver('TV 2'), receiver('Pair', { kind: 'group', capabilities: capabilities({ liveAudio: true }) }),
    receiver('Box', { online: false }), receiver('Busy'),
  ]
  const lists = groupReceivers({ receivers, sessions: [session('Gone', { startedAt: 2 }), session('Busy')] })
  assert.deepEqual(lists.connected.map(c => [c.session.receiverId, c.receiver?.name]), [['Busy', 'Busy'], ['Gone', undefined]])
  assert.deepEqual(lists.groups.map(g => [g.title, g.receivers.map(r => r.name)]), [['Screens', ['TV 2', 'TV 10']], ['Speakers', ['Pair']], ['Not reachable', ['Box']]])
  assert.equal(targetPhrase(lists), '2 devices')
  assert.equal(describeSession(session('a', { stats: { height: 1080, fps: 29.8, bitrateKbps: 4480 } })), 'Playing sound · 1080p · 30 fps · 4.5 Mbit/s')
})

test('dropped files interrupt only when they should', () => {
  const state = { ...emptyAppState(), sessions: [session('a')] }
  const media: AppState = { ...state, selectedSource: { kind: 'media' }, queue: { ...state.queue, playback: { state: 'playing', positionSec: 1, durationSec: 9, at: 1 } } }
  assert.equal(playOnDrop(state), true)
  assert.equal(playOnDrop(media), false)
  assert.equal(playOnDrop({ ...state, sessions: [] }), false)
})

const keyPress = (key: string, code: string, mods = ''): KeyPress =>
  ({ key, code, ctrlKey: mods.includes('c'), altKey: mods.includes('a'), shiftKey: mods.includes('s'), metaKey: mods.includes('m') })
const accelerator = (e: KeyPress): string | null => {
  const result = shortcutFrom(e, 'linux')
  return result && 'accelerator' in result ? result.accelerator : null
}
const problem = (e: KeyPress): string => {
  const result = shortcutFrom(e, 'linux')
  assert.ok(result && 'problem' in result, e.key)
  return result.problem
}

test('recorded shortcuts are accepted by the store', () => {
  const press = (key: string, code: string, mods = ''): string | null => accelerator(keyPress(key, code, mods))
  assert.equal(press('%', 'Digit5', 'cs'), 'CommandOrControl+Shift+5')
  assert.equal(press('f', 'KeyF', ''), null)
  assert.equal(press('F', 'KeyF', 's'), null)
  assert.equal(press('Control', 'ControlLeft', 'c'), null)
  assert.equal(press('F9', 'F9'), 'F9')
  for (const a of [press('%', 'Digit5', 'cs'), press('F9', 'F9'), press('ArrowUp', 'ArrowUp', 'ca'), press(' ', 'Space', 'c'), press('+', 'Equal', 'c'), press('k', 'KeyK', 'm'), press('Backspace', 'Backspace', 'ca'), press('PrintScreen', 'PrintScreen', 'c')]) {
    assert.ok(a && isValidShortcut(a), String(a))
  }
  assert.equal(shortcutLabel('CommandOrControl+Shift+F'), 'Ctrl + Shift + F')
})

test('the shortcut field says why it does not take a key', () => {
  for (const [key, code] of [[',', 'Comma'], ['-', 'Minus'], ['=', 'Equal']]) {
    assert.match(problem(keyPress(key, code, 'ca')), new RegExp(`^The key ${key} cannot be part`))
  }
  for (const key of ['CapsLock', 'Dead', 'Unidentified']) assert.match(problem(keyPress(key, '', 'c')), /^This key cannot/)
  assert.match(problem(keyPress('f', 'KeyF')), /^Hold Ctrl, Alt or Super as well/)
  assert.match(problem(keyPress('F', 'KeyF', 's')), /^Hold/)
  const windows = shortcutFrom(keyPress('f', 'KeyF'), 'win32')
  assert.ok(windows && 'problem' in windows && /the Windows key/.test(windows.problem))
  // More keys are to come.
  for (const key of ['Control', 'Shift', 'Alt', 'AltGraph', 'Meta', 'Super', 'OS']) assert.equal(shortcutFrom(keyPress(key, '', 'c')), null)
})

test('a shortcut never has fewer keys than were pressed', () => {
  // As WebKitGTK tells it: nothing in the event of J says that Super is held.
  for (const [key, code] of [['Super', 'OSLeft'], ['Meta', 'MetaLeft'], ['Meta', 'MetaRight'], ['OS', 'OSRight']]) {
    const held = new HeldKeys()
    held.down({ key, code })
    assert.equal(accelerator(held.with(keyPress('J', 'KeyJ', 's'))), 'Shift+Super+J')
    assert.equal(accelerator(held.with(keyPress('F9', 'F9', 's'))), 'Shift+Super+F9')
    held.up({ code })
    assert.equal(accelerator(held.with(keyPress('F9', 'F9', 's'))), 'Shift+F9')
    held.down({ key, code })
    held.clear()
    assert.equal(accelerator(held.with(keyPress('F9', 'F9', 's'))), 'Shift+F9')
  }
  const held = new HeldKeys()
  held.down({ key: 'AltGraph', code: 'AltRight' })
  assert.match(problem(held.with(keyPress('F9', 'F9'))), /^Alt Gr/)
  // The right Alt key of an American keyboard is an Alt key.
  held.clear()
  held.down({ key: 'Alt', code: 'AltRight' })
  assert.equal(accelerator(held.with(keyPress('F9', 'F9', 'a'))), 'Alt+F9')
})

test('a recorded letter is the one that the system finds under the same key', () => {
  const linux = (key: string, code: string, mods = 'ca'): string | null => accelerator(keyPress(key, code, mods))
  // German and French keyboards, also with Shift and Caps Lock.
  assert.equal(linux('y', 'KeyZ'), 'CommandOrControl+Alt+Y')
  assert.equal(linux('Z', 'KeyY'), 'CommandOrControl+Alt+Z')
  assert.equal(linux('Z', 'KeyY', 'sm'), 'Shift+Super+Z')
  assert.equal(linux('a', 'KeyQ'), 'CommandOrControl+Alt+A')
  assert.equal(linux('m', 'Semicolon'), 'CommandOrControl+Alt+M')
  assert.match(problem(keyPress(',', 'KeyM', 'ca')), /^The key ,/)
  assert.equal(linux('&', 'Digit1'), 'CommandOrControl+Alt+1')
  // Without Latin letters the place counts. A Turkish key without a dot is not the I.
  assert.equal(linux('й', 'KeyQ'), 'CommandOrControl+Alt+Q')
  assert.equal(linux('ζ', 'KeyZ'), 'CommandOrControl+Alt+Z')
  assert.equal(linux('ı', 'KeyI'), null)
  assert.equal(linux('i', 'Quote'), 'CommandOrControl+Alt+I')
  assert.equal(linux('İ', 'Quote', 'cs'), 'CommandOrControl+Shift+I')
  assert.equal(linux('Dead', 'KeyY'), null)

  // Windows has a number for each key, whatever character it makes.
  const windows = (key: string, code: string, keyCode: number, mods = 'ca'): string | null => {
    const result = shortcutFrom(new HeldKeys().with({ ...keyPress(key, code, mods), keyCode }), 'win32')
    return result && 'accelerator' in result ? result.accelerator : null
  }
  assert.equal(windows('y', 'KeyZ', 89), 'CommandOrControl+Alt+Y')
  assert.equal(windows('@', 'KeyQ', 81), 'CommandOrControl+Alt+Q')
  assert.equal(windows('Dead', 'KeyY', 89), 'CommandOrControl+Alt+Y')
  assert.equal(windows('&', 'Digit1', 49), 'CommandOrControl+Alt+1')
  assert.equal(windows('й', 'KeyQ', 81), 'CommandOrControl+Alt+Q')
  assert.equal(windows(',', 'KeyM', 188), null)
  assert.equal(windows('+', 'BracketRight', 187, 'c'), 'CommandOrControl+Plus')
  assert.equal(windows('Process', 'KeyJ', 229), 'CommandOrControl+Alt+J')
})

test('keys of the numeric pad are refused where they are others than those of the main block', () => {
  for (const [key, code] of [['7', 'Numpad7'], ['+', 'NumpadAdd'], ['Home', 'Numpad7'], ['Enter', 'NumpadEnter']]) {
    assert.match(problem(keyPress(key, code, 'ca')), /numeric pad/)
  }
  const add = shortcutFrom({ ...keyPress('+', 'NumpadAdd', 'c'), keyCode: 107 }, 'win32')
  assert.ok(add && 'problem' in add && /numeric pad/.test(add.problem))
  assert.deepEqual(shortcutFrom({ ...keyPress('Home', 'Numpad7', 'c'), keyCode: 36 }, 'win32'), { accelerator: 'CommandOrControl+Home' })
})

test('two shortcuts do not get the same keys', () => {
  const settings = { ...emptyAppState().settings, panelShortcut: 'Alt+J', stopShortcut: 'Alt+K' }
  assert.match(shortcutClash('Alt+J', 'stopShortcut', settings)!, /already open Farscreen/)
  assert.match(shortcutClash('Alt+K', 'panelShortcut', settings)!, /already stop sending/)
  // The same ones again are how somebody asks the desktop once more.
  assert.equal(shortcutClash('Alt+J', 'panelShortcut', settings), null)
})

test('Alt Gr is told from Ctrl and Alt', () => {
  const held = new HeldKeys()
  held.down({ key: 'AltGraph', code: 'AltRight' })
  assert.match(problem(held.with(keyPress('@', 'KeyQ', 'ca'))), /^Alt Gr/)
  // Windows says so for left Ctrl and Alt, too, when they make a character.
  const at = { ...keyPress('@', 'KeyQ', 'm'), keyCode: 81, getModifierState: (key: string) => key === 'AltGraph' }
  const result = shortcutFrom(new HeldKeys().with(at), 'win32')
  assert.ok(result && 'problem' in result && /^Alt Gr/.test(result.problem))
})

test('the extra screen asks before it disturbs anything that is being sent', () => {
  const tv = receiver('tv', { name: 'Living room' })
  const none = { receivers: [tv], sessions: [] }
  assert.equal(extendedDisplayWarning(none, true), null)
  assert.equal(extendedDisplayWarning({ receivers: [tv], sessions: [session('tv', { source: { kind: 'audio' } })] }, false), null)
  assert.equal(extendedDisplayWarning({ receivers: [tv], sessions: [session('tv', { state: 'error', source: { kind: 'display', sourceId: 'screen:1:0' } })] }, false), null)
  // Not only sessions of a display marked virtual: that mark depends on display ids that may be missing.
  const screen = { receivers: [tv], sessions: [session('tv', { source: { kind: 'display', sourceId: 'screen:1:0' } })] }
  assert.match(extendedDisplayWarning(screen, false)!, /Living room may stop/)
  assert.match(extendedDisplayWarning(screen, true)!, /Living room may restart/)
  const two = { receivers: [tv], sessions: [session('tv', { source: { kind: 'window', sourceId: 'window:5:0' } }), session('x', { state: 'connecting', source: { kind: 'display', sourceId: 'screen:0:0' } })] }
  assert.match(extendedDisplayWarning(two, false)!, /2 devices/)
})

test('the panel keeps the extra screen row short; the install instructions are on the settings page once', () => {
  const winget = 'Windows needs a display driver ... winget install --id VirtualDrivers.Virtual-Display-Driver -e'
  const missing = { driverInstalled: false, controllable: false, active: false, hint: winget }
  assert.doesNotMatch(extendedDisplayNote(missing, 'win32', false), /winget/)
  assert.equal(extendedDisplayNote(missing, 'win32', true), winget)
  // Exceptional states keep their hint everywhere.
  const off = { driverInstalled: true, controllable: true, active: false, hint: 'The Virtual Display Driver is switched off.' }
  assert.equal(extendedDisplayNote(off, 'win32', false), off.hint)
  const mac = { driverInstalled: false, controllable: false, active: false, hint: 'Available on Windows only.' }
  assert.equal(extendedDisplayNote(mac, 'darwin', false), mac.hint)
  assert.match(extendedDisplayNote({ driverInstalled: false, controllable: false, active: false }, 'win32', true), /virtual display driver/)
})

test('addresses break between their parts, never inside the port', () => {
  assert.deepEqual(addressParts('http://192.168.1.76:4811/'), ['http://', '192.168.1.76:4811/'])
  assert.deepEqual(addressParts('http://[fe80::1]:4747/remote?k=ab#x'), ['http://', '[fe80::1]:4747/', 'remote', '?k=ab', '#x'])
  assert.equal(addressParts('http://10.0.0.2:4747/a/b').join(''), 'http://10.0.0.2:4747/a/b')
  for (const part of addressParts('http://192.168.178.123:65535/')) assert.ok(!/^\d+\/?$/.test(part), part)
})

test('reachability is not claimed while the server is not running', () => {
  assert.equal(showReachable({ port: 0, firewallBlocked: false }), false)
  assert.equal(showReachable({ port: 4747, firewallBlocked: true }), false)
  assert.equal(showReachable({ port: 4747, firewallBlocked: false }), true)
  // Most firewalls there cannot be read, so nothing is promised.
  assert.equal(showReachable({ port: 4747, firewallBlocked: false }, 'linux'), false)
})

test('Linux: what the pages say about the system is true there, and Windows keeps its own words', () => {
  assert.equal(shortcutLabel('Super+Alt+K'), 'Windows + Alt + K')
  assert.equal(shortcutLabel('Super+Alt+K', 'win32'), 'Windows + Alt + K')
  assert.equal(shortcutLabel('Super+Alt+K', 'linux'), 'Super + Alt + K')
  const tv = receiver('tv', { name: 'Living room' })
  const screen = { receivers: [tv], sessions: [session('tv', { source: { kind: 'display', sourceId: 'screen:1:0' } })] }
  assert.match(extendedDisplayWarning(screen, true)!, /^Windows adds a screen/)
  for (const on of [true, false]) assert.doesNotMatch(extendedDisplayWarning(screen, on, 'linux')!, /Windows/)
  const none = { driverInstalled: false, controllable: false, active: false }
  for (const full of [true, false]) {
    for (const v of [none, { ...none, active: true }]) assert.doesNotMatch(extendedDisplayNote(v, 'linux', full), /Windows|driver/)
    assert.equal(extendedDisplayNote({ ...none, hint: 'An extra screen needs Wayland.' }, 'linux', full), 'An extra screen needs Wayland.')
  }
})

test('texts that name Windows are only shown where the platform was asked first', () => {
  const lines = ['parts.tsx', 'settings.tsx', 'sheets.tsx', 'panel.tsx', 'media.tsx'].flatMap(f => {
    const text = readFileSync(join(root, 'src/ui', f), 'utf8')
    return [...text.matchAll(/^.*Windows.*$/gm)].map(m => ({ f, line: m[0].trim(), before: text.slice(0, m.index) }))
  })
  // "Windows" as a heading means windows; every other place is behind a question about the platform.
  const named = lines.filter(l => !l.line.includes('<h3>Windows</h3>'))
  assert.ok(named.length >= 4)
  for (const { f, line, before } of named) {
    const block = before.slice(before.lastIndexOf('\nexport function ')) + line
    assert.match(block, /linux/, `${f}: ${line}`)
  }
})

test('Linux: the firewall commands open the port in use, and only a real port', () => {
  assert.deepEqual(firewallCommands(4751).map(c => c.command), [
    'sudo ufw allow 4751/tcp', 'sudo firewall-cmd --permanent --add-port=4751/tcp && sudo firewall-cmd --reload',
  ])
  for (const port of [0, -1, 65536, 4747.5, NaN]) assert.deepEqual(firewallCommands(port), [])
  assert.deepEqual(firewallCommands(4751, 'ufw').map(c => c.command), ['sudo ufw allow 4751/tcp'])
})

test('Linux: an update is announced, never said to install itself', () => {
  for (const status of ['unavailable', 'idle', 'checking', 'downloading', 'ready', 'error'] as const) {
    assert.doesNotMatch(linuxUpdateHelp({ status, version: '0.3.0' }, true), /[Dd]ownloading|when you quit|Restart|installer/)
  }
  assert.match(linuxUpdateHelp({ status: 'ready', version: '0.3.0' }, false), /^Farscreen 0\.3\.0 is available/)
  assert.match(linuxUpdateHelp({ status: 'ready', version: '0.3.0', restart: true }, false), /is installed\. Restart Farscreen/)
  assert.match(linuxUpdateHelp({ status: 'idle', checkedAt: 1e12 }, false), /up to date/)
  assert.equal(linuxUpdateHelp({ status: 'error', error: 'No connection.' }, false), 'No connection.')
  assert.equal(releasePage('0.3.0-alpha.1'), 'https://github.com/tomtomat0/farscreen/releases/tag/v0.3.0-alpha.1')
  for (const odd of [undefined, '', '../../evil', '1.2.3/../x', '1.2.3?x']) assert.equal(releasePage(odd), 'https://github.com/tomtomat0/farscreen/releases')
})

test('Wayland: sources that the desktop picks are described by what will happen', () => {
  const portal = (id: string, extra: Partial<CaptureSource> = {}): CaptureSource => ({ kind: 'display', sourceId: `screen:${id}`, name: id, thumbVersion: 0, ...extra })
  const state = { ...emptyAppState(), sources: [portal('portal')] }
  const chosen = effectiveSource(state)
  assert.deepEqual(chosen, { kind: 'display', sourceId: 'screen:portal' })
  assert.equal(portalSource(chosen), 'chosen')
  assert.equal(portalSource({ kind: 'display', sourceId: 'screen:0:0' }), null)
  assert.equal(portalSource({ kind: 'window', sourceId: 'screen:portal' }), null)
  assert.equal(sourcePhrase(chosen, state), 'a screen or window')
  assert.match(portalNote(chosen, state)!, /asks which one when sending starts/)
  // Something was chosen before: that is when the second entry appears.
  state.sources = [portal('portal'), portal('portal-new'), portal('portal-virtual', { virtual: true })]
  assert.equal(portalNote(chosen, state), 'The one you chose last time')
  assert.match(portalNote({ kind: 'display', sourceId: 'screen:portal-new' }, state)!, /asks which one/)
  assert.match(portalNote({ kind: 'display', sourceId: 'screen:portal-virtual' }, state)!, /exists only on the device/)
  assert.equal(portalNote({ kind: 'display', sourceId: 'screen:0:0' }, state), null)
  const connecting = session('tv', { state: 'connecting', source: chosen! })
  assert.match(describeSession(connecting), /desktop may ask/)
  assert.equal(describeSession(session('tv', { state: 'connecting' })), 'Connecting…')
  assert.match(portalNote(chosen, { ...state, sessions: [{ ...connecting, state: 'active' }] })!, /What you chose/)
})

test('Wayland: nobody is offered windows where the desktop shares only screens', () => {
  const portal = (id: string, name: string): CaptureSource => ({ kind: 'display', sourceId: `screen:${id}`, name, thumbVersion: 0 })
  const only = [portal('portal', 'Shared screen'), portal('portal-new', 'Choose another screen')]
  const state = { ...emptyAppState(), sources: only }
  assert.equal(portalChoice(only), 'screen')
  assert.equal(portalChoice([portal('portal', 'Shared screen or window')]), 'screen or window')
  // Also while the dialog for another one is open, and after it was cancelled.
  assert.equal(sourcePhrase({ kind: 'display', sourceId: 'screen:portal-new' }, state), 'a screen')
  assert.match(readFileSync(join(root, 'rust/crates/video/src/sources/linux.rs'), 'utf8'), new RegExp(`"${ONLY_SCREENS}"`))
})

test('Wayland: no dialog for phones is promised, as some desktops have none', () => {
  const state = emptyAppState()
  assert.doesNotMatch(remoteInputHelp(state), /desktop/)
  const sources: CaptureSource[] = [{ kind: 'display', sourceId: 'screen:portal', name: ONLY_SCREENS, thumbVersion: 0 }]
  assert.match(remoteInputHelp({ ...state, sources }), /If your desktop offers this, it asks first/)
})

test('Linux: a window that is minimised is not called gone', () => {
  const window = { kind: 'window', sourceId: 'window:9:0' } as const
  const state = { ...emptyAppState(), platform: 'linux' as const }
  // Some window managers hide it only from sight, and its capture goes on.
  assert.match(missingNote(window, { ...state, sessions: [session('tv', { source: window })] }), /minimised or on another workspace\. .* still show it live/)
  assert.match(missingNote(window, state), /closed, minimised or on another workspace/)
  assert.match(missingNote({ kind: 'display', sourceId: 'screen:9:0' }, state), /is gone/)
  assert.match(missingNote(window, { ...state, platform: 'win32' as const }), /is gone/)
})

test('Linux: nothing of the icons in the tray is cut off', () => {
  for (const style of ['mono-dark', 'active', 'active-dark']) {
    for (const size of [22, 48]) {
      const picture = drawMark(size, style, true)
      const alpha = (x: number, y: number): number => picture[(y * size + x) * 4 + 3]
      const edge = [...Array(size).keys()].flatMap(i => [alpha(i, 0), alpha(i, size - 1), alpha(0, i), alpha(size - 1, i)])
      assert.ok(edge.every(a => a < 128), `${style} ${size}: ${Math.max(...edge)}`)
    }
  }
})
