import assert from 'node:assert/strict'
import { test } from 'node:test'
import { DEFAULT_TIMEOUTS as ENGINE_TIMEOUTS } from '../../src/main/engine/client.ts'
import { planLive } from '../../src/main/sessions/plan.ts'
import { DEFAULT_TIMEOUTS as SESSION_TIMEOUTS } from '../../src/main/sessions/session.ts'
import { LIVE_STREAM_DEFAULTS } from '../../src/main/streams/index.ts'
import { CAPS, FarscreenError, SCREEN, WINDOW, World, tick, until } from './fakes.ts'

/** Browser receivers answer the peer connection on their own. */
function autoConnectRtc(w: World): void {
  w.engineStart = async p => {
    if (p.spec.output.kind === 'webrtc') setTimeout(() => p.emit('rtcState', 'connected'), 2)
  }
}

test('live stream to a Cast device: connect, stats, volume, disconnect', async () => {
  const w = new World()
  w.add('tv', 'cast')
  const seen: string[] = []
  w.manager.on('change', () => {
    const s = w.session('tv')?.state
    if (s && seen[seen.length - 1] !== s) seen.push(s)
  })
  await w.connect('tv') // falls back to the primary display
  assert.deepEqual(seen, ['connecting', 'active'])
  assert.deepEqual(w.manager.selectedSource, SCREEN)
  const load = w.conn('cast').loads[0]
  assert.equal(load.live, true)
  assert.equal(load.title, 'My PC')
  assert.deepEqual(w.streams[0].request.input, { kind: 'desktop', sourceId: 'screen:0:0', audio: true })
  assert.equal(w.session('tv')?.transport, 'live-http')
  w.streams[0].emit('stats', { fps: 30 })
  assert.equal(w.session('tv')?.stats?.fps, 30)
  w.conn('cast').emit('volume', 0.5, false)
  assert.equal(w.session('tv')?.volume, 0.5)
  await Promise.all([0.1, 0.2, 0.3, 0.4].map(level => w.run({ type: 'receiver.setVolume', receiverId: 'tv', level })))
  const sent = w.conn('cast').calls.filter(c => c.startsWith('volume'))
  assert.equal(sent[sent.length - 1], 'volume 0.4')
  assert.ok(sent.length <= 2, 'intermediate slider positions are skipped')
  assert.equal(w.registry.isInUse('tv'), true)
  await w.run({ type: 'receiver.disconnect', receiverId: 'tv' })
  assert.deepEqual([w.conn('cast').closed, w.streams[0].stopped, w.manager.list().length, w.registry.isInUse('tv')], [true, true, 0, false])
})

test('receivers with equal needs share a stream, and a source switch happens in place', async () => {
  const w = new World()
  w.add('a', 'cast')
  w.add('bb', 'cast')
  await Promise.all([w.connect('a', SCREEN), w.connect('bb', SCREEN)])
  assert.equal(w.streams.length, 1)
  assert.deepEqual(await w.run({ type: 'source.select', source: WINDOW }), { ok: true })
  assert.equal(w.streams.length, 1)
  assert.equal(w.streams[0].updates.length, 1)
  assert.deepEqual(w.manager.list().map(s => s.source), [WINDOW, WINDOW])
  assert.equal(w.drivers.cast.connections.every(c => c.loads.length === 1), true)
  // The new window has another size: the encoder says the receivers must load again.
  w.streams[0].emit('reload', null)
  await until(() => w.drivers.cast.connections.every(c => c.loads.length === 2), 'reload')
  assert.equal(w.streams[0].stopped, false)
  // Only one of them moves on: it gets a stream of its own.
  await w.connect('a', SCREEN)
  assert.equal(w.streams.length, 2)
  assert.equal(w.streams[0].stopped, false)
  await w.run({ type: 'receiver.disconnect', receiverId: 'bb' })
  assert.equal(w.streams[0].stopped, true)
  assert.equal(w.streams[1].stopped, false)
})

