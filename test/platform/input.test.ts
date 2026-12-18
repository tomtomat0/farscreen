import { test } from 'node:test'
import assert from 'node:assert/strict'
import { REMOTE_KEYS } from '../../src/shared/commands.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { HELPER_ARGS, InputHelper, bootstrapLine } from '../../src/main/platform/input-helper.ts'
import {
  KEY_CODES, MAX_TEXT_UNITS, PointerAccel, WheelAccumulator, discreteEvents, encodeLine,
} from '../../src/main/platform/input-map.ts'
import { fakeSpawner, tick, until } from './fakes.ts'

// ---- command mapping -----------------------------------------------------------------------

test('every remote key has a virtual-key code; navigation and media keys are extended', () => {
  for (const key of REMOTE_KEYS) assert.ok(KEY_CODES[key], key)
  for (const key of ['ArrowUp', 'Home', 'PageDown', 'Delete', 'MediaPlayPause', 'VolumeMute'] as const) assert.equal(KEY_CODES[key][1], 1, key)
  for (const key of ['Enter', 'Escape', 'Backspace', 'Tab', 'Space', 'F5', 'F11'] as const) assert.equal(KEY_CODES[key][1], 0, key)
  assert.deepEqual(KEY_CODES.MediaNextTrack, [0xb0, 1])
  assert.deepEqual(KEY_CODES.VolumeUp, [0xaf, 1])
})

test('keys with modifiers become one chord: modifiers in fixed order, the key last', () => {
  const events = discreteEvents({ type: 'input.key', key: 'Tab', modifiers: ['shift', 'meta', 'ctrl', 'shift'] })
  assert.deepEqual(events, [{ t: 'keys', k: [[0xa2, 0], [0xa0, 0], [0x5b, 1], [0x09, 0]] }])
  assert.deepEqual(discreteEvents({ type: 'input.key', key: 'F5' }), [{ t: 'keys', k: [[0x74, 0]] }])
})

test('buttons, text and motion map as expected', () => {
  assert.deepEqual(discreteEvents({ type: 'input.pointerButton', button: 'right', action: 'double' }), [{ t: 'button', b: 'right', a: 'double' }])
  assert.equal(discreteEvents({ type: 'input.pointerMove', dx: 1, dy: 1 }), null)
  assert.equal(discreteEvents({ type: 'input.scroll', dx: 1, dy: 1 }), null)
  assert.deepEqual(discreteEvents({ type: 'input.text', text: '' }), [])
  // Long text is cut without splitting a surrogate pair.
  const long = 'a'.repeat(MAX_TEXT_UNITS - 1) + '😀'
  const [ev] = discreteEvents({ type: 'input.text', text: long })!
  assert.equal(ev!.t, 'text')
  assert.equal((ev as { s: string }).s, 'a'.repeat(MAX_TEXT_UNITS - 1))
})

test('event lines are pure ASCII JSON and round-trip Unicode, surrogate pairs and newlines', () => {
  const line = encodeLine({ t: 'text', s: 'Grüße 😀\n\t"x"', i: 7 })
  assert.ok(line.endsWith('\n'))
  assert.match(line.trimEnd(), /^[\x20-\x7e]+$/)
  assert.ok(line.includes('\\ud83d\\ude00'))
  assert.deepEqual(JSON.parse(line), { t: 'text', s: 'Grüße 😀\n\t"x"', i: 7 })
})

test('pointer acceleration: faster strokes go further, fractions are carried, steps are bounded', () => {
  assert.ok(PointerAccel.gain(30, 0) > PointerAccel.gain(2, 0))
  assert.equal(PointerAccel.gain(1000, 0), PointerAccel.gain(PointerAccel.MAX_SPEED, 0))
  const a = new PointerAccel()
  let total = 0
  for (let n = 0; n < 10; n++) total += a.apply(0.5, 0)[0]
  // 10 × 0.5 × gain(0.5) ≈ 6.15: slow motion is not lost to rounding.
  assert.equal(total, Math.trunc(10 * 0.5 * PointerAccel.gain(0.5, 0) + 1e-9))
  assert.deepEqual(new PointerAccel().apply(-3, 4).map(Math.sign), [-1, 1])
  assert.equal(new PointerAccel().apply(1e9, 0)[0], 4000)
  assert.deepEqual(new PointerAccel().apply(Number.NaN, 1), [0, 0])
})

test('scrolling: content down is a negative wheel delta, right is positive; 40 px make one notch', () => {
  const w = new WheelAccumulator()
  assert.deepEqual(w.apply(0, 40), [-120, 0])
  assert.deepEqual(w.apply(40, 0), [0, 120])
  const slow = new WheelAccumulator()
  let v = 0
  for (let n = 0; n < 4; n++) v += slow.apply(0, -0.25)[0]
  assert.equal(v, 3)
})

// ---- the helper process protocol -------------------------------------------------------------

function helper(extra: Partial<ConstructorParameters<typeof InputHelper>[0]> = {}) {
  const f = fakeSpawner()
  let now = 1_000_000
  const h = new InputHelper({ log: nullLogger, spawn: f.spawn, exe: 'powershell.exe', flushMs: 5, now: () => now, ...extra })
  return { h, f, advance: (ms: number) => (now += ms) }
}

