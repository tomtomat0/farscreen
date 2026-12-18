import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { PreparedMedia } from '../../src/main/core/types.ts'
import { FarscreenError, SCREEN, World, item, tick, until } from './fakes.ts'
import type { FakeConnection } from './fakes.ts'

const MEDIA = { kind: 'media' } as const
const loads = (w: World, family: 'cast' | 'dlna' = 'cast'): string[] => w.conn(family).loads.map(l => l.title)

function queue(...ids: string[]): World {
  const w = new World()
  w.media.items = ids.map(id => item(id))
  w.add('tv', 'cast')
  return w
}

test('play, pause, resume, seek, stop', async () => {
  const w = queue('a', 'b')
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  assert.deepEqual(loads(w), ['a'])
  assert.equal(w.media.currentId, 'a')
  assert.equal(w.manager.playback.state, 'loading')
  conn.status('playing', 3)
  assert.deepEqual([w.manager.playback.state, w.manager.playback.durationSec, w.session('tv')?.transport], ['playing', 100, 'media-url'])
  await w.run({ type: 'media.pause' })
  assert.deepEqual([conn.calls.at(-1), w.manager.playback.state, w.session('tv')?.state], ['pause', 'paused', 'paused'])
  // Plain "play" continues instead of starting over.
  await w.run({ type: 'media.play' })
  assert.deepEqual([conn.calls.at(-1), w.manager.playback.state, conn.loads.length], ['play', 'playing', 1])
  await w.run({ type: 'media.seek', positionSec: 500 })
  assert.equal(conn.calls.at(-1), 'seek 99.5')
  await w.run({ type: 'media.stop' })
  assert.deepEqual([conn.calls.at(-1), w.manager.playback.state, w.media.currentId, w.media.prepared[0].disposed], ['stop', 'idle', null, true])
  assert.equal(w.session('tv')?.state, 'active')
  assert.equal(conn.closed, false)
})

test('moves on once, only when every receiver is finished', async () => {
  const w = queue('a', 'b')
  w.add('tv2', 'dlna')
  await w.connect('tv', MEDIA)
  await w.connect('tv2', MEDIA)
  const [one, two] = [w.conn('cast'), w.conn('dlna')]
  one.status('playing', 1)
  two.status('playing', 1)
  one.status('ended')
  one.status('ended')
  await tick(10)
  assert.equal(w.media.currentId, 'a')
  assert.equal(w.manager.playback.state, 'playing')
  two.status('ended')
  two.status('ended')
  await until(() => one.loads.length === 2 && two.loads.length === 2)
  assert.equal(w.media.currentId, 'b')
  // Late reports about the first file must not end the second one.
  one.status('ended')
  two.status('idle')
  await tick(10)
  assert.equal(w.manager.playback.state, 'loading')
  one.status('playing')
  two.status('playing')
  one.status('ended')
  two.status('ended')
  await tick(10)
  assert.deepEqual([w.manager.playback.state, one.loads.length, w.media.currentId], ['ended', 2, 'b'])
  // Play after the end starts the item again.
  await w.run({ type: 'media.play' })
  assert.equal(one.loads.length, 3)
})

test('a receiver that leaves does not block the others; repeat one', async () => {
  const w = queue('a')
  w.media.repeat = 'one'
  w.add('tv2', 'dlna')
  await w.connect('tv', MEDIA)
  await w.connect('tv2', MEDIA)
  w.conn('cast').status('playing')
  w.conn('dlna').status('playing')
  w.conn('cast').status('ended')
  await w.run({ type: 'receiver.disconnect', receiverId: 'tv2' })
  await until(() => loads(w).length === 2)
  assert.deepEqual(w.media.prepared.at(-1)?.startSec, 0)
})