test('cancel while connecting: the late connection is closed and nothing is left', async () => {
  const w = new World()
  w.add('tv', 'cast')
  let release: () => void = () => {}
  w.drivers.cast.onConnect = () => new Promise(r => { release = r })
  const pending = w.run({ type: 'receiver.connect', receiverId: 'tv' })
  await tick()
  assert.equal(w.session('tv')?.state, 'connecting')
  const stopped = w.run({ type: 'receiver.disconnect', receiverId: 'tv' })
  assert.equal(w.manager.list().length, 0)
  assert.equal((await pending).errorCode, 'cancelled')
  // Connecting again at once waits for the old attempt to be cleaned up.
  const again = w.run({ type: 'receiver.connect', receiverId: 'tv' })
  await tick()
  release()
  await stopped
  await until(() => w.drivers.cast.connections.length === 1)
  release()
  assert.equal((await again).ok, true)
  assert.deepEqual(w.drivers.cast.connections.map(c => c.closed), [true, false])
  assert.equal(w.streams.length, 1)
  assert.deepEqual(w.notices.list(), [])
})

test('switching quickly: only the last source is shown', async () => {
  const w = new World()
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  const conn = w.conn('cast')
  conn.onLoad = () => tick(10)
  const results = await Promise.all([
    w.run({ type: 'source.select', source: { kind: 'audio' } }),
    w.run({ type: 'source.select', source: WINDOW }),
    w.run({ type: 'source.select', source: { kind: 'audio' } }),
  ])
  assert.deepEqual(results.map(r => r.ok), [true, true, true])
  assert.deepEqual(w.session('tv')?.source, { kind: 'audio' })
  const live = w.streams.filter(s => !s.stopped)
  assert.equal(live.length, 1)
  assert.deepEqual(live[0].request.input, { kind: 'audio' })
  assert.equal(live[0].request.video, null)
})

test('WebRTC: signalling in both directions, in-place switch, settings, pause', async () => {
  const w = new World()
  w.add('page', 'browser')
  const pending = w.connect('page', SCREEN)
  await until(() => (w.conn('browser')?.channels.length ?? 0) > 0)
  const [channel] = w.conn('browser').channels
  channel.emit('signal', { type: 'answer', sdp: 'early' }) // before the pipeline handle is there
  await until(() => w.pipelines.length > 0)
  await tick()
  const [p] = w.pipelines
  p.emit('rtcSignal', { type: 'offer', sdp: 'x' })
  assert.equal(w.session('page')?.state, 'connecting')
  p.emit('rtcState', 'connected')
  await pending
  assert.deepEqual(channel.sent, [{ type: 'offer', sdp: 'x' }])
  assert.deepEqual(p.signals, [{ type: 'answer', sdp: 'early' }])
  assert.deepEqual([w.session('page')?.state, w.session('page')?.latency], ['active', 'realtime'])
  await w.run({ type: 'source.select', source: WINDOW })
  assert.equal(p.updates.length, 1)
  w.changeSettings({ quality: 'max', underscanPercent: 5 })
  await tick(300)
  assert.equal(p.updates.length, 2)
  assert.equal((p.updates[1].video as { underscanPercent: number }).underscanPercent, 5)
  await w.run({ type: 'session.pause', receiverId: 'page' })
  assert.deepEqual([p.paused, channel.paused, w.session('page')?.state], [[true], [true], 'paused'])
  // A new source shows up unfrozen.
  await w.run({ type: 'source.select', source: SCREEN })
  assert.deepEqual([p.paused, w.session('page')?.state], [[true, false], 'active'])
  assert.equal(w.pipelines.length, 1)
  await w.manager.stopAll()
  assert.deepEqual([p.stopped, channel.closed], [true, true])
})

test('sendAudio switched off needs a new peer connection', async () => {
  const w = new World()
  autoConnectRtc(w)
  w.add('page', 'browser')
  await w.connect('page', SCREEN)
  w.changeSettings({ sendAudio: false })
  await until(() => w.pipelines.length === 2, 'new pipeline')
  assert.equal(w.pipelines[0].stopped, true)
  assert.equal(w.pipelines[1].spec.audio, null)
})

test('WebRTC that never connects fails with a sentence and releases everything', async () => {
  const w = new World()
  w.add('page', 'browser')
  const r = await w.run({ type: 'receiver.connect', receiverId: 'page', source: SCREEN })
  assert.equal(r.errorCode, 'unreachable')
  assert.deepEqual([w.pipelines[0].stopped, w.conn('browser').closed, w.session('page')?.state], [true, true, 'error'])
  assert.equal(w.notices.list().length, 1)
  assert.equal(w.registry.isInUse('page'), false)
  autoConnectRtc(w)
  await w.connect('page', SCREEN)
  assert.equal(w.session('page')?.state, 'active')
})