test('the helper starts lazily with -Command - and gets only the bootstrap until it is ready', async () => {
  const { h, f } = helper()
  assert.equal(f.children.length, 0, 'nothing starts before the first input')
  h.handle({ type: 'input.pointerButton', button: 'left', action: 'click' })
  h.handle({ type: 'input.pointerMove', dx: 10, dy: 0 })
  assert.equal(f.children.length, 1)
  assert.deepEqual(f.calls[0]!.args, [...HELPER_ARGS])
  assert.deepEqual(HELPER_ARGS, ['-NoProfile', '-NonInteractive', '-Command', '-'])
  const c = f.children[0]!
  await tick(20)
  assert.equal(c.lines.length, 1, 'only the bootstrap before ready')
  assert.equal(c.lines[0] + '\n', bootstrapLine())
  // The bootstrap is one line PowerShell runs; it carries the C# wrapper.
  const script = Buffer.from(/\$b='([^']+)'/.exec(c.lines[0]!)![1]!, 'base64').toString('utf8')
  assert.match(script, /Add-Type -TypeDefinition \$src -ReferencedAssemblies System\.Web\.Extensions/)
  assert.match(script, /KEYEVENTF|UNICODE = 0x0004/)
  assert.match(script, /SendInput/)
  c.ready()
  await until(() => c.lines.length === 2)
  // The queued click goes out; motion made before ready was dropped.
  assert.deepEqual(c.events(), [{ t: 'button', b: 'left', a: 'click', i: 1 }])
  h.dispose()
})

test('motion is coalesced into one move per flush and flushed before a click', async () => {
  const { h, f } = helper()
  h.handle({ type: 'input.pointerMove', dx: 0, dy: 0 })
  const c = f.children[0]!
  c.ready()
  await until(() => h.state === 'ready')
  for (let n = 0; n < 10; n++) h.handle({ type: 'input.pointerMove', dx: 2, dy: -1 })
  await until(() => c.events().length === 1)
  const [move] = c.events()
  assert.equal(move!.t, 'move')
  const g = PointerAccel.gain(2, -1)
  assert.ok(Math.abs((move!.dx as number) - 20 * g) <= 1, `dx ${String(move!.dx)}`)
  assert.ok(Math.abs((move!.dy as number) + 10 * g) <= 1)

  h.handle({ type: 'input.scroll', dx: 0, dy: 80 })
  h.handle({ type: 'input.pointerMove', dx: 5, dy: 0 })
  h.handle({ type: 'input.pointerButton', button: 'left', action: 'down' })
  await until(() => c.events().length === 4)
  assert.deepEqual(
    c.events().slice(1).map(e => e.t),
    ['move', 'wheel', 'button'],
    'pending motion goes out before the button so the click lands where the pointer is',
  )
  assert.equal(c.events()[2]!.v, -240)
  h.dispose()
})

test('discrete events are rate limited', async () => {
  const { h, f, advance } = helper({ eventsPerSecond: 5 })
  h.handle({ type: 'input.key', key: 'Enter' })
  const c = f.children[0]!
  c.ready()
  await until(() => c.events().length === 1)
  for (let n = 0; n < 20; n++) h.handle({ type: 'input.key', key: 'Space' })
  await tick(20)
  assert.equal(c.events().length, 5, 'burst capped at the bucket size')
  advance(1000)
  for (let n = 0; n < 20; n++) h.handle({ type: 'input.key', key: 'Space' })
  await tick(20)
  assert.equal(c.events().length, 10)
  h.dispose()
})

test('request() waits for the ack; a short ack reports blocked input', async () => {
  let blocked = 0
  const { h, f } = helper({ onBlocked: () => blocked++ })
  const pong = h.request({ t: 'ping' }, 2000)
  await tick(5)
  const c = f.children[0]!
  c.ready()
  await until(() => c.events().length === 1)
  c.ackAll()
  assert.deepEqual(await pong, { i: 1, pong: 1 })
  const move = h.request({ t: 'move', dx: 0, dy: 0 }, 2000)
  await until(() => c.events().length === 2)
  c.ackAll(0)
  assert.deepEqual(await move, { i: 2, sent: 0, want: 1, err: 5 })
  assert.equal(blocked, 1)
  h.dispose()
})

test('a crashed helper is restarted after a backoff and held buttons are released', async () => {
  const { h, f, advance } = helper({ backoffMs: [1000, 5000] })
  h.handle({ type: 'input.pointerButton', button: 'left', action: 'down' })
  const first = f.children[0]!
  first.ready()
  await until(() => first.events().length === 1)
  first.crash(255)
  await tick(5)
  assert.equal(h.state, 'idle')
  // Within the backoff nothing restarts and the key is dropped, not replayed late.
  h.handle({ type: 'input.key', key: 'Enter' })
  assert.equal(f.children.length, 1)
  advance(1001)
  h.handle({ type: 'input.key', key: 'Escape' })
  assert.equal(f.children.length, 2)
  const second = f.children[1]!
  second.ready()
  await until(() => second.events().length === 2)
  assert.deepEqual(second.events(), [
    { t: 'button', b: 'left', a: 'up', i: 2 },
    { t: 'keys', k: [[0x1b, 0]], i: 3 },
  ])
  h.dispose()
})