test('a second receiver joins at the current position, a replacement continues there', async () => {
  const w = queue('a')
  w.add('tv2', 'dlna')
  await w.connect('tv', MEDIA)
  w.conn('cast').status('playing', 40)
  await w.connect('tv2', MEDIA)
  assert.ok(Math.abs(w.media.prepared[1].startSec - 40) < 1)
  await w.manager.stopAll()
  await w.connect('tv', MEDIA)
  assert.ok(Math.abs(w.media.prepared[2].startSec - 40) < 1)
})

test('converted files: positions are shifted, seeking prepares the file again', async () => {
  const w = queue('a')
  w.media.how = (i, _r, startSec) => ({
    converted: true,
    request: { url: 'u', mime: 'video/mp4', kind: 'video', live: false, title: i.title, startSec: 0, seekable: startSec < 0 },
  }) as Partial<PreparedMedia>
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  conn.status('playing', 5)
  await w.run({ type: 'media.seek', positionSec: 50 })
  assert.deepEqual(w.media.prepared.map(p => [p.startSec, p.disposed]), [[0, true], [50, false]])
  conn.status('playing', 2)
  assert.ok(Math.abs(w.manager.playback.positionSec - 52) < 0.5)
  assert.equal(w.manager.playback.durationSec, 100)
})

test('a speaker that needs re-capture: player control, end of file reuses the connection', async () => {
  const w = queue('a', 'b')
  w.add('speaker', 'airplay')
  w.media.how = i => ({ mode: 'recapture', playerUrl: `http://127.0.0.1/${i.id}`, hasVideo: true }) as Partial<PreparedMedia>
  await w.connect('speaker', MEDIA)
  const [p] = w.pipelines
  const [sink] = w.conn('airplay').sinks
  assert.deepEqual(p.spec.input, { kind: 'player', url: 'http://127.0.0.1/a', hasVideo: true })
  // The engine's player waits paused until the speaker is attached, then starts at the position.
  assert.deepEqual(p.actions, [{ action: 'seek', positionSec: 0 }, { action: 'play' }])
  p.emit('player', { state: 'playing', positionSec: 1, durationSec: 100 })
  assert.equal(w.manager.playback.state, 'playing')
  await w.run({ type: 'media.seek', positionSec: 30 })
  // The player never plays by itself after a seek (not even from its end): main says so.
  assert.deepEqual([p.actions.slice(-2), sink.flushed], [[{ action: 'seek', positionSec: 30 }, { action: 'play' }], 1])
  await w.run({ type: 'media.pause' })
  assert.deepEqual(p.actions.at(-1), { action: 'pause' })
  await w.run({ type: 'media.seek', positionSec: 40 })
  assert.deepEqual(p.actions.at(-1), { action: 'seek', positionSec: 40 }, 'paused: a seek does not start it')
  await w.run({ type: 'media.resume' })
  p.emit('player', { state: 'playing', positionSec: 99, durationSec: 100 })
  p.emit('player', { state: 'ended', positionSec: 100, durationSec: 100 })
  await until(() => p.updates.length === 1, 'next file')
  await tick()
  assert.equal(w.media.currentId, 'b')
  assert.deepEqual([w.pipelines.length, sink.closed, w.media.prepared[0].disposed, w.media.prepared[1].disposed], [1, false, true, false])
  // From the file back to the sound of the computer.
  await w.run({ type: 'source.select', source: { kind: 'audio' } })
  assert.deepEqual(p.updates.at(-1)?.input, { kind: 'audio' })
  assert.equal(w.media.prepared[1].disposed, true)
  assert.equal(w.manager.playback.state, 'idle')
})