test('AirPlay speaker gets the sound of the screen as PCM', async () => {
  const w = new World()
  w.changeSettings({ sendAudio: false })
  w.add('speaker', 'airplay')
  await w.connect('speaker', SCREEN)
  const [p] = w.pipelines
  const [sink] = w.conn('airplay').sinks
  assert.deepEqual([p.spec.input, p.spec.output], [{ kind: 'audio' }, { kind: 'pcm', sampleRate: 44100, blockFrames: 352 }])
  p.emit('pcm', { frameIndex: 0, frames: 352, silent: false }, Buffer.alloc(4))
  assert.equal(sink.written, 1)
  // Another window makes the same sound: nothing to do.
  await w.run({ type: 'source.select', source: WINDOW })
  assert.equal(p.updates.length, 0)
  await w.run({ type: 'session.pause', receiverId: 'speaker' })
  assert.deepEqual([p.paused, sink.flushed], [[true], 1])
  await w.run({ type: 'receiver.disconnect', receiverId: 'speaker' })
  assert.deepEqual([p.stopped, sink.closed], [true, true])
})

test('password: prompt, wrong attempt, success is stored', async () => {
  const w = new World()
  w.add('tv', 'cast', { auth: 'password' })
  w.drivers.cast.onConnect = async (_r, c) => {
    if (!c?.password) throw new FarscreenError('auth-required', 'needs password')
    if (c.password !== 'right') throw new FarscreenError('auth-failed', 'Wrong password.')
  }
  assert.equal((await w.run({ type: 'receiver.connect', receiverId: 'tv' })).ok, true)
  assert.deepEqual(w.manager.authPrompt, { receiverId: 'tv', kind: 'password' })
  const wrong = await w.run({ type: 'receiver.submitAuth', receiverId: 'tv', secret: 'nope' })
  assert.deepEqual([wrong.ok, wrong.errorCode], [false, 'auth-failed'])
  assert.deepEqual(w.manager.authPrompt, { receiverId: 'tv', kind: 'password', error: 'Wrong password.' })
  assert.equal(w.store.credentials.size, 0)
  assert.equal((await w.run({ type: 'receiver.submitAuth', receiverId: 'tv', secret: 'right' })).ok, true)
  assert.equal(w.manager.authPrompt, null)
  assert.equal(w.session('tv')?.state, 'active')
  assert.deepEqual(w.store.credentials.get('tv'), { password: 'right' })
  assert.equal(w.registry.get('tv')?.paired, true)
})

test('PIN pairing: new code after a wrong one, cancel ends the session', async () => {
  const w = new World()
  w.add('atv', 'airplay', { auth: 'pin' })
  const d = w.drivers.airplay
  const flows: Array<{ cancelled: boolean }> = []
  d.onConnect = async (_r, c) => {
    if (!c?.pairing) throw new FarscreenError('auth-required', 'pair first')
  }
  d.beginPairing = async () => {
    const flow = { cancelled: false }
    flows.push(flow)
    return {
      submit: async code => {
        if (code !== '1234') throw new FarscreenError('auth-failed', 'That code was wrong.')
        return { pairing: { key: 'k' } }
      },
      cancel: () => { flow.cancelled = true },
    }
  }
  assert.equal((await w.run({ type: 'receiver.connect', receiverId: 'atv' }, 'remote')).errorCode, 'auth-required')
  await w.run({ type: 'receiver.submitAuth', receiverId: 'atv', secret: '0000' })
  assert.equal(flows.length, 2)
  assert.equal(w.manager.authPrompt?.error, 'That code was wrong.')
  assert.equal((await w.run({ type: 'receiver.submitAuth', receiverId: 'atv', secret: ' 1234 ' })).ok, true)
  assert.equal(w.session('atv')?.state, 'active')
  assert.deepEqual(w.store.credentials.get('atv'), { pairing: { key: 'k' } })
  await w.manager.stopAll()

  w.store.credentials.clear()
  await w.run({ type: 'receiver.connect', receiverId: 'atv' })
  await w.run({ type: 'receiver.cancelAuth', receiverId: 'atv' })
  await tick()
  assert.deepEqual([w.manager.list().length, w.manager.authPrompt, flows[2].cancelled, w.notices.list().length], [0, null, true, 0])
})

