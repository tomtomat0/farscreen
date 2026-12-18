import { test } from 'node:test'
import assert from 'node:assert/strict'
import { Emitter } from '../../src/main/core/emitter.ts'
import { AppStateHub } from '../../src/main/core/state-hub.ts'
import { AppCommandBus } from '../../src/main/core/command-bus.ts'
import { NoticeBoard } from '../../src/main/core/notices.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { randomCode, randomId, safeEqual, withTimeout } from '../../src/main/core/ids.ts'
import { DEFAULT_SETTINGS, FarscreenError, resolveQuality, sameSource } from '../../src/shared/model.ts'

test('emitter delivers, unsubscribes and isolates listener errors', () => {
  const e = new Emitter<{ n: [value: number] }>()
  const seen: number[] = []
  const off = e.on('n', v => seen.push(v))
  e.on('n', () => {
    throw new Error('boom')
  })
  const origError = console.error
  console.error = () => {}
  try {
    e.emit('n', 1)
    off()
    e.emit('n', 2)
  } finally {
    console.error = origError
  }
  assert.deepEqual(seen, [1])
})

test('state hub coalesces invalidations into one push', async () => {
  const hub = new AppStateHub()
  let scanning = false
  hub.provide('scanning', () => scanning)
  let pushes = 0
  hub.on('state', () => pushes++)
  scanning = true
  for (let i = 0; i < 20; i++) hub.invalidate()
  await new Promise(r => setTimeout(r, 200))
  assert.equal(pushes, 1)
  assert.equal(hub.snapshot().scanning, true)
  hub.dispose()
})

test('command bus enforces the remote allow-list and maps errors', async () => {
  const settings = { ...DEFAULT_SETTINGS }
  const bus = new AppCommandBus(nullLogger, () => settings)
  bus.register('app.quit', () => undefined)
  bus.register('media.pause', () => {
    throw new FarscreenError('busy', 'Receiver is busy.')
  })
  bus.register('input.text', () => undefined)
  assert.deepEqual(await bus.execute({ type: 'app.quit' }, 'panel'), { ok: true })
  assert.equal((await bus.execute({ type: 'app.quit' }, 'remote')).ok, false)
  const failed = await bus.execute({ type: 'media.pause' }, 'remote')
  assert.deepEqual(failed, { ok: false, error: 'Receiver is busy.', errorCode: 'busy' })
  assert.equal((await bus.execute({ type: 'input.text', text: 'x' }, 'remote')).ok, false)
  settings.remoteInputEnabled = true
  assert.equal((await bus.execute({ type: 'input.text', text: 'x' }, 'remote')).ok, true)
  assert.equal((await bus.execute({ type: 'media.next' }, 'panel')).errorCode, 'internal')
})

test('notices deduplicate and cap', () => {
  let changes = 0
  const board = new NoticeBoard(() => changes++)
  const a = board.add('warning', 'Same text')
  const b = board.add('error', 'Same text')
  assert.equal(a, b)
  assert.equal(board.list().length, 1)
  assert.equal(board.list()[0]!.level, 'error')
  for (let i = 0; i < 10; i++) board.add('warning', `n${i}`)
  assert.equal(board.list().length, 6)
  board.dismiss(board.list()[0]!.id)
  assert.equal(board.list().length, 5)
  assert.ok(changes > 0)
  board.dispose()
})

test('ids and helpers', async () => {
  assert.notEqual(randomId(), randomId())
  assert.match(randomCode(6), /^\d{6}$/)
  assert.equal(safeEqual('abc', 'abc'), true)
  assert.equal(safeEqual('abc', 'abd'), false)
  assert.equal(safeEqual('abc', 'abcd'), false)
  await assert.rejects(withTimeout(new Promise(() => {}), 20, () => new Error('late')), /late/)
})

test('quality resolution and source equality', () => {
  const q = resolveQuality({ quality: 'auto', maxHeight: 0, frameRate: 30 })
  assert.equal(q.maxHeight, 1080)
  assert.equal(q.videoKbps, 4500)
  const hi = resolveQuality({ quality: 'balanced', maxHeight: 2160, frameRate: 60 })
  assert.ok(hi.videoKbps > q.videoKbps && hi.videoKbps <= 40000)
  assert.equal(sameSource({ kind: 'audio' }, { kind: 'audio' }), true)
  assert.equal(sameSource({ kind: 'display', sourceId: 'screen:0:0' }, { kind: 'display', sourceId: 'screen:1:0' }), false)
  assert.equal(sameSource(null, null), true)
})