test('re-captured video over HTTP controls the player of its stream', async () => {
  const w = queue('a')
  w.media.how = () => ({ mode: 'recapture', playerUrl: 'http://127.0.0.1/a', hasVideo: true }) as Partial<PreparedMedia>
  let atLoad: unknown[] = []
  const connect = w.drivers.cast.connect
  w.drivers.cast.connect = async (r, c) => {
    const conn = (await connect(r, c)) as FakeConnection
    conn.onLoad = async () => {
      w.streams[0].emit('player', { state: 'paused', positionSec: 4, durationSec: 100 }) // the hold
      atLoad = [...w.streams[0].actions, w.manager.playback.state]
    }
    return conn
  }
  await w.connect('tv', MEDIA)
  const [s] = w.streams
  // Nothing is sent while the receiver loads (the player waits paused), then it plays from the start.
  assert.deepEqual(atLoad, ['loading'])
  assert.deepEqual(s.actions, [{ action: 'seek', positionSec: 0 }, { action: 'play' }])
  s.emit('player', { state: 'playing', positionSec: 2, durationSec: 100 })
  await w.run({ type: 'media.pause' })
  assert.deepEqual(s.actions.at(-1), { action: 'pause' })
  assert.deepEqual(w.conn('cast').calls, ['load'])
  s.emit('player', { state: 'ended', positionSec: 100, durationSec: 100 })
  assert.equal(w.manager.playback.state, 'ended')
})

test('a converted file played by the engine: positions count from the start of the file, a seek converts again', async () => {
  const w = queue('a')
  w.add('speaker', 'airplay')
  w.media.how = (i, _r, startSec) => ({ mode: 'recapture', playerUrl: `http://127.0.0.1/${i.id}-${startSec}`, hasVideo: false, offsetSec: startSec }) as Partial<PreparedMedia>
  await w.connect('speaker', MEDIA)
  const [p] = w.pipelines
  assert.deepEqual(p.actions, [{ action: 'seek', positionSec: 0 }, { action: 'play' }])
  p.emit('player', { state: 'playing', positionSec: 1, durationSec: null })
  await w.run({ type: 'media.seek', positionSec: 50 })
  await until(() => w.media.prepared.length === 2, 'converted again')
  assert.deepEqual(w.media.prepared.map(x => [x.startSec, x.disposed]), [[0, true], [50, false]])
  await until(() => p.updates.length === 1)
  assert.deepEqual(p.updates[0]?.input, { kind: 'player', url: 'http://127.0.0.1/a-50', hasVideo: false })
  // The conversion starts at 50 s: the player is at 0 of it.
  assert.deepEqual(p.actions.slice(-2), [{ action: 'seek', positionSec: 0 }, { action: 'play' }])
  p.emit('player', { state: 'playing', positionSec: 2, durationSec: 50 })
  assert.ok(Math.abs(w.manager.playback.positionSec - 52) < 0.5, String(w.manager.playback.positionSec))
  assert.equal(w.manager.playback.durationSec, 100)
})

test('files that do not work: reported when chosen, skipped while the queue runs', async () => {
  const w = queue('a', 'bad', 'c')
  w.media.how = i => (i.id === 'bad' ? { mode: 'unsupported', reason: 'The TV cannot play this format.' } as Partial<PreparedMedia> : {})
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  conn.status('playing')
  conn.status('ended')
  await until(() => loads(w).length === 2)
  assert.deepEqual(loads(w), ['a', 'c'])
  assert.ok(w.notices.list().some(n => /cannot play this format/.test(n.text)))
  await until(() => w.session('tv')?.state === 'active')
  const r = await w.run({ type: 'media.play', itemId: 'bad' })
  assert.deepEqual([r.ok, r.errorCode], [false, 'unsupported'])
  await tick(10)
  assert.deepEqual([w.media.currentId, w.session('tv')?.state, w.manager.playback.state, conn.closed], ['bad', 'error', 'error', false])
  conn.onLoad = async () => { throw new FarscreenError('rejected', 'Load failed.') }
  assert.equal((await w.run({ type: 'media.play', itemId: 'a' })).errorCode, 'rejected')
  conn.onLoad = async () => {}
  await w.run({ type: 'media.next' })
  assert.equal((await w.run({ type: 'media.play', itemId: 'c' })).ok, true)
  assert.equal(w.session('tv')?.state, 'active')
})