test('network loss: reconnects, then gives up after several attempts', async () => {
  const w = new World({ healthyMs: 10_000 })
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  w.conn('cast').emit('closed', { byReceiver: false, reason: 'ECONNRESET' })
  assert.equal(w.session('tv')?.state, 'reconnecting')
  assert.equal(w.streams[0].stopped, true)
  await until(() => w.session('tv')?.state === 'active', 'reconnect')
  assert.equal(w.drivers.cast.connections.length, 2)
  w.drivers.cast.onConnect = async () => { throw new FarscreenError('unreachable', 'No answer.') }
  w.conn('cast').emit('closed', { byReceiver: false, reason: 'gone' })
  await until(() => w.session('tv')?.state === 'error', 'giving up')
  assert.equal(w.session('tv')?.errorCode, 'unreachable')
  assert.equal(w.notices.list().filter(n => n.level === 'error').length, 1)
  // Disappearing from the network clears the failed entry.
  w.registry.remove('tv')
  await tick()
  assert.equal(w.manager.list().length, 0)
})

test('receiver back online ends the waiting time early; disconnect cancels it', async () => {
  const w = new World({ backoffMs: [60_000] })
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  w.conn('cast').emit('closed', { byReceiver: false, reason: '' })
  w.registry.markOffline('tv')
  w.add('tv', 'cast')
  await until(() => w.session('tv')?.state === 'active', 'early reconnect')
  w.conn('cast').emit('closed', { byReceiver: false, reason: '' })
  await w.run({ type: 'receiver.disconnect', receiverId: 'tv' })
  assert.equal(w.manager.list().length, 0)
})

test('ended by the receiver: no reconnect', async () => {
  const w = new World()
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  w.conn('cast').emit('closed', { byReceiver: true, reason: 'other sender' })
  await tick(20)
  assert.equal(w.manager.list().length, 0)
  assert.equal(w.drivers.cast.connections.length, 1)
  assert.equal(w.notices.list()[0].level, 'info')
})

test('receiver stops playing or falls behind: the stream is started again', async () => {
  const w = new World()
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  const conn = w.conn('cast')
  conn.status('ended') // leftover of whatever played before
  await tick(10)
  assert.equal(conn.loads.length, 1)
  conn.status('playing')
  conn.status('error')
  await until(() => conn.loads.length === 2, 'second load')
  assert.equal(conn.closed, false)
  await until(() => w.session('tv')?.state === 'active')
  w.streams[1].emit('reload', '10.9.9.9')
  await tick(10)
  assert.equal(conn.loads.length, 2)
  w.streams[1].emit('reload', w.registry.get('tv')!.host)
  await until(() => conn.loads.length === 3, 'third load')
})

test('engine failure is retried, a closed window ends its sessions', async () => {
  const w = new World()
  autoConnectRtc(w)
  w.add('page', 'browser')
  w.add('tv', 'cast')
  await w.connect('page', WINDOW)
  await w.connect('tv', SCREEN)
  w.pipelines[0].emit('state', 'error', 'GPU process crashed')
  assert.equal(w.session('page')?.state, 'reconnecting')
  await until(() => w.session('page')?.state === 'active')
  // Capture ended although the window is still listed: try again.
  w.pipelines[1].emit('state', 'ended')
  await until(() => w.pipelines.length === 3 && w.session('page')?.state === 'active')
  w.sourceList = w.sourceList.filter(s => s.kind === 'display')
  w.pipelines[2].emit('state', 'ended')
  await until(() => w.manager.list().length === 1)
  assert.equal(w.manager.list()[0].receiverId, 'tv')
  assert.ok(w.notices.list().some(n => /window .* closed/.test(n.text)))
})

test('a screen whose position another monitor took is disconnected; one that keeps ending is given up', async () => {
  const w = new World()
  autoConnectRtc(w)
  w.sourceList = [
    { kind: 'display', sourceId: 'screen:0:0', name: 'Built-in', displayId: '1', primary: true, thumbVersion: 0 },
    { kind: 'display', sourceId: 'screen:1:0', name: 'Dell', displayId: '2', thumbVersion: 0 },
  ]
  w.add('page', 'browser')
  await w.connect('page', { kind: 'display', sourceId: 'screen:1:0', displayId: '2' })
  // The Dell is unplugged and a projector shows up as screen:1:0.
  w.sourceList = [w.sourceList[0]!, { kind: 'display', sourceId: 'screen:1:0', name: 'Projector', displayId: '3', thumbVersion: 0 }]
  w.pipelines[0].emit('state', 'ended')
  await until(() => w.manager.list().length === 0)
  assert.equal(w.pipelines.length, 1, 'the projector was not captured instead')
  assert.ok(w.notices.list().some(n => n.text === 'The screen you were sending was disconnected.'))

  // Still listed with the same monitor: captured again, but not forever.
  await w.connect('page', { kind: 'display', sourceId: 'screen:0:0', displayId: '1' })
  for (let i = 0; i < 3; i++) {
    const n = w.pipelines.length
    w.pipelines[n - 1].emit('state', 'ended')
    await until(() => w.pipelines.length === n + 1 && w.session('page')?.state === 'active', `recapture ${i + 1}`)
  }
  w.pipelines.at(-1)!.emit('state', 'ended')
  await until(() => w.manager.list().length === 0)
  assert.ok(w.notices.list().some(n => /keeps stopping/.test(n.text)))
})

