import { test } from 'node:test'
import assert from 'node:assert/strict'
import { InputBatcher, TrackpadGestures } from '../../src/web/remote/gestures.ts'
import type { InputCommand, Timers } from '../../src/web/remote/gestures.ts'
import {
  describeReceiver, dialogHint, displayLabel, effectiveSource, fitFor, formatTime, hasPicture, isSending, modifierLabel, moveCommand, nextRepeat, pictureUrl,
  positionAt, previewIds, sendingTitle, sortReceivers, sourcePhrase, splitText,
} from '../../src/web/remote/logic.ts'
import { isKey, keyStore, normalizeCode, phoneName, readHashKey } from '../../src/web/remote/pairing.ts'
import type { StorageLike } from '../../src/web/remote/pairing.ts'
import { ONLY_SCREENS } from '../../src/shared/sources.ts'
import { sampleState, waylandState } from './fake.ts'

/** Timers driven by hand. */
class FakeTimers implements Timers {
  now = 0
  private next = 1
  private readonly pending = new Map<number, { at: number; fn: () => void }>()
  set(fn: () => void, ms: number): unknown {
    const id = this.next++
    this.pending.set(id, { at: this.now + ms, fn })
    return id
  }
  clear(handle: unknown): void {
    this.pending.delete(handle as number)
  }
  advance(ms: number): void {
    const end = this.now + ms
    for (;;) {
      let first: [number, { at: number; fn: () => void }] | null = null
      for (const entry of this.pending) if (entry[1].at <= end && (!first || entry[1].at < first[1].at)) first = entry
      if (!first) break
      this.pending.delete(first[0])
      this.now = first[1].at
      first[1].fn()
    }
    this.now = end
  }
}

test('pairing helpers: fragment key, code, storage fallbacks, names', () => {
  assert.equal(readHashKey('#k=abcDEF_123-xyz'), 'abcDEF_123-xyz')
  assert.equal(readHashKey('#x=1&k=abcdefgh12'), 'abcdefgh12')
  assert.equal(readHashKey('#k=short'), null)
  assert.equal(readHashKey('#k=bad%ZZkey123'), null)
  assert.equal(readHashKey('#k=<script>alert(1)</script>'), null)
  assert.equal(readHashKey(''), null)
  assert.equal(readHashKey('#' + 'k='.padEnd(2000, 'a')), null)
  assert.equal(normalizeCode('123 456'), '123456')
  assert.equal(normalizeCode('123-456'), '123456')
  assert.equal(normalizeCode('12345'), null)
  assert.equal(normalizeCode('12345a'), null)
  assert.equal(isKey('x'.repeat(201)), false)

  // Storage that throws (Safari private mode) falls back to memory.
  const broken: StorageLike = {
    getItem: () => { throw new Error('denied') },
    setItem: () => { throw new Error('denied') },
    removeItem: () => { throw new Error('denied') },
  }
  const keys = keyStore(broken)
  keys.set('ISSUED_KEY_123')
  assert.equal(keys.get(), 'ISSUED_KEY_123')
  keys.clear()
  assert.equal(keys.get(), null)
  const map = new Map<string, string>()
  const good = keyStore({ getItem: k => map.get(k) ?? null, setItem: (k, v) => void map.set(k, v), removeItem: k => void map.delete(k) })
  good.set('not a key!')
  assert.equal(map.size, 0, 'invalid keys are never stored')
  good.set('ISSUED_KEY_456')
  assert.equal(keyStore({ getItem: k => map.get(k) ?? null, setItem: () => {}, removeItem: () => {} }).get(), 'ISSUED_KEY_456')
  map.set('farscreen.remote.key', 'tampered value')
  assert.equal(good.get(), null)

  assert.equal(phoneName('Mozilla/5.0 (iPhone; CPU iPhone OS 14_8 like Mac OS X) Safari/604.1'), 'iPhone')
  assert.equal(phoneName('Mozilla/5.0 (Linux; Android 14; Pixel 8 Build/AP1A) Chrome/140 Mobile Safari/537.36'), 'Pixel 8')
  assert.equal(phoneName('Mozilla/5.0 (Linux; Android 10; K) Chrome/140 Mobile Safari/537.36'), 'Android phone')
  assert.equal(phoneName(''), 'Phone')
})