test('after repeated failures to start, input is given up with one report; reset() re-allows it', async () => {
  const reasons: string[] = []
  const { h, f, advance } = helper({ maxStartFailures: 3, backoffMs: [10], onUnsupported: r => reasons.push(r) })
  for (let n = 0; n < 3; n++) {
    h.handle({ type: 'input.key', key: 'Enter' })
    const c = f.children[n]!
    c.stderr.write('Add-Type : blocked by policy\n')
    await tick(5)
    c.crash(3)
    await tick(5)
    advance(100)
  }
  assert.equal(h.state, 'unsupported')
  assert.equal(reasons.length, 1)
  assert.match(reasons[0]!, /blocked by policy/)
  h.handle({ type: 'input.key', key: 'Enter' })
  assert.equal(f.children.length, 3, 'no more attempts')
  h.reset()
  h.handle({ type: 'input.key', key: 'Enter' })
  assert.equal(f.children.length, 4)
  h.dispose()
})

test('a helper refused by policy or antivirus is given up at once, without retries', async () => {
  for (const fatal of ['compile', 'blocked']) {
    const reasons: string[] = []
    const { h, f, advance } = helper({ backoffMs: [10], onUnsupported: r => reasons.push(r) })
    h.handle({ type: 'input.key', key: 'Enter' })
    const c = f.children[0]!
    c.reply({ fatal })
    await until(() => h.state === 'unsupported')
    assert.equal(reasons.length, 1)
    await until(() => c.ended)
    c.crash(4)
    advance(1000)
    h.handle({ type: 'input.key', key: 'Enter' })
    await tick(5)
    assert.equal(f.children.length, 1, 'no respawn')
    h.dispose()
  }
  // The bootstrap line itself catches a blocked iex and reports it.
  assert.match(bootstrapLine(), /^try \{ \$b='[A-Za-z0-9+/=]+';iex .* \} catch \{ \[Console\]::Out\.WriteLine\('\{"fatal":"blocked"\}'\); exit 4 \}\n$/)
})

test('a helper that never gets ready is killed after the ready timeout', async () => {
  const { h, f } = helper({ readyTimeoutMs: 30 })
  h.handle({ type: 'input.key', key: 'Enter' })
  const c = f.children[0]!
  await until(() => c.killed, 1000)
  await tick(5)
  assert.equal(h.state, 'idle')
  h.dispose()
})

test('stop, idle and dispose end stdin, release buttons and kill a lingering helper', async () => {
  const { h, f } = helper({ idleMs: 40 })
  h.handle({ type: 'input.pointerButton', button: 'middle', action: 'down' })
  const c = f.children[0]!
  c.ready()
  await until(() => c.events().length === 1)
  // Idle timeout: button released, stdin closed.
  await until(() => c.ended, 1000)
  assert.deepEqual(c.events()[1], { t: 'button', b: 'middle', a: 'up', i: 2 })
  assert.equal(h.state, 'idle')
  // Next input starts a fresh helper; dispose is idempotent and stops it.
  h.handle({ type: 'input.key', key: 'Enter' })
  const d = f.children[1]!
  h.dispose()
  h.dispose()
  assert.equal(h.state, 'disposed')
  await until(() => d.ended)
  h.handle({ type: 'input.key', key: 'Enter' })
  assert.equal(f.children.length, 2)
  assert.equal(await h.request({ t: 'ping' }), null)
})

test('stdin errors (EPIPE after a crash) never escape', async () => {
  const { h, f } = helper()
  h.handle({ type: 'input.key', key: 'Enter' })
  const c = f.children[0]!
  c.ready()
  await until(() => h.state === 'ready')
  c.stdin.emit('error', Object.assign(new Error('write EPIPE'), { code: 'EPIPE' }))
  c.stdin.destroy()
  h.handle({ type: 'input.key', key: 'Enter' })
  h.handle({ type: 'input.pointerMove', dx: 3, dy: 3 })
  await tick(20)
  h.dispose()
})

// ---- real helper (Windows only, opt-in) --------------------------------------------------------

test(
  'smoke: the real PowerShell helper compiles and moves the pointer by 0 pixels',
  { skip: process.platform !== 'win32' || process.env.FARSCREEN_INPUT_SMOKE !== '1' ? 'set FARSCREEN_INPUT_SMOKE=1 on Windows' : false, timeout: 60_000 },
  async () => {
    const h = new InputHelper({ log: nullLogger })
    try {
      const pong = await h.request({ t: 'ping' }, 45_000)
      assert.equal(pong?.pong, 1, 'helper answered')
      const ack = await h.request({ t: 'move', dx: 0, dy: 0 }, 10_000)
      assert.deepEqual({ sent: ack?.sent, want: ack?.want }, { sent: 1, want: 1 })
    } finally {
      h.dispose()
    }
  },
)