test('a source that ends while its capture starts: captured again when still listed, else the session ends', async () => {
  const w = new World()
  autoConnectRtc(w)
  w.add('page', 'browser')
  // The window closes during engine.start (the pipeline reports 'ended' before it runs).
  const connects = w.engineStart
  let failures = 1
  w.engineStart = async p => {
    if (failures-- > 0) throw new FarscreenError('closed', 'The capture ended.')
    await connects(p)
  }
  await w.connect('page', WINDOW).catch(() => undefined)
  // Still listed: tried again, not shown as an error.
  await until(() => w.session('page')?.state === 'active', 'captured again')
  assert.equal(w.pipelines.length, 2)
  assert.equal(w.notices.list().some(n => n.level === 'error'), false)

  // Its capture ends while it is still listed; while starting again it closes for good.
  w.engineStart = async () => {
    w.sourceList = w.sourceList.filter(s => s.kind === 'display')
    throw new FarscreenError('closed', 'The capture ended.')
  }
  w.pipelines[1].emit('state', 'ended')
  await until(() => w.manager.list().length === 0, 'session ended')
  assert.equal(w.pipelines.length, 3, 'one more start was tried')
  assert.ok(w.notices.list().some(n => /window .* closed/.test(n.text)))
  assert.equal(w.notices.list().some(n => n.level === 'error'), false, 'no engine error shown')
})

test('capture start limits exceed the engine\'s and the streams\' own, so their errors reach the user', () => {
  assert.ok(SESSION_TIMEOUTS.captureStartMs > ENGINE_TIMEOUTS.startMs + LIVE_STREAM_DEFAULTS.initTimeoutMs)
  assert.ok(SESSION_TIMEOUTS.engineReadyMs > ENGINE_TIMEOUTS.bootMs)
})

test('a frozen receiver does not freeze others that share its stream', async () => {
  const w = new World()
  w.add('a', 'cast')
  w.add('bb', 'cast')
  await Promise.all([w.connect('a', SCREEN), w.connect('bb', SCREEN)])
  const [a, b] = w.drivers.cast.connections
  await w.run({ type: 'session.pause', receiverId: a.receiverId })
  assert.deepEqual([a.calls, b.calls, w.streams[0].paused], [['load', 'pause'], ['load'], []])
  await w.run({ type: 'session.resume', receiverId: a.receiverId })
  assert.deepEqual(a.calls, ['load', 'pause', 'load'])
  assert.equal(w.session(a.receiverId)?.state, 'active')
})

test('a receiver paused on its own that is dropped for not reading stays paused (no reconnect loop)', async () => {
  const w = new World()
  w.add('a', 'dlna')
  w.add('bb', 'dlna')
  await Promise.all([w.connect('a', SCREEN), w.connect('bb', SCREEN)])
  const of = (id: string) => w.drivers.dlna.connections.find(c => c.receiverId === id)!
  const [a, b] = [of('a'), of('bb')]
  assert.equal(w.streams.length, 1)
  a.status('playing')
  await w.run({ type: 'session.pause', receiverId: 'a' })
  // A paused TV stops reading; the shared stream drops it once it is too far behind.
  w.streams[0].emit('reload', w.registry.get('a')!.host)
  a.status('error') // what a TV reports when its connection is cut while paused
  await tick(30)
  assert.deepEqual([w.drivers.dlna.connections.length, a.calls, b.calls], [2, ['load', 'pause'], ['load']])
  assert.equal(w.session('a')?.state, 'paused')
  assert.equal(w.streams[0].stopped, false)
  await w.run({ type: 'session.resume', receiverId: 'a' })
  assert.deepEqual([a.calls, w.session('a')?.state], [['load', 'pause', 'load'], 'active'])
  // Once it plays again, falling behind is a real problem and starts it over.
  w.streams[0].emit('reload', w.registry.get('a')!.host)
  await until(() => a.loads.length === 3 || w.drivers.dlna.connections.length === 3, 'reload after resume')
})

