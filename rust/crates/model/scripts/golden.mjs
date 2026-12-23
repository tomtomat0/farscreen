/**
 * Writes tests/golden: JSON made by the TypeScript app, which the Rust tests must reproduce.
 *
 *   node scripts/golden.mjs           write the fixtures
 *   node scripts/golden.mjs --check   only compare, exit code 1 when they are out of date
 *
 * Samples are generated from the types themselves, so a new field or variant shows up in the
 * fixtures without anybody writing an example for it. Everything is built in memory.
 */
import { readFileSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const CRATE = dirname(dirname(fileURLToPath(import.meta.url)))
const ROOT = join(CRATE, '../../..')
const GOLDEN = join(CRATE, 'tests/golden')
const require = createRequire(join(ROOT, 'package.json'))

/** Everything the fixtures are made from. The Rust tests compare these hashes with the files. */
const SOURCES = [
  'src/shared/model.ts', 'src/shared/commands.ts', 'src/shared/engine.ts', 'src/shared/ipc.ts', 'src/shared/web.ts',
  'src/web/receiver/bye.ts', 'src/main/core/command-bus.ts', 'src/main/server/hub.ts', 'src/main/server/validate.ts', 'src/main/sessions/index.ts',
  'src/main/shell/index.ts', 'src/main/shell/settings.ts', 'src/main/shell/store.ts',
]

// ---- samples from the types -------------------------------------------------------------------

/** Exports of these files are mirrored; of engine.ts only what reaches the web pages. */
const MIRRORED = { model: null, commands: null, ipc: null, web: null, engine: ['RtcSignal'] }
const NOT_DATA = {
  UiBridge: 'functions of the preload script',
  EngineBridge: 'functions of the preload script',
  ClientToServer: 'either of two mirrored unions, told apart by the role of the connection',
  ServerToClient: 'either of two mirrored unions, told apart by the role of the connection',
}
/** `number` says nothing about its range. Properties that hold fractions or large values: */
const FRACTIONS = [
  'positionSec', 'durationSec', 'startSec', 'level', 'volume', 'dx', 'dy', 'underscanPercent', 'fps', 'bitrateKbps', 'rttMs',
]
const NOW = 1_766_000_000_123
const LARGE = { sizeBytes: 5_000_000_000, lastSeen: NOW, startedAt: NOW, at: NOW, checkedAt: NOW }

async function readTypes() {
  const { API, SymbolFlags, TypeFlags } = await import(pathToFileURL(require.resolve('typescript/unstable/sync')).href)
  const api = new API({ cwd: ROOT })
  try {
    const { checker, program } = api.updateSnapshot({ openProjects: [join(ROOT, 'tsconfig.json')] }).getProjects()[0]
    const is = (type, flag) => (type.flags & flag) !== 0
    const strings = {}
    const samples = {}
    const tags = {}
    let errorCodes = []

    const members = type => (type.isUnionType() ? [...type.getTypes()] : [type])
    const typeOf = symbol => checker.getTypeOfSymbol(symbol)
    /** The values of a union of string literals, null for any other type. */
    const literals = type => {
      const parts = members(type)
      return parts.every(p => is(p, TypeFlags.StringLiteral)) ? parts.map(p => p.value).sort() : null
    }

    function object(type) {
      const fields = checker.getPropertiesOfType(type).map(p => {
        const values = sample(typeOf(p), p.name)
        return [p.name, p.flags & SymbolFlags.Optional ? [undefined, ...values] : values]
      })
      // Every value of every field appears at least once. The first sample has no optional field,
      // the second has all of them.
      const count = Math.max(1, ...fields.map(([, values]) => values.length))
      return Array.from({ length: count }, (_, i) => Object.fromEntries(fields.map(([name, values]) => [name, values[i % values.length]])))
    }

    function sample(type, name) {
      if (name === 'errorCode') return errorCodes
      if (type.isUnionType()) {
        const all = members(type).filter(t => !is(t, TypeFlags.Undefined)).flatMap(t => sample(t, name))
        // Sorted because the compiler does not promise an order.
        const texts = [...new Set(all.map(v => JSON.stringify(v)))].sort()
        return texts.filter(t => t !== 'null').concat(texts.includes('null') ? ['null'] : []).map(t => JSON.parse(t))
      }
      if (is(type, TypeFlags.StringLiteral | TypeFlags.NumberLiteral | TypeFlags.BooleanLiteral)) return [type.value]
      if (is(type, TypeFlags.Null)) return [null]
      if (is(type, TypeFlags.String)) return name === 'name' ? ['name', 'Grün "\\\n \u{1f3b5}'] : [name]
      if (is(type, TypeFlags.Boolean)) return [false, true]
      if (is(type, TypeFlags.Number)) return FRACTIONS.includes(name) ? [7, 0.25, 12.345678901234567] : [LARGE[name] ?? 7]
      if (checker.isArrayType(type)) return [[], sample(checker.getTypeArguments(type)[0], name)]
      const [index] = checker.getIndexInfosOfType(type)
      if (index) return [{}, { key: sample(index.valueType, 'value')[0] }]
      if (is(type, TypeFlags.Object)) return object(type)
      throw new Error(`no sample for ${name}: ${checker.typeToString(type)}`)
    }

    for (const [file, only] of Object.entries(MIRRORED)) {
      const path = join(ROOT, 'src/shared', `${file}.ts`)
      const exports = checker.getExportsOfModule(checker.getSymbolAtLocation(program.getSourceFile(path)))
      const types = exports.filter(s => s.flags & (SymbolFlags.TypeAlias | SymbolFlags.Interface) && (!only || only.includes(s.name)))
      if (types.length === 0) throw new Error(`no types found in ${path}`)
      const codes = types.find(s => s.name === 'FarscreenErrorCode')
      if (codes) errorCodes = literals(checker.getDeclaredTypeOfSymbol(codes))
      for (const symbol of types) {
        const { name } = symbol
        if (NOT_DATA[name]) continue
        const type = checker.getDeclaredTypeOfSymbol(symbol)
        const values = literals(type)
        if (values) {
          strings[name] = values
          continue
        }
        samples[name] = sample(type, name)
        if (name === 'Settings') strings.SettingsKey = checker.getPropertiesOfType(type).map(p => p.name).sort()
        if (!type.isUnionType()) continue
        const tag = ['type', 't', 'kind'].find(t => members(type).every(m => checker.getPropertyOfType(m, t)))
        if (!tag) throw new Error(`${name} has no tag`)
        tags[name] = { tag, values: [...new Set(members(type).flatMap(m => literals(typeOf(checker.getPropertyOfType(m, tag)))))].sort() }
      }
    }
    return { strings, tags, samples }
  } finally {
    api.close()
  }
}

// ---- the TypeScript code itself ---------------------------------------------------------------

async function loadApp() {
  const { build } = require('esbuild')
  const entry = `
    export * as model from './src/shared/model.ts'
    export * as commands from './src/shared/commands.ts'
    export * as ipc from './src/shared/ipc.ts'
    export * as web from './src/shared/web.ts'
    export * as bye from './src/web/receiver/bye.ts'
    export * as settings from './src/main/shell/settings.ts'
    export { KEPT_ON_RESET } from './src/main/shell/store.ts'
    export * as validate from './src/main/server/validate.ts'
    export * as hub from './src/main/server/hub.ts'
    export { AppCommandBus } from './src/main/core/command-bus.ts'
    export { validSource } from './src/main/sessions/index.ts'
    export { DesktopShell } from './src/main/shell/index.ts'`
  // Stands in for Electron: every property is again something to call, construct or read.
  const stub = `
    const any = new Proxy(function () {}, {
      get: (_, key) => (typeof key === 'symbol' || key === 'then' ? undefined : any),
      apply: () => any, construct: () => any,
    })
    module.exports = any`
  const result = await build({
    stdin: { contents: entry, resolveDir: ROOT, loader: 'ts' },
    bundle: true, write: false, platform: 'node', format: 'cjs', logLevel: 'error',
    plugins: [{
      name: 'electron-stub',
      setup(b) {
        b.onResolve({ filter: /^electron$/ }, () => ({ path: 'electron', namespace: 'stub' }))
        b.onLoad({ filter: /.*/, namespace: 'stub' }, () => ({ contents: stub, loader: 'js' }))
      },
    }],
  })
  const module = { exports: {} }
  new Function('module', 'exports', 'require', result.outputFiles[0].text)(module, module.exports, require)
  return module.exports
}

const log = { debug() {}, info() {}, warn() {}, error() {}, child: () => log }

/** Characters on which JavaScript and Rust could disagree about white space or control codes. */
const ODD_CHARACTERS = [
  0x00, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x1c, 0x1f, 0x20, 0x7f, 0x80, 0x85, 0x9f, 0xa0, 0xad, 0x1680, 0x180e, 0x2000, 0x200a, 0x200b, 0x200c,
  0x200d, 0x200e, 0x200f, 0x2010, 0x2028, 0x2029, 0x202a, 0x202e, 0x202f, 0x205f, 0x2060, 0x2069, 0x206a, 0x3000, 0xfeff, 0x1f3b5,
].map(c => String.fromCodePoint(c))

// ---- constants and small functions --------------------------------------------------------------

function pureTables(app) {
  const { model, commands, ipc, web, bye, settings, validate } = app
  const constants = {}
  const functions = []
  for (const module of [model, commands, ipc, web, bye]) {
    for (const [name, value] of Object.entries(module)) {
      if (typeof value === 'function') functions.push(name)
      else constants[name] = value instanceof Set ? [...value] : value
    }
  }
  Object.assign(constants, { MAX_DEVICE_NAME: settings.MAX_DEVICE_NAME, KEPT_ON_RESET: app.KEPT_ON_RESET })

  const table = (inputs, fn) => inputs.map(input => ({ in: input, out: fn(input) }))
  const pairs = (a, b) => a.flatMap(x => b.map(y => [x, y]))
  const specs = [
    null, { kind: 'audio' }, { kind: 'media' }, { kind: 'display', sourceId: 'screen:0:0' }, { kind: 'display', sourceId: 'screen:0:0', displayId: '1' },
    { kind: 'display', sourceId: 'screen:1:0' }, { kind: 'window', sourceId: 'screen:0:0' }, { kind: 'window', sourceId: 'window:1:0' },
  ]
  const qualities = pairs(pairs(['auto', 'data-saver', 'balanced', 'sharp', 'max'], [0, 720, 1080, 1440, 2160]), [15, 30, 60])
    .map(([[quality, maxHeight], frameRate]) => ({ quality, maxHeight, frameRate }))
  const ids = [
    'screen:0:0', 'window:123456:1', 'screen:', 'window:a/b', 'display:0', 'screen:0:0 ', 'screen:0:0\n', ' screen:0', 'SCREEN:0', 'screen:ä',
    `window:${'a'.repeat(80)}`, `window:${'a'.repeat(81)}`, '', null, 5, ['screen:0'],
  ]
  return {
    constants,
    functions: functions.sort(),
    portalSource: table([
      ...specs,
      ...['screen:portal', 'screen:portal-new', 'screen:portal-virtual', 'screen:portal-other'].map(sourceId => ({ kind: 'display', sourceId })),
      { kind: 'window', sourceId: 'screen:portal' },
    ], s => model.portalSource(s)),
    sameSource: table(pairs(specs, specs), ([a, b]) => model.sameSource(a, b)),
    resolveQuality: table(qualities, model.resolveQuality),
    isInputCommand: table([...commands.REMOTE_ALLOWED, 'app.quit', 'settings.update'], commands.isInputCommand),
    isSourceId: table(ids, validate.isSourceId),
    cleanName: table([
      'TV', '', '   ', ' A\u202e\nB ', 'x'.repeat(100), '\u{1f3b5}'.repeat(60), `${'x'.repeat(47)} y`, 'e\u0301',
      ...ODD_CHARACTERS.flatMap(c => [`a${c}b`, `${c}a${c}${c}`, c]),
    ], name => validate.cleanName(name, 'Fallback')),
    validSource: table([
      ...ids.map(sourceId => ({ kind: 'display', sourceId })), ...ids.map(sourceId => ({ kind: 'window', sourceId })),
      ...['1', '', 'a b', 'a.b:c-d_e', 'x'.repeat(64), 'x'.repeat(65), 'ä', 5, null].map(displayId => ({ kind: 'display', sourceId: 'screen:0:0', displayId })),
      { kind: 'display', sourceId: `screen:${'x'.repeat(193)}` }, { kind: 'display', sourceId: `screen:${'x'.repeat(194)}` },
      { kind: 'display', sourceId: `screen:${'\u{1f3b5}'.repeat(96)}` }, { kind: 'display', sourceId: `screen:${'\u{1f3b5}'.repeat(97)}` },
      { kind: 'window', sourceId: 'window:1:0', displayId: '1' }, { kind: 'audio', sourceId: 'x' }, { kind: 'media' }, { kind: 'camera' }, {}, [], null, 'audio', 0,
    ], app.validSource),
  }
}

// ---- settings ---------------------------------------------------------------------------------

const JUNK = [null, true, false, '', 'x', 0, 1, -1, 1.5, 30, 1e21, -0.04, [], [1], {}]

function settingsTables(app) {
  const { DEFAULT_SETTINGS } = app.model
  const { applySettings, rejectedKeys, normaliseSettings, changedKeys, isValidShortcut } = app.settings
  const other = normaliseSettings({
    deviceName: 'Studio', quality: 'sharp', frameRate: 60, maxHeight: 1440, underscanPercent: 2.5, serverPort: 4811, remoteEnabled: false,
    remoteInputEnabled: true, launchAtLogin: true, theme: 'dark', panelShortcut: '', stopShortcut: 'Ctrl+Alt+S',
  })

  let update
  new app.DesktopShell({
    app: { distDir: '', dev: false }, log, state: { provide() {} }, notices: {}, http: {},
    store: { getValue: (_key, fallback) => fallback, updateSettings() {} },
    bus: { register: (type, handler) => type === 'settings.update' && (update = handler) },
  })
  const refusal = patch => {
    try {
      update({ type: 'settings.update', patch })
      return null
    } catch (err) {
      return { code: err.code, message: err.message }
    }
  }

  const shortcuts = [
    'CommandOrControl+Shift+F', 'Alt+F4', 'F9', 'F1', 'F24', 'F25', 'F0', 'F01', 'F', 'Ctrl+Plus', 'MediaStop', 'mediaplaypause', 'VolumeUp', 'Ctrl+VolumeUp',
    'Ctrl+Alt+numadd', 'Ctrl+num5', 'Ctrl+num10', 'num5', 'Ctrl+numx', '', '+', 'Shift+A', 'Shift+F5', 'Shift+MediaStop', 'Ctrl', 'Ctrl+', 'Ctrl++', 'Ctrl+,', 'Ctrl+~', 'Ctrl+!',
    'Ctrl+*', 'Ctrl+Ctrl+A', 'Ctrl+Control+A', 'ctrl + a', '\u00a0Ctrl\u00a0+\ufeffA', 'Ctrl+\u0085A', 'Ctrl+Banana', 'A+B', 'A', 'Ctrl+ä', 'Ctrl+\u212a', 'Ctrl+AB', 'Meta+Space',
    'AltGr+Tab', 'Super+Esc', 'Option+Return', 'Cmd+PrintScreen', 'CmdOrCtrl+F13', 'Ctrl+\u{1f3b5}',
  ]
  const values = {
    deviceName: [
      'Desk', '  Desk  ', 'a\r\n\tb', 'x'.repeat(62), 'x'.repeat(63), 'x'.repeat(64), `${'x'.repeat(62)} yz`, '\u{1f3b5}'.repeat(70),
      ...ODD_CHARACTERS.flatMap(c => [`${c}a${c}b${c}`, c]),
    ],
    quality: ['auto', 'data-saver', 'balanced', 'sharp', 'max', 'Auto'],
    frameRate: [15, 30, 60, '30', 24],
    maxHeight: [0, 720, 1080, 1440, 2160, 480],
    underscanPercent: [0, 10, 10.01, 2.5, 2.55, 2.25, 0.05, 0.049, 0.04999999999999999, 9.95, 3.3333, -5, 1e300, 1e-9],
    serverPort: [0, 1023, 1024, 4747, 65535, 65536, 4747.5, '4747'],
    theme: ['system', 'light', 'dark', 'blue'],
    panelShortcut: ['', ' ', ' F9 ', 'Shift+A', 'Ctrl+Alt+F', '\ufeffF9\ufeff'],
    stopShortcut: ['', 'x', 'F10'],
  }
  const patches = [
    null, {}, [], 'x', 5, ['quality'], other, { unknown: 1, quality: 'max' }, { serverPort: 1, panelShortcut: 'A', quality: 'max' },
    { serverPort: 1, sendAudio: null }, { sendAudio: null, theme: 'dark' }, { theme: 'x', quality: 'x', deviceName: 5 },
    ...Object.keys(DEFAULT_SETTINGS).flatMap(key => [...JUNK, ...(values[key] ?? [])].map(value => ({ [key]: value }))),
  ]
  const changes = (before, after) => Object.fromEntries(changedKeys(before, after).map(key => [key, after[key]]))
  return {
    other,
    reset: { ...DEFAULT_SETTINGS, ...Object.fromEntries(app.KEPT_ON_RESET.map(key => [key, other[key]])) },
    changedKeys: [
      { a: DEFAULT_SETTINGS, b: other, out: changedKeys(DEFAULT_SETTINGS, other) },
      { a: other, b: other, out: changedKeys(other, other) },
    ],
    isValidShortcut: shortcuts.map(s => ({ in: s, out: isValidShortcut(s) })),
    // `defaults` and `other`: what the patch changes in either. Empty results are left out.
    patches: patches.map(patch => {
      const row = { patch }
      const add = (name, value) => {
        if (value && Object.keys(value).length > 0) row[name] = value
      }
      add('defaults', changes(DEFAULT_SETTINGS, applySettings(DEFAULT_SETTINGS, patch)))
      add('other', changes(other, applySettings(other, patch)))
      add('rejected', rejectedKeys(patch))
      add('refusal', refusal(patch))
      return row
    }),
  }
}

// ---- messages from phones and web pages -----------------------------------------------------------

const GONE = Symbol('field removed')
const WRONG = [GONE, null, '', 'x', 0, -1, 1.5, 1e9, true, [], {}, 'a\u0001b']

/** `message` with every field, at every depth, replaced by each wrong value in turn. */
function spoilt(message) {
  return Object.keys(message).flatMap(key => {
    const inner = message[key]
    const replaced = [...WRONG, ...(inner && typeof inner === 'object' && !Array.isArray(inner) ? spoilt(inner) : [])]
    return replaced.map(value => {
      const copy = { ...message, [key]: value }
      if (value === GONE) delete copy[key]
      return copy
    })
  })
}

function messageCases({ commands: { REMOTE_ALLOWED, REMOTE_KEYS } }) {
  const note = '\u{1f3b5}'
  const each = (base, key, values) => values.map(value => ({ ...base, [key]: value }))

  const receiverHello = {
    t: 'hello', role: 'receiver', v: 1, deviceId: 'device-0123456789abcdef', name: 'Living room', userAgent: 'Mozilla/5.0',
    caps: { webrtc: true, mse: false, rtcVideoCodecs: ['video/H264', 'video/vp8'], playable: ['video/mp4'], screenWidth: 1920, screenHeight: 1080 },
  }
  const remoteHello = { t: 'hello', role: 'remote', v: 1, key: 'secret', code: '123-456', name: 'Phone' }
  const caps = extra => ({ ...receiverHello, caps: { ...receiverHello.caps, ...extra } })

  const signals = [
    { type: 'offer', sdp: 'v=0' }, { type: 'answer', sdp: 'v=0' }, { type: 'end-of-candidates' },
    { type: 'candidate', candidate: 'candidate:1', sdpMid: '0', sdpMLineIndex: 0 },
  ]
  const signal = s => ({ t: 'rtc.signal', sessionId: 's1', signal: s })
  const playing = { t: 'media.state', sessionId: 's1', state: 'playing', positionSec: 1.25, durationSec: 60, error: 'no' }
  const receiver = [
    { t: 'rename', name: 'Kitchen' }, ...signals.map(signal), { t: 'rtc.state', sessionId: 's1', state: 'connected' }, playing,
    { t: 'volume', level: 0.5, muted: false }, { t: 'leave', sessionId: 's1' }, { t: 'pong' },
  ]

  const sources = [
    { kind: 'display', sourceId: 'screen:0:0', displayId: '1' }, { kind: 'window', sourceId: 'window:1:0' }, { kind: 'audio' }, { kind: 'media' },
  ]
  const args = {
    'source.select': sources.map(source => ({ source })),
    'receiver.connect': [{ receiverId: 'r' }, { receiverId: 'r', source: sources[1] }],
    'receiver.disconnect': [{ receiverId: 'r' }],
    'receiver.setVolume': [{ receiverId: 'r', level: 0.25 }],
    'receiver.setMuted': [{ receiverId: 'r', muted: true }],
    'session.pause': [{ receiverId: 'r' }],
    'session.resume': [{ receiverId: 'r' }],
    'media.remove': [{ itemId: 'i' }],
    'media.move': [{ itemId: 'i', toIndex: 3 }],
    'media.play': [{}, { itemId: 'i' }],
    'media.seek': [{ positionSec: 12.5 }],
    'media.setRepeat': [{ repeat: 'all' }],
    'media.setShuffle': [{ shuffle: true }],
    'media.setSubtitle': [{ subtitleId: 's' }, { subtitleId: null }],
    'input.pointerMove': [{ dx: 1.5, dy: -2 }],
    'input.pointerButton': [{ button: 'left', action: 'click' }],
    'input.scroll': [{ dx: 0, dy: 120 }],
    'input.text': [{ text: 'h\u00e9llo\n' }],
    'input.key': [{ key: 'Enter' }, { key: 'F5', modifiers: ['ctrl', 'shift'] }],
  }
  const wrap = command => ({ t: 'command', id: 7, command })
  const commands = [...REMOTE_ALLOWED].flatMap(type => (args[type] ?? [{}]).map(a => ({ type, ...a })))
  const of = type => commands.find(c => c.type === type)
  const previews = sourceIds => ({ t: 'previews', sourceIds })
  const key = (name, modifiers) => wrap({ type: 'input.key', key: name, ...(modifiers && { modifiers }) })

  const raw = [
    '', 'null', '[]', '5', '"hello"', '{', '{}', '{"t":5}', '{"t":"nope"}', '{"t":"command"}', '{"t":"command","id":-1}', '{"t":"command","id":1.5}',
    '\ufeff{"t":"pong"}',
    // Written in unusual ways, but plain numbers and keys for JSON.parse.
    '{"t":"command","id":1e2,"command":{"type":"media.move","itemId":"i","toIndex":3.0}}',
    '{"t":"command","id":9007199254740991,"command":{"type":"media.clear"}}',
    '{"t":"command","id":9007199254740992,"command":{"type":"media.clear"}}',
    '{"t":"command","id":9007199254740993,"command":{"type":"nope"}}',
    '{"t":"command","id":-0,"command":{"type":"media.seek","positionSec":-0.0}}',
    '{"t":"command","id":1,"id":2,"command":{"type":"media.clear"}}',
    '{"t":"command","id":1,"command":{"type":"input.scroll","dx":-0,"dy":5e-7}}',
    ' {"t" : "pong", "\\u0065xtra":1}\n',
  ]
  return {
    hello: [
      receiverHello, remoteHello, ...spoilt(receiverHello), ...spoilt(remoteHello), ...receiver, ...raw,
      ...each(receiverHello, 'deviceId', ['a'.repeat(15), 'a'.repeat(16), 'a'.repeat(64), 'a'.repeat(65), `${'a'.repeat(20)}\n`, 'ä'.repeat(20)]),
      ...each(receiverHello, 'name', ['n'.repeat(400), 'n'.repeat(401), note.repeat(200), note.repeat(201), ' \u202e ', 'A\u202e\nB']),
      ...each(receiverHello, 'userAgent', ['u'.repeat(4000), 'u'.repeat(4001), note.repeat(400)]),
      ...each(receiverHello, 'v', [0, 1e6, 1e6 + 1]),
      ...[
        { playable: Array(64).fill('x') }, { playable: Array(65).fill('x') }, { playable: ['x'.repeat(120)] }, { playable: ['x'.repeat(121)] },
        { rtcVideoCodecs: ['VIDEO/H264', 5] }, { rtcVideoCodecs: ['VIDEO/ÄÖ\u0130\u03a3'] },
      ].map(caps),
      ...[0.5, 1.5, 2.49, 1279.5, 32768, 32768.1, -0.2].map(screenWidth => caps({ screenWidth })),
      ...each(remoteHello, 'code', ['12 34-56', '1\u00a02\ufeff3\u0085', '1'.repeat(32), '1'.repeat(33)]),
      ...each(remoteHello, 'key', ['k'.repeat(200), 'k'.repeat(201)]),
      { ...receiverHello, extra: 1 }, { ...remoteHello, role: 'admin' }, { t: 'hello', role: 'remote', v: 1, name: '' },
    ],
    receiver: [
      ...receiver, ...receiver.flatMap(spoilt), receiverHello, wrap(of('media.clear')), ...raw,
      ...each(playing, 'state', ['idle', 'loading', 'playing', 'paused', 'buffering', 'ended', 'error']),
      ...each(playing, 'error', ['a\n\t\nb', 'e'.repeat(300), 'e'.repeat(301), 'e'.repeat(1000), 'e'.repeat(1001), note.repeat(200), '\u0085\ufeff']),
      ...each(playing, 'durationSec', [1e7, 1e7 + 1]),
      ...each({ t: 'leave' }, 'sessionId', ['s'.repeat(200), 's'.repeat(201), note.repeat(100), note.repeat(101), 'a\u007fb', 'a\u0085b']),
      ...each({ t: 'rtc.state', sessionId: 's1' }, 'state', ['connecting', 'connected', 'disconnected', 'failed', 'closed']),
      ...each(signals[0], 'sdp', ['v'.repeat(200_000), 'v'.repeat(200_001)]).map(signal),
      ...each(signals[3], 'candidate', ['c'.repeat(2048), 'c'.repeat(2049)]).map(signal),
      ...each(signals[3], 'sdpMid', ['m'.repeat(64), 'm'.repeat(65)]).map(signal),
      ...each(signals[3], 'sdpMLineIndex', [64, 65]).map(signal),
      { t: 'pong', extra: { a: 1 } },
    ],
    remote: [
      ...commands.map(wrap), ...spoilt(wrap(of('media.clear'))),
      ...commands.flatMap(c => spoilt(c).filter(({ type }) => type === c.type)).map(wrap), remoteHello, ...raw, { t: 'pong' },
      ...spoilt(previews([])), previews(['screen:0:0', 'window:1:0', 'screen:0:0']), previews(['x']),
      previews(Array(12).fill('screen:0:0')), previews(Array(13).fill('screen:0:0')),
      ...['app.quit', 'media.add', 'settings.update', 'receiver.addByAddress', '__proto__', 'constructor', 'x'.repeat(65)].map(type => wrap({ type })),
      ...[
        ...each(of('input.text'), 'text', ['t'.repeat(2000), 't'.repeat(2001), note.repeat(1000), note.repeat(1001)]),
        ...each(of('media.move'), 'toIndex', [1e6, 1e6 + 1]),
        ...each(of('media.seek'), 'positionSec', [1e7, 1e7 + 1, 0.1 + 0.2]),
        ...each(of('input.pointerMove'), 'dx', [5000, 5000.5, -5000, -5000.5]),
        ...each(of('receiver.setVolume'), 'level', [0, 1, 1.0000001]),
        ...each(of('media.setRepeat'), 'repeat', ['off', 'all', 'one']),
        ...each(sources[0], 'displayId', ['1', 'a b', 'x'.repeat(64), 'x'.repeat(65), 'a.b:c-d_e', 5]).map(source => ({ type: 'source.select', source })),
        ...['left', 'right', 'middle', 'back'].map(button => ({ type: 'input.pointerButton', button, action: 'down' })),
        ...['click', 'double', 'down', 'up', 'tap'].map(action => ({ type: 'input.pointerButton', button: 'left', action })),
        { type: 'media.clear', extra: 1 },
      ].map(wrap),
      ...REMOTE_KEYS.map(name => key(name)),
      ...[[], ['ctrl', 'alt', 'shift', 'meta'], ['ctrl', 'ctrl'], ['ctrl', 'alt', 'shift', 'meta', 'ctrl'], ['Ctrl']].map(modifiers => key('F11', modifiers)),
    ],
  }
}

function messageTables(app) {
  const { parseHello, parseReceiverMessage, parseRemoteMessage } = app.validate
  const cases = messageCases(app)

  const hub = Object.values(app.hub).find(v => typeof v === 'function' && v.prototype?.receive)
  if (!hub) throw new Error('the hub has no receive method any more')
  /** What the hub tells the phone about a command it cannot use, by reason. */
  const replies = {}
  const collect = ({ reason, commandId }, text) => {
    const sent = []
    const client = { role: 'remote', invalid: 0, missedPings: 0, send: m => sent.push(m), close() {}, deliver() {} }
    hub.prototype.receive.call({ log, limits: { maxInvalid: 5 } }, client, text)
    if ((commandId === undefined) !== (sent.length === 0)) throw new Error(`unexpected reply to ${text}`)
    if (sent.length > 0) replies[reason] = { ...sent[0], id: 0 }
  }

  /** Rows without `out` come back unchanged; inputs given as text are not what JSON.stringify writes. */
  const run = (parse, inputs, onError) => {
    const texts = new Map(inputs.map(input => (typeof input === 'string' ? [input, { text: input }] : [JSON.stringify(input), { in: input }])))
    return [...texts].map(([text, row]) => {
      const result = parse(text)
      if (!result.ok) {
        onError?.(result, text)
        return { ...row, error: result.reason, commandId: result.commandId }
      }
      return JSON.stringify(result.message) === text ? row : { ...row, out: result.message }
    })
  }
  return {
    hello: run(parseHello, cases.hello),
    receiver: run(parseReceiverMessage, cases.receiver),
    remote: run(parseRemoteMessage, cases.remote, collect),
    replies,
  }
}

/** What the command bus answers before any handler runs. A handler that is reached gives null. */
async function busTables(app, types) {
  const settings = { ...app.model.DEFAULT_SETTINGS }
  const bus = new app.AppCommandBus(log, () => settings)
  let reached = false
  for (const type of types) bus.register(type, () => void (reached = true))
  const ask = async (command, origin) => {
    reached = false
    const result = await bus.execute(command, origin)
    return reached ? null : result
  }
  const remote = []
  for (const [remoteEnabled, remoteInputEnabled] of [[true, true], [true, false], [false, true]]) {
    Object.assign(settings, { remoteEnabled, remoteInputEnabled })
    for (const type of types) remote.push({ type, remoteEnabled, remoteInputEnabled, out: await ask({ type }, 'remote') })
  }
  const malformed = []
  for (const command of [null, 5, 'app.quit', [], {}, { type: 5 }, { type: 'nope' }]) malformed.push({ in: command, out: await ask(command, 'panel') })
  return { remote, malformed }
}

// ---- output -----------------------------------------------------------------------------------

/** One array element or object field per line down to `depth`, so that diffs stay readable. */
function print(value, depth, indent = '') {
  if (depth === 0 || value === null || typeof value !== 'object' || Object.keys(value).length === 0) return JSON.stringify(value)
  const inner = `${indent}  `
  const rows = Array.isArray(value)
    ? value.map(v => inner + print(v, depth - 1, inner))
    : Object.entries(value).map(([k, v]) => `${inner}${JSON.stringify(k)}: ${print(v, depth - 1, inner)}`)
  const [open, close] = Array.isArray(value) ? '[]' : '{}'
  return `${open}\n${rows.join(',\n')}\n${indent}${close}`
}

/**
 * Limits need long texts: a run of one character is written as «c*count» and undone by the tests.
 * Characters an editor would not show are written as escapes.
 */
const tidy = text => text
  .replace(/([^\\"\s])\1{39,}/gu, (run, char) => `«${char}*${run.length / char.length}»`)
  .replace(/[\u007f-\u00a0\u00ad\u1680\u180e\u2000-\u206f\u3000\ufeff]/g, char => `\\u${char.charCodeAt(0).toString(16).padStart(4, '0')}`)

/** FNV-1a, 64 bit: short enough to repeat in the tests without a crate for it. */
function hash(text) {
  let h = 0xcbf29ce484222325n
  for (const byte of Buffer.from(text)) h = ((h ^ BigInt(byte)) * 0x100000001b3n) & 0xffffffffffffffffn
  return h.toString(16).padStart(16, '0')
}

const readLf = path => readFileSync(path, 'utf8').replaceAll('\r\n', '\n')

const { strings, tags, samples } = await readTypes()
const app = await loadApp()
const files = {
  'names.json': print({ strings, tags }, 2),
  'samples.json': print(samples, 2),
  'pure.json': print(pureTables(app), 2),
  'settings.json': print(settingsTables(app), 2),
  'messages.json': print(messageTables(app), 2),
  'bus.json': print(await busTables(app, strings.CommandType), 2),
  'sources.json': print(Object.fromEntries(SOURCES.map(path => [path, hash(readLf(join(ROOT, path)))])), 1),
}
for (const [name, text] of Object.entries(files)) {
  const path = join(GOLDEN, name)
  const content = `${tidy(text)}\n`
  if (!process.argv.includes('--check')) {
    writeFileSync(path, content)
    continue
  }
  let before = ''
  try {
    before = readLf(path)
  } catch {
    // a new file
  }
  if (before !== content) {
    console.error(`${name} is out of date: run node scripts/golden.mjs`)
    process.exitCode = 1
  }
}