test('a queue in which nothing works stops instead of going round for ever', async () => {
  const w = queue('a', 'b')
  w.media.nextItem = () => w.media.items[(w.media.items.findIndex(i => i.id === w.media.currentId) + 1) % 2]
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  conn.onLoad = async () => { throw new FarscreenError('rejected', 'no') }
  conn.status('playing')
  conn.status('ended')
  await tick(60)
  assert.ok(conn.loads.length <= 4, String(conn.loads.length))
  assert.equal(w.manager.playback.state, 'error')
})

test('connection lost during playback: continues where it was', async () => {
  const w = queue('a')
  await w.connect('tv', MEDIA)
  w.conn('cast').status('playing', 60)
  w.conn('cast').emit('closed', { byReceiver: false, reason: '' })
  await until(() => w.drivers.cast.connections.length === 2 && loads(w).length === 1)
  assert.ok(Math.abs(w.media.prepared[1].startSec - 60) < 1)
  assert.equal(w.media.currentId, 'a')
})

test('next, previous, removing the current file, stopping at the receiver', async () => {
  const w = queue('a', 'b', 'c')
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  await w.run({ type: 'media.next' })
  conn.status('playing', 20)
  await w.run({ type: 'media.previous' })
  assert.equal(conn.calls.at(-1), 'seek 0')
  await w.run({ type: 'media.previous' })
  assert.deepEqual(loads(w), ['a', 'b', 'a'])
  assert.equal((await w.run({ type: 'media.previous' })).ok, false)
  w.media.remove('a')
  await until(() => conn.calls.at(-1) === 'stop')
  assert.equal(w.manager.playback.state, 'idle')
  await w.run({ type: 'media.play', itemId: 'b' })
  conn.status('playing', 1)
  conn.status('idle')
  await until(() => w.media.currentId === null)
  assert.equal(w.session('tv')?.state, 'active')
})

test('switching between screen and files on one connection', async () => {
  const w = queue('a')
  w.add('page', 'browser')
  w.engineStart = async p => { setTimeout(() => p.emit('rtcState', 'connected'), 2) }
  await w.connect('page', SCREEN)
  const conn = w.conn('browser')
  assert.equal((await w.run({ type: 'media.play' })).ok, true)
  assert.deepEqual([w.pipelines[0].stopped, conn.channels[0].closed, conn.loads.length], [true, true, 1])
  assert.deepEqual(w.manager.selectedSource, MEDIA)
  await w.run({ type: 'source.select', source: SCREEN })
  assert.deepEqual([conn.calls, conn.channels.length, w.media.prepared[0].disposed], [['load', 'stop'], 2, true])
  assert.equal(w.session('page')?.transport, 'webrtc')
  // Back to the file: it goes on where it was left.
  await w.run({ type: 'source.select', source: MEDIA })
  conn.status('playing', 25)
  await w.run({ type: 'source.select', source: SCREEN })
  await w.run({ type: 'source.select', source: MEDIA })
  assert.ok(Math.abs(w.media.prepared.at(-1)!.startSec - 25) < 1)
  assert.equal(w.drivers.browser.connections.length, 1)
})

test('selecting an empty queue leaves the screen on; playing without receivers explains itself', async () => {
  const w = new World()
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  assert.equal((await w.run({ type: 'source.select', source: MEDIA })).ok, true)
  assert.deepEqual(w.session('tv')?.source, SCREEN)
  assert.equal((await w.run({ type: 'media.play' })).error, 'The queue is empty.')
  await w.manager.stopAll()
  w.media.items = [item('a')]
  const r = await w.run({ type: 'media.play' })
  assert.deepEqual([r.ok, r.errorCode], [false, 'invalid'])
  await w.connect('tv') // now it starts by itself
  assert.deepEqual(loads(w), ['a'])
})