test('unsupported source keeps the connection, stopAll during start leaves nothing behind', async () => {
  const w = new World()
  w.add('tv', 'cast')
  await w.connect('tv', SCREEN)
  const formats = w.drivers.cast.liveFormats
  w.drivers.cast.liveFormats = () => []
  const r = await w.run({ type: 'source.select', source: WINDOW })
  assert.deepEqual([r.ok, r.errorCode, w.session('tv')?.state, w.conn('cast').closed], [false, 'unsupported', 'error', false])
  w.drivers.cast.liveFormats = formats
  assert.equal((await w.run({ type: 'source.select', source: SCREEN })).ok, true)
  assert.equal(w.drivers.cast.connections.length, 1)

  w.add('page', 'browser')
  w.add('speaker', 'airplay')
  w.engineStart = () => tick(8)
  const pending = [w.run({ type: 'receiver.connect', receiverId: 'page' }), w.run({ type: 'receiver.connect', receiverId: 'speaker' })]
  await until(() => w.pipelines.length === 2, 'both captures starting')
  await w.manager.stopAll()
  for (const p of await Promise.all(pending)) assert.equal(p.ok, false)
  await tick(10)
  assert.equal(w.manager.list().length, 0)
  assert.ok(w.pipelines.every(p => p.stopped) && w.streams.every(s => s.stopped))
  assert.ok(Object.values(w.drivers).every(d => d.connections.every(c => c.closed)))
  await w.manager.dispose()
})

test('nobody fetches the stream: the user is told about the firewall', async () => {
  const w = new World()
  w.add('tv', 'cast')
  const shown = w.connect('tv', SCREEN)
  await until(() => w.streams.length === 1)
  await shown
  // Another device fetching the same stream says nothing about this receiver's firewall path.
  w.streams[0].emit('fetch', '10.0.0.99')
  await until(() => w.notices.list().some(n => /firewall/.test(n.text)))
  w.add('tv2', 'cast')
  const before = w.notices.list().length
  const pending = w.connect('tv2', WINDOW)
  await until(() => w.streams.length === 2)
  await pending
  // tv2 is at 10.0.0.3; the stream server writes IPv4-mapped addresses without the prefix.
  w.streams[1].emit('fetch', '::ffff:10.0.0.3')
  await tick(60)
  assert.equal(w.notices.list().length, before)
})

test('commands reject nonsense', async () => {
  const w = new World()
  w.add('tv', 'cast')
  for (const source of [{ kind: 'display', sourceId: 'window:1:0' }, { kind: 'x' }, null, { kind: 'window' }]) {
    assert.equal((await w.run({ type: 'source.select', source: source as never })).errorCode, 'invalid')
  }
  assert.equal((await w.run({ type: 'receiver.connect', receiverId: 'ghost' })).errorCode, 'unreachable')
  assert.equal((await w.run({ type: 'receiver.setVolume', receiverId: 'tv', level: 1 })).errorCode, 'invalid')
  assert.equal((await w.run({ type: 'receiver.submitAuth', receiverId: 'tv', secret: 'x' })).errorCode, 'invalid')
})

test('planning respects limits of the receiver and falls back to a silent picture', () => {
  const w = new World()
  w.add('tv', 'cast')
  const receiver = w.registry.get('tv')!
  const plan = planLive({
    source: SCREEN, receiver, capabilities: CAPS, pickFormat: f => f[0] ?? null,
    settings: { ...w.settings, quality: 'max', frameRate: 60, preferMotion: true },
    driver: {
      ...w.drivers.cast,
      liveLimits: () => ({ maxWidth: 1280, maxHeight: 720, maxFps: 30, maxVideoKbps: 5000 }),
      liveFormats: (_r, want) => (want.audio ? [] : [{ transport: 'live-http', container: 'mp4', videoCodec: 'h264', audioCodec: null }]),
    },
  })
  assert.deepEqual(plan.video, { maxWidth: 1280, maxHeight: 720, maxFps: 30, bitrateKbps: 5000, hint: 'motion', underscanPercent: 0 })
  assert.deepEqual([plan.audio, plan.input], [null, { kind: 'desktop', sourceId: SCREEN.sourceId, audio: false }])
  assert.throws(() => planLive({
    source: { kind: 'audio' }, receiver, capabilities: { ...CAPS, systemAudio: false }, pickFormat: f => f[0], settings: w.settings, driver: w.drivers.cast,
  }), /cannot be captured/)
})