test('state helpers: time, position, text, queue moves, previews, receivers', () => {
  assert.equal(formatTime(0), '0:00')
  assert.equal(formatTime(754), '12:34')
  assert.equal(formatTime(5400), '1:30:00')
  assert.equal(formatTime(null), '-:--')
  assert.equal(formatTime(Number.NaN), '-:--')

  const playing = { state: 'playing' as const, positionSec: 10, durationSec: 12, at: 99_999_999 }
  assert.equal(positionAt(playing, 1000, 2000), 11, 'extrapolates from the local arrival time, not the computer clock')
  assert.equal(positionAt(playing, 1000, 9000), 12, 'never beyond the end')
  assert.equal(positionAt({ ...playing, state: 'paused' }, 1000, 9000), 10)

  assert.deepEqual(splitText('abc', 2), ['ab', 'c'])
  const emoji = '\u{1F600}'.repeat(3)
  assert.deepEqual(splitText(emoji, 3), ['\u{1F600}', '\u{1F600}', '\u{1F600}'], 'surrogate pairs stay whole')
  assert.ok(splitText('x'.repeat(4500)).every(p => p.length <= 2000))

  const state = sampleState()
  assert.deepEqual(moveCommand(state.queue, 'm2', -1), { type: 'media.move', itemId: 'm2', toIndex: 0 })
  assert.equal(moveCommand(state.queue, 'm1', -1), null)
  assert.equal(moveCommand(state.queue, 'm4', 1), null)
  assert.equal(nextRepeat('off'), 'all')
  assert.equal(nextRepeat('one'), 'off')

  state.selectedSource = { kind: 'window', sourceId: 'window:107:0' }
  assert.deepEqual(previewIds(state), ['window:107:0', 'screen:0:0', 'screen:1:0'])
  for (let i = 0; i < 20; i++) state.sources.push({ kind: 'display', sourceId: `screen:${i + 5}:0`, name: 'x', thumbVersion: 1 })
  assert.equal(previewIds(state).length, 12, 'the computer accepts at most 12')
  assert.equal(pictureUrl('thumb', 'window:1:0', 'k-y', 3), '/api/thumb/window%3A1%3A0?k=k-y&v=3')

  state.sessions = [{
    id: 's', receiverId: 'dlna:office', source: { kind: 'audio' }, state: 'active', transport: 'hls', latency: 'seconds',
    startedAt: 1, volume: 0.5, muted: false,
  }]
  const order = sortReceivers(state).map(r => r.id)
  assert.equal(order[0], 'dlna:office', 'receivers with a session come first')
  assert.equal(order.indexOf('dlna:office'), 0)
  const speaker = state.receivers.find(r => r.id === 'airplay:kitchen')!
  const fit = fitFor(speaker, { kind: 'display', sourceId: 'screen:0:0' }, state.queue)
  assert.deepEqual(fit, { ok: true, note: 'Sound only' })
  const pin = state.receivers.find(r => r.id === 'airplay:bedroom')!
  assert.match(describeReceiver(pin, undefined, { ok: true }).text, /Finish pairing on the computer/)
  assert.equal(describeReceiver(pin, { ...state.sessions[0], state: 'error', error: 'It refused.' }, { ok: true }).tone, 'problem')
})

test('sources that the computer asks about: named, without a picture until sent, chosen on the computer', () => {
  const state = waylandState()
  assert.match(dialogHint(state)!, /which screen or window to share/)
  assert.equal(dialogHint(sampleState()), null)
  // Some desktops share no windows.
  assert.match(dialogHint({ ...state, sources: [{ ...state.sources[0]!, name: ONLY_SCREENS }] })!, /which screen to share/)
  // "Whole screen" or "Screen 2" would be a guess: only the dialog knows.
  assert.deepEqual(state.sources.map((s, i) => displayLabel(s, i, state.sources.length)), ['Shared screen or window', 'Choose another screen or window', 'Extra screen'])
  assert.equal(displayLabel(state.sources[0]!, 0, 1), 'Shared screen or window')
  assert.equal(sourcePhrase(effectiveSource(state), state), 'a screen or window')
  assert.deepEqual(previewIds(state), [])
  const session = {
    id: 's', receiverId: 'cast:living', source: { kind: 'display' as const, sourceId: 'screen:portal' }, state: 'connecting' as const, transport: null, latency: null,
    startedAt: 1, volume: null, muted: false,
  }
  state.sessions = [session]
  assert.deepEqual(previewIds(state), [], 'no picture while the dialog may be open')
  const tv = state.receivers.find(r => r.id === 'cast:living')!
  assert.match(describeReceiver(tv, session, { ok: true }).text, /choose it there/)
  assert.equal(describeReceiver(tv, { ...session, source: { kind: 'audio' } }, { ok: true }).text, 'Connecting')
  state.sessions = [{ ...session, state: 'active' }]
  assert.deepEqual(previewIds(state), ['screen:portal'])
  assert.deepEqual(state.sources.map(s => hasPicture(state, s)), [true, false, false])
  assert.ok(sampleState().sources.every(s => hasPicture(sampleState(), s)))
})

test('what may still wait for the dialog of the computer is not called sent', () => {
  const state = waylandState()
  const session = {
    id: 's', receiverId: 'cast:living', source: { kind: 'display' as const, sourceId: 'screen:portal-virtual' }, state: 'connecting' as const,
    transport: null, latency: null, startedAt: 1, volume: null, muted: false,
  }
  const title = (...sessions: (typeof state.sessions)[number][]): string => {
    state.sessions = sessions
    assert.equal(isSending(state), sendingTitle(state) === 'Sending now')
    return sendingTitle(state)
  }
  assert.equal(title(session), 'Connecting')
  // The page of the receiver was loaded again meanwhile.
  assert.equal(title({ ...session, state: 'reconnecting' }), 'Connecting')
  assert.equal(title({ ...session, state: 'active' }), 'Sending now')
  assert.equal(title(session, { ...session, state: 'active' }), 'Sending now')
  assert.equal(title({ ...session, state: 'paused' }), 'Paused')
  // Nobody is asked about these.
  assert.equal(title({ ...session, source: { kind: 'audio' } }), 'Sending now')
  assert.equal(title({ ...session, source: { kind: 'display', sourceId: 'screen:1' }, state: 'reconnecting' }), 'Sending now')
})