test('subtitles: switched on the receiver when it knows the track, reloaded otherwise', async () => {
  const w = queue('a')
  w.media.items = [item('a', { subtitles: [{ id: 's1', label: 'English', language: 'en', origin: 'sidecar' }, { id: 's2', label: 'Deutsch', origin: 'embedded' }] })]
  w.media.how = i => ({
    request: { url: 'u', mime: 'video/mp4', kind: 'video', live: false, title: i.title, seekable: true, subtitles: [{ url: 's', label: 'English', language: 'en' }] },
  }) as Partial<PreparedMedia>
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  conn.status('playing', 10)
  await w.run({ type: 'media.setSubtitle', subtitleId: 's1' })
  assert.deepEqual([conn.calls.at(-1), w.media.subtitleId], ['subtitle 0', 's1'])
  await w.run({ type: 'media.setSubtitle', subtitleId: null })
  assert.equal(conn.calls.at(-1), 'subtitle null')
  await w.run({ type: 'media.setSubtitle', subtitleId: 's2' })
  assert.equal(conn.loads.length, 2)
  assert.ok(Math.abs(w.media.prepared[1].startSec - 10) < 1)
})

test('images stay until the next item is chosen', async () => {
  const w = queue('p')
  w.media.items = [item('p', { kind: 'image', durationSec: undefined, mime: 'image/jpeg' }), item('b')]
  await w.connect('tv', MEDIA)
  assert.equal(w.manager.playback.state, 'playing')
  await w.run({ type: 'media.pause' })
  assert.deepEqual(w.conn('cast').calls, ['load'])
  await w.run({ type: 'media.next' })
  assert.deepEqual(loads(w), ['p', 'b'])
})

test('a receiver that gave up reconnecting no longer speaks for the queue', async () => {
  const w = queue('a')
  w.add('tv2', 'dlna')
  await w.connect('tv', MEDIA)
  await w.connect('tv2', MEDIA)
  w.conn('cast').status('playing', 10)
  w.conn('dlna').status('playing', 10)
  w.drivers.cast.onConnect = async () => { throw new FarscreenError('unreachable', 'No answer.') }
  w.conn('cast').emit('closed', { byReceiver: false, reason: 'power cut' })
  await until(() => w.session('tv')?.state === 'error', 'giving up')
  await w.run({ type: 'media.pause' })
  assert.equal(w.conn('dlna').calls.at(-1), 'pause')
  assert.equal(w.manager.playback.state, 'paused')
  // Plain play resumes the receiver that is still there.
  assert.equal((await w.run({ type: 'media.resume' })).ok, true)
  assert.equal(w.conn('dlna').calls.at(-1), 'play')
  assert.equal(w.manager.playback.state, 'playing')
})

test('the next file fails: the previous one does not go on playing unseen', async () => {
  const w = queue('a', 'bad')
  w.media.how = i => (i.id === 'bad' ? { mode: 'unsupported', reason: 'The TV cannot play this format.' } as Partial<PreparedMedia> : {})
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  conn.status('playing', 30)
  const r = await w.run({ type: 'media.next' })
  assert.deepEqual([r.ok, r.errorCode], [false, 'unsupported'])
  await until(() => conn.calls.at(-1) === 'stop', 'stop of the previous file')
  assert.deepEqual([w.session('tv')?.state, conn.closed, w.media.prepared[0].disposed], ['error', false, true])
  // A newer load is never stopped by it.
  assert.equal((await w.run({ type: 'media.play', itemId: 'a' })).ok, true)
  await tick(10)
  assert.deepEqual(conn.calls, ['load', 'stop', 'load'])
})

test('subtitles: a receiver that got none is not reloaded when they change', async () => {
  const w = queue('a')
  w.media.items = [item('a', { subtitles: [{ id: 's1', label: 'English', language: 'en', origin: 'sidecar' }] })]
  await w.connect('tv', MEDIA)
  const conn = w.conn('cast')
  ;(conn as { setSubtitle?: unknown }).setSubtitle = undefined // like AirPlay
  conn.status('playing', 40)
  assert.equal((await w.run({ type: 'media.setSubtitle', subtitleId: 's1' })).ok, true)
  assert.equal((await w.run({ type: 'media.setSubtitle', subtitleId: null })).ok, true)
  await tick(10)
  assert.deepEqual([conn.loads.length, w.media.prepared.length], [1, 1])
})
