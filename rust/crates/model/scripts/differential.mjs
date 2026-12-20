/**
 * Makes random and damaged messages with the answers of the TypeScript code, to compare with Rust:
 *
 *   node scripts/differential.mjs <cases.jsonl> [count]
 *   CASES=<cases.jsonl> cargo test -p farscreen-model --test differential -- --ignored
 *
 * Not part of the normal tests: it needs node_modules, and 400,000 cases are 140 MB. Run it after a
 * change to validate.rs, json.rs or settings.rs. The same count gives the same cases.
 */
import { writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const [OUT, N = '400000'] = process.argv.slice(2)
if (!OUT) throw new Error('usage: node scripts/differential.mjs <cases.jsonl> [count]')
const ROOT = join(dirname(fileURLToPath(import.meta.url)), '../../../..')
const { build } = createRequire(join(ROOT, 'package.json'))('esbuild')
const stub = `const any = new Proxy(function () {}, { get: (_, key) => (typeof key === 'symbol' || key === 'then' ? undefined : any), apply: () => any, construct: () => any }); module.exports = any`
const r = await build({
  stdin: { contents: `export * as settings from './src/main/shell/settings.ts'
export * as validate from './src/main/server/validate.ts'
export { REMOTE_ALLOWED, REMOTE_KEYS } from './src/shared/commands.ts'
export { DEFAULT_SETTINGS } from './src/shared/model.ts'
export { validSource } from './src/main/sessions/index.ts'`, resolveDir: ROOT, loader: 'ts' },
  bundle: true, write: false, platform: 'node', format: 'cjs', logLevel: 'error',
  plugins: [{ name: 's', setup(b) { b.onResolve({ filter: /^electron$/ }, () => ({ path: 'electron', namespace: 'stub' })); b.onLoad({ filter: /.*/, namespace: 'stub' }, () => ({ contents: stub, loader: 'js' })) } }],
})
const m = { exports: {} }
new Function('module', 'exports', 'require', r.outputFiles[0].text)(m, m.exports, createRequire(import.meta.url))
const { settings, validate, REMOTE_ALLOWED, REMOTE_KEYS, DEFAULT_SETTINGS, validSource } = m.exports
let seed = 12345
const rnd = () => { seed = (seed + 0x6d2b79f5) | 0; let t = Math.imul(seed ^ (seed >>> 15), 1 | seed); t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t; return ((t ^ (t >>> 14)) >>> 0) / 4294967296 }
const pick = a => a[Math.floor(rnd() * a.length)]
const RAW = ['0', '-0', '-0.0', '1', '1.0', '1E0', '10e-1', '0.5', '1e2', '1E+2', '5e-324', '1e-400', '2.5', '-2.5', '0.49999999999999994', '1.7976931348623157e308', '1e400', '-1e400', '9007199254740991', '9007199254740992', '9007199254740993', '9007199254740991.0', '18446744073709551615', '18446744073709551616', '123456789012345678901234567890', '-1', '10000000', '10000000.000000001', '10000001', '1.0000000000000002', '1.00000000000000000001', '0.99999999999999999999', '32768', '32767.5', '1000000', '1000001', '64', '64.00000000000000000001', '65', '65535', '65535.0', '65536', '1023', '1024', '4747', '15', '30.0', '3e1', '60', '1080', '9.95', '0.05', '0.15', '10.04', '-0.04', '-5000', '-5000.0000000000001', '5000', 'null', 'true', 'false', '""', '"1"', '[]', '{}', '[[]]', '01', '1.', '.5', '+1', 'NaN', 'Infinity', '0x1', '"\\ud83c"', '"\\udfb5\\ud83c"', '"a\\u0000b"', '"\\u212a"', '"\\/"', '"\\x41"', '"\t"']
const ODD = [0, 9, 10, 11, 12, 13, 0x1c, 0x1f, 0x20, 0x20, 0x7f, 0x80, 0x85, 0x9f, 0xa0, 0xad, 0x1680, 0x180e, 0x2000, 0x200a, 0x200b, 0x200c, 0x200d, 0x200e, 0x200f, 0x2028, 0x2029, 0x202a, 0x202e, 0x202f, 0x205f, 0x2060, 0x2064, 0x2065, 0x2069, 0x206a, 0x3000, 0xfeff, 0x1f3b5, 0x212a, 0x130, 0x17f, 0x3a3, 0x3c2, 0x41, 0x61, 0x2b, 0x2d, 0xd83c, 0xdfb5, 0xfffd, 0xffff, 0x10ffff, 0x301, 0x22, 0x5c, 0x2f]
const str = () => { let s = ''; const n = pick([0, 1, 2, 3, 5, 12]); for (let i = 0; i < n; i++) s += String.fromCodePoint(pick(ODD)); if (rnd() < .12) s += pick(['x', '🎵', ' ', 'ü', '\u0000']).repeat(pick([23, 24, 31, 32, 47, 48, 49, 62, 63, 64, 65, 100, 150, 199, 200, 201, 299, 300, 301, 400, 401])); if (rnd() < .3) s = 'abc' + s; if (rnd() < .3) s += 'xyz'; return s }
class Raw { constructor(t) { this.t = t } }
const stringify = v => v instanceof Raw ? v.t : Array.isArray(v) ? '[' + v.map(stringify).join(',') + ']' : v && typeof v === 'object' ? '{' + Object.entries(v).filter(([, x]) => x !== undefined).map(([k, x]) => JSON.stringify(k) + ':' + stringify(x)).join(',') + '}' : JSON.stringify(v) ?? 'null'
const src = () => pick([{ kind: 'display', sourceId: 'screen:1:0', displayId: '12' }, { kind: 'window', sourceId: 'window:5:0' }, { kind: 'audio' }, { kind: 'media' }, { kind: 'display', sourceId: 'screen:' + 'a'.repeat(pick([80, 81, 193, 194])), displayId: pick(['a b', 'x'.repeat(64), 'x'.repeat(65), 'ä', 'a\n', '', null, 3]) }])
const caps = () => ({ webrtc: true, mse: false, rtcVideoCodecs: ['video/H264', 'ΑΣ', 'İK', str()], playable: ['video/mp4', str()], screenWidth: pick([1920, .5, 1.5, 2.5, 32768]), screenHeight: 1080.49 })
const cmd = () => { const type = pick([...REMOTE_ALLOWED, 'settings.update', 'app.quit', 'nope']); return { type, receiverId: 'cast:1', source: src(), level: rnd(), muted: true, itemId: 'abc', toIndex: 3, positionSec: rnd() * 1000, repeat: 'all', shuffle: false, subtitleId: pick([null, 's1']), dx: rnd() * 10, dy: -3, button: 'left', action: 'click', text: str(), key: pick(REMOTE_KEYS), modifiers: pick([undefined, [], ['ctrl', 'ctrl'], ['ctrl', 'alt', 'shift', 'meta'], ['ctrl', 'ctrl', 'ctrl', 'ctrl', 'ctrl']]) } }
const base = {
  hello: () => pick([{ t: 'hello', role: 'receiver', v: 3, deviceId: 'A'.repeat(pick([15, 16, 64, 65])), name: str(), userAgent: str(), caps: caps() }, { t: 'hello', role: 'remote', v: 3, name: str(), key: pick([undefined, null, str()]), code: pick([undefined, null, '123 456', '12\u2003-3\u00854\ufeff', str()]) }]),
  receiver: () => pick([{ t: 'rename', name: str() }, { t: 'rtc.signal', sessionId: 's', signal: pick([{ type: 'offer', sdp: str() }, { type: 'answer', sdp: '' }, { type: 'end-of-candidates' }, { type: 'candidate', candidate: str(), sdpMid: pick([undefined, null, '0']), sdpMLineIndex: pick([undefined, null, 0]) }]) }, { t: 'rtc.state', sessionId: str(), state: pick(['connecting', 'connected', 'disconnected', 'failed', 'closed']) }, { t: 'media.state', sessionId: 'm', state: pick(['idle', 'loading', 'playing', 'paused', 'buffering', 'ended', 'error']), positionSec: rnd() * 100, durationSec: pick([undefined, null, 5]), error: pick([undefined, null, str()]) }, { t: 'volume', level: rnd(), muted: true }, { t: 'leave', sessionId: str() }, { t: 'pong' }, { t: 'hello' }, { t: 'command', id: 3 }]),
  remote: () => pick([{ t: 'command', id: Math.floor(rnd() * 1000), command: cmd() }, { t: 'command', id: 5, command: cmd() }, { t: 'command', id: 5, command: cmd() }, { t: 'previews', sourceIds: pick([[], ['screen:1', 'window:2', 'screen:1'], Array(12).fill('screen:1'), Array(13).fill('screen:1')]) }, { t: 'pong' }, { t: 'hello' }]),
  settings: () => { const o = {}; for (const k of Object.keys(DEFAULT_SETTINGS)) if (rnd() < .3) o[k] = pick([DEFAULT_SETTINGS[k], new Raw(pick(RAW)), str(), pick(['ctrl+shift+F', ' Ctrl + A ', 'CommandOrControl+\u212a', 'shift+F13', 'f1', 'F0', 'F25', 'f１', 'alt+alt+x', 'ctrl++', 'ctrl+num٣', 'MEDIASTOP', 'ctrl+İ', 'ctrl+-', 'ctrl+,', 'ctrl+)', 'ctrl+~', 'ctrl+ ', 'ſhift+a', 'ctrl+ſpace', '+', 'ctrl+plus\u0085', '\ufeffctrl+a'])]); return o },
  source: src,
}
function mutate(v) {
  if (!v || typeof v !== 'object' || v instanceof Raw) return rnd() < .5 ? new Raw(pick(RAW)) : str()
  const keys = Object.keys(v)
  if (!keys.length) return new Raw(pick(RAW))
  const c = Array.isArray(v) ? [...v] : { ...v }
  const k = pick(keys), x = rnd()
  if (x < .45) c[k] = mutate(c[k])
  else if (x < .7) c[k] = new Raw(pick(RAW))
  else if (x < .8) c[k] = str()
  else if (x < .9 && !Array.isArray(c)) delete c[k]
  else if (!Array.isArray(c)) c[pick(['__proto__x', 'constructor', 'toString', 'extra', 'hasOwnProperty'])] = new Raw(pick(RAW))
  return c
}
function raw(text) {
  const x = rnd()
  const at = Math.floor(rnd() * text.length)
  if (x < .55) return text
  if (x < .63) return text.slice(0, at) + text.slice(at + 1)
  if (x < .7) return text.slice(0, at) + String.fromCodePoint(pick(ODD)) + text.slice(at)
  if (x < .76) return pick([' ', '\n', '\ufeff', '\u00a0', '\u0085', '/**/', 'x']) + text
  if (x < .82) return text + pick([' ', '\n\t\r', ',', '\u0000', '{}', '\ufeff'])
  if (x < .88) return text.replace('{', `{${pick(['"t":"pong",', '"__proto__":{"t":"pong","level":0.5},', '"role":"remote",', '"id":7,', '"\\u0074":"pong",'])}`)
  if (x < .94) return text.replace(/}$/, `,${pick(['"t":"pong"', '"__proto__":{"key":"K"}', '"id":7', '"id":1e0', '"level":0', '"x":' + '['.repeat(126) + ']'.repeat(126), '"x":' + '['.repeat(200) + ']'.repeat(200)])}}`)
  return text.replace(/:/g, ' :\n')
}
const call = (fn, text) => {
  if (fn === 'hello') return validate.parseHello(text)
  if (fn === 'receiver') return validate.parseReceiverMessage(text)
  if (fn === 'remote') return validate.parseRemoteMessage(text)
  let v
  try { v = JSON.parse(text) } catch { return 'not JSON' }
  if (fn === 'source') return validSource(v)
  return { merged: settings.normaliseSettings(v), rejected: settings.rejectedKeys(v) }
}
const lines = []
for (let i = 0; i < Number(N); i++) {
  const fn = pick(['hello', 'receiver', 'remote', 'remote', 'settings', 'source'])
  let v = base[fn]()
  const n = pick([0, 1, 1, 2, 3])
  for (let j = 0; j < n; j++) v = mutate(v)
  const text = raw(stringify(v)).toWellFormed()
  lines.push(JSON.stringify([fn, text, call(fn, text)]))
}
writeFileSync(OUT, lines.join('\n') + '\n')