test('the key between Ctrl and Alt has the name it has on the computer', () => {
  assert.equal(modifierLabel('meta', 'linux'), 'Super')
  assert.equal(modifierLabel('meta', 'win32'), 'Win')
  assert.equal(modifierLabel('meta', undefined), 'Win')
  assert.equal(modifierLabel('ctrl', 'linux'), 'Ctrl')
})

test('trackpad gestures: tap, long press, slop, two-finger scroll and tap', () => {
  const timers = new FakeTimers()
  const out: string[] = []
  const g = new TrackpadGestures({
    move: (dx, dy) => out.push(`move ${dx},${dy}`),
    scroll: (dx, dy) => out.push(`scroll ${dx},${dy}`),
    click: b => out.push(`click ${b}`),
    longPress: () => out.push('buzz'),
  }, timers)

  // Tap with a little jitter: a left click, no motion.
  g.down(1, 100, 100, 0)
  g.move(1, 103, 102, 50)
  g.up(1, 120)
  assert.deepEqual(out.splice(0), ['click left'])

  // Slow touch is not a tap.
  g.down(1, 100, 100, 1000)
  timers.advance(400)
  g.up(1, 1400)
  assert.deepEqual(out.splice(0), [])

  // Long press: right click once, nothing on release, and motion after it is ignored.
  g.down(1, 100, 100, 2000)
  timers.advance(600)
  g.move(1, 160, 100, 2700)
  g.up(1, 2800)
  assert.deepEqual(out.splice(0), ['click right', 'buzz'])

  // Drag: motion below the slop is swallowed, then relative moves; long press is cancelled.
  g.down(1, 0, 0, 3000)
  g.move(1, 20, 0, 3010)
  g.move(1, 25, 3, 3020)
  g.move(1, 30, 10, 3030)
  timers.advance(1000)
  g.up(1, 4100)
  assert.deepEqual(out.splice(0), ['move 5,3', 'move 5,7'])

  // Two fingers moving up scroll down (content follows the fingers), lifting one finger does not jump.
  g.down(1, 100, 300, 5000)
  g.down(2, 200, 300, 5005)
  g.move(1, 100, 280, 5010)
  g.move(2, 200, 280, 5010)
  g.move(1, 100, 270, 5020)
  g.up(2, 5030)
  g.move(1, 100, 200, 5040)
  g.up(1, 5050)
  assert.deepEqual(out.splice(0), ['scroll 0,10', 'scroll 0,5'])

  // Two-finger tap: right click.
  g.down(1, 100, 100, 6000)
  g.down(2, 150, 100, 6010)
  g.up(1, 6100)
  g.up(2, 6110)
  assert.deepEqual(out.splice(0), ['click right'])

  // Cancelled by the system: nothing.
  g.down(1, 0, 0, 7000)
  g.cancel()
  g.up(1, 7050)
  timers.advance(1000)
  assert.deepEqual(out.splice(0), [])
})

test('input batcher: one motion and one scroll per frame, clamped, kept while congested', () => {
  const sent: InputCommand[] = []
  let accept = true
  const frames: Array<() => void> = []
  const b = new InputBatcher(c => {
    if (!accept && c.type !== 'input.pointerButton') return false
    sent.push(c)
    return true
  }, fn => frames.push(fn))
  b.move(1.004, 2)
  b.move(3, 4)
  b.scroll(0, 10)
  assert.equal(frames.length, 1, 'one frame requested for many events')
  frames.shift()!()
  assert.deepEqual(sent.splice(0), [
    { type: 'input.pointerMove', dx: 4, dy: 6 },
    { type: 'input.scroll', dx: 0, dy: 10 },
  ])

  b.move(12000, -7000)
  frames.shift()!()
  frames.shift()!()
  frames.shift()!()
  assert.deepEqual(sent.splice(0).map(c => c.type === 'input.pointerMove' ? [c.dx, c.dy] : null), [[5000, -5000], [5000, -2000], [2000, 0]])
  assert.equal(frames.length, 0)

  accept = false
  b.move(5, 5)
  frames.shift()!()
  assert.equal(sent.length, 0)
  assert.equal(frames.length, 1, 'motion waits for the next frame')
  accept = true
  b.move(1, 1)
  // A click sends the collected motion first, then itself.
  b.now({ type: 'input.pointerButton', button: 'left', action: 'click' })
  assert.deepEqual(sent.splice(0).map(c => c.type), ['input.pointerMove', 'input.pointerButton'])
  assert.deepEqual(sent, [])
  b.close()
  b.move(1, 1)
  b.now({ type: 'input.key', key: 'Enter' })
  assert.equal(sent.length, 0)
})
