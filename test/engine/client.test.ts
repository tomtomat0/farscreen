import assert from 'node:assert/strict'
import { test } from 'node:test'
import { ENGINE_START_BUDGET_MS, PLAYER_FIRST_FRAME_MS, PLAYER_OPEN_MS, RECORDER_START_MS } from '../../src/capture/budgets.ts'
import { DEFAULT_TIMEOUTS, EngineClientCore } from '../../src/main/engine/client.ts'
import type { ClientTimeouts, EnginePortEvents } from '../../src/main/engine/client.ts'
import { isDisplayGone, rememberDisplays } from '../../src/main/engine/display-ids.ts'
import { isInsideDir, isSameFile } from '../../src/main/engine/file-urls.ts'
import { buildSources } from '../../src/main/engine/source-list.ts'
import type { BuildOptions, RawSource, Thumbnail } from '../../src/main/engine/source-list.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import type { EngineCapabilities, EngineRequest, PipelineSpec, RecorderChunkMeta } from '../../src/shared/engine.ts'
import { FarscreenError } from '../../src/shared/model.ts'

const CAPS: EngineCapabilities = { recorderFormats: [], systemAudio: true, rtcVideoCodecs: ['H264'] }
const tick = (ms = 0): Promise<void> => new Promise(resolve => setTimeout(resolve, ms))

class FakeEngine {
  readonly windows: Array<{ events: EnginePortEvents; sent: EngineRequest[]; destroyed: boolean }> = []
  autoReady = true
  /** Answers 'start' with 'running'. */
  autoRun = true
  readonly client: EngineClientCore

  constructor(timeouts: Partial<ClientTimeouts> = {}) {
    this.client = new EngineClientCore(
      events => {
        const window = { events, sent: [] as EngineRequest[], destroyed: false }
        this.windows.push(window)
        if (this.autoReady) queueMicrotask(() => events.onEvent({ ev: 'ready', capabilities: CAPS }))
        return {
          post: request => {
            window.sent.push(request)
            if (request.op === 'start' && this.autoRun) {
              events.onChunk(request.spec.id, meta(0), Uint8Array.of(0))
              events.onEvent({ ev: 'pipeline', pipelineId: request.spec.id, state: 'running', mimeType: 'video/mp4', width: 640, height: 360 })
              events.onChunk(request.spec.id, meta(1), Uint8Array.of(1))
            }
          },
          destroy: () => {
            window.destroyed = true
          },
        }
      },
      nullLogger,
      timeouts,
    )
  }

  get last() {
    return this.windows.at(-1)!
  }
}

const meta = (seq: number): RecorderChunkMeta => ({ seq, generation: 0, init: seq === 0, timecodeMs: 0 })
const spec = (id = ''): PipelineSpec => ({
  id,
  input: { kind: 'desktop', sourceId: 'screen:0:0', audio: false },
  video: { maxWidth: 1920, maxHeight: 1080, maxFps: 30, bitrateKbps: 4000, hint: 'detail', underscanPercent: 0 },
  audio: null,
  output: { kind: 'recorder', container: 'mp4', videoCodec: 'h264', audioCodec: null, timesliceMs: 250, keyFrameIntervalMs: 1000 },
})

test('creates the window once, on first use', async () => {
  const fake = new FakeEngine()
  assert.equal(fake.windows.length, 0)
  const [a, b] = await Promise.all([fake.client.whenReady(), fake.client.whenReady()])
  assert.equal(a, b)
  assert.equal(fake.windows.length, 1)
  fake.client.dispose()
  assert.equal(fake.last.destroyed, true)
  await assert.rejects(fake.client.whenReady(), { code: 'cancelled' })
})

test('start assigns an id and delivers chunks that were produced before the consumer subscribed', async () => {
  const fake = new FakeEngine()
  const handle = await fake.client.start(spec())
  assert.ok(handle.id)
  assert.equal(handle.spec.id, handle.id)
  assert.equal(handle.state, 'running')
  assert.deepEqual([handle.mimeType, handle.width, handle.height], ['video/mp4', 640, 360])
  await tick(5)
  const seqs: number[] = []
  handle.on('chunk', (m, data) => {
    assert.ok(Buffer.isBuffer(data))
    seqs.push(m.seq)
  })
  fake.last.events.onChunk(handle.id, meta(2), Uint8Array.of(2))
  assert.deepEqual(seqs, [])
  await tick()
  fake.last.events.onChunk(handle.id, meta(3), Uint8Array.of(3))
  assert.deepEqual(seqs, [0, 1, 2, 3])
  await assert.rejects(fake.client.start(spec(handle.id)), { code: 'invalid' })
  fake.client.dispose()
})

test('requests, merged spec, idempotent silent stop', async () => {
  const fake = new FakeEngine()
  const handle = await fake.client.start(spec('p'))
  const states: string[] = []
  handle.on('state', s => states.push(s))
  handle.update({ audio: { bitrateKbps: 128, muteLocal: false } })
  assert.equal(handle.spec.audio?.bitrateKbps, 128)
  assert.equal(handle.spec.video?.maxFps, 30)
  handle.setPaused(true)
  fake.last.events.onEvent({ ev: 'pipeline', pipelineId: 'p', state: 'paused' })
  fake.last.events.onEvent({ ev: 'pipeline', pipelineId: 'p', state: 'paused' })
  handle.restartRecorder()
  handle.stop()
  handle.stop()
  handle.setPaused(false)
  fake.last.events.onEvent({ ev: 'pipeline', pipelineId: 'p', state: 'running' })
  assert.deepEqual(states, ['paused'])
  assert.deepEqual(fake.last.sent.map(r => r.op), ['start', 'update', 'setPaused', 'restartRecorder', 'stop'])
  fake.client.dispose()
})

test('failed start rejects, ended source is reported', async () => {
  const fake = new FakeEngine()
  fake.autoRun = false
  const starting = fake.client.start(spec('p'))
  await tick()
  fake.last.events.onEvent({ ev: 'pipeline', pipelineId: 'p', state: 'error', error: 'The window is gone.' })
  await assert.rejects(starting, (err: unknown) => err instanceof FarscreenError && err.message === 'The window is gone.')

  fake.autoRun = true
  const handle = await fake.client.start(spec('p'))
  const states: unknown[] = []
  handle.on('state', (...args) => states.push(args))
  fake.last.events.onEvent({ ev: 'pipeline', pipelineId: 'p', state: 'ended', error: 'Closed.' })
  assert.deepEqual(states, [['ended', 'Closed.']])
  assert.equal(handle.state, 'ended')
  fake.client.dispose()
})

test('a source that ends while starting rejects as closed, not as an internal failure', async () => {
  const fake = new FakeEngine()
  fake.autoRun = false
  const starting = fake.client.start(spec('p'))
  await tick()
  fake.last.events.onEvent({ ev: 'pipeline', pipelineId: 'p', state: 'ended', error: 'The window is no longer available.' })
  await assert.rejects(starting, (err: unknown) => err instanceof FarscreenError && err.code === 'closed')
  fake.client.dispose()
})

test('main waits longer for a start than the engine needs to report its own failure', () => {
  // A file that opens slowly, then an encoder that does not start: the engine's message must win.
  assert.ok(ENGINE_START_BUDGET_MS >= PLAYER_OPEN_MS + PLAYER_FIRST_FRAME_MS + RECORDER_START_MS)
  assert.ok(DEFAULT_TIMEOUTS.startMs > ENGINE_START_BUDGET_MS)
})

test('a running screen capture never reopens on another display behind the same id', async () => {
  const fake = new FakeEngine()
  rememberDisplays([{ id: 'screen:0:0', display_id: '11' }, { id: 'screen:1:0', display_id: '22' }])
  const handle = await fake.client.start(spec('p')) // screen:0:0, display 11
  assert.deepEqual(fake.client.pinnedDisplays('screen:0:0'), ['11'])
  assert.equal(isDisplayGone('screen:0:0', ['11', '22'], fake.client.pinnedDisplays('screen:0:0')), false)
  // Display 11 is unplugged: until the list is refreshed the id still names it...
  assert.equal(isDisplayGone('screen:0:0', ['22'], fake.client.pinnedDisplays('screen:0:0')), true)
  // ...and afterwards it names display 22, which nobody chose.
  rememberDisplays([{ id: 'screen:0:0', display_id: '22' }])
  assert.equal(isDisplayGone('screen:0:0', ['22'], fake.client.pinnedDisplays('screen:0:0')), true)
  // A change of mode keeps the display: recovering is fine.
  rememberDisplays([{ id: 'screen:0:0', display_id: '11' }, { id: 'screen:1:0', display_id: '22' }])
  assert.equal(isDisplayGone('screen:0:0', ['11', '22'], fake.client.pinnedDisplays('screen:0:0')), false)

  // Switching to another screen pins that one; staying on the same id keeps the pin.
  handle.update({ input: { kind: 'desktop', sourceId: 'screen:1:0', audio: false } })
  assert.deepEqual(fake.client.pinnedDisplays('screen:1:0'), ['22'])
  assert.deepEqual(fake.client.pinnedDisplays('screen:0:0'), [])
  rememberDisplays([{ id: 'screen:1:0', display_id: '33' }])
  handle.update({ input: { kind: 'desktop', sourceId: 'screen:1:0', audio: true } })
  assert.deepEqual(fake.client.pinnedDisplays('screen:1:0'), ['22'])

  // Once nothing captures the id any more, it is chosen afresh.
  handle.stop()
  assert.deepEqual(fake.client.pinnedDisplays('screen:1:0'), [])
  assert.equal(isDisplayGone('screen:1:0', ['33']), false)
  fake.client.dispose()
})

test('file URLs from Node and Chromium match whatever the case of the drive letter', () => {
  const page = 'file:///c:/dev/farscreen/dist/capture/capture.html' // pathToFileURL('c:\\dev\\…')
  const root = 'file:///c:/dev/farscreen/dist/capture/'
  assert.ok(isSameFile('file:///C:/dev/farscreen/dist/capture/capture.html', page))
  assert.ok(isSameFile('file:///C:/dev/farscreen/dist/capture/capture.html#x', page))
  assert.ok(isInsideDir('file:///C:/dev/farscreen/dist/capture/capture.js', root))
  assert.ok(isInsideDir('file:///C:/dev/farscreen/dist/capture/pcm-worklet.js', root))
  assert.ok(!isSameFile('file:///C:/dev/farscreen/dist/ui/index.html', page))
  assert.ok(!isSameFile('http://127.0.0.1/dev/farscreen/dist/capture/capture.html', page))
  assert.ok(!isInsideDir('file:///C:/dev/farscreen/dist/ui/index.js', root))
  assert.ok(!isInsideDir('file:///C:/dev/farscreen/dist/capture/../ui/index.js', root))
  assert.ok(!isInsideDir('file:///C:/dev/farscreen/dist/capture-other/x.js', root))
  assert.ok(!isInsideDir('not a url', root))
})

test('crash fails running and starting pipelines, emits lost, and the next use gets a new window', async () => {
  const fake = new FakeEngine()
  let lost = 0
  fake.client.on('lost', () => lost++)
  const running = await fake.client.start(spec('a'))
  const states: string[] = []
  running.on('state', s => states.push(s))
  fake.autoRun = false
  const starting = fake.client.start(spec('b'))
  await tick()
  const old = fake.last
  old.events.onGone('crashed')
  old.events.onGone('closed')
  await assert.rejects(starting, FarscreenError)
  assert.deepEqual(states, ['error'])
  assert.equal(lost, 1)
  assert.equal(old.destroyed, true)
  assert.equal(fake.client.capabilities, null)

  fake.autoRun = true
  const again = await fake.client.start(spec('a'))
  assert.equal(fake.windows.length, 2)
  // Stragglers of the dead window must not reach the new pipeline of the same name.
  old.events.onEvent({ ev: 'pipeline', pipelineId: 'a', state: 'error', error: 'old' })
  assert.equal(again.state, 'running')
  fake.client.dispose()
})

test('window that cannot boot, and engine that hangs', async () => {
  const fake = new FakeEngine({ bootMs: 20, startMs: 20, pingMs: 20 })
  fake.autoReady = false
  await assert.rejects(fake.client.whenReady(), FarscreenError)
  fake.autoReady = true
  fake.autoRun = false
  let lost = 0
  fake.client.on('lost', () => lost++)
  await assert.rejects(fake.client.start(spec('p')), /did not start in time/)
  assert.equal(fake.last.sent.at(-1)!.op, 'capabilities')
  await tick(40)
  assert.equal(lost, 1)
  fake.client.dispose()
})

test('dispose while starting rejects the start', async () => {
  const fake = new FakeEngine()
  fake.autoRun = false
  const starting = fake.client.start(spec('p'))
  await tick()
  fake.client.dispose()
  await assert.rejects(starting, { code: 'cancelled' })
})

test('previews are versioned, filtered and requested again after a crash', async () => {
  const fake = new FakeEngine()
  fake.client.setPreviewSources(['screen:0:0'], 1000, 320)
  assert.equal(fake.windows.length, 0)
  await fake.client.whenReady()
  assert.equal(fake.last.sent[0]!.op, 'previews')
  const post = (sourceId: string): void =>
    fake.last.events.onEvent({ ev: 'preview', sourceId, jpegBase64: Buffer.from('x').toString('base64'), width: 1, height: 1 })
  post('screen:0:0')
  post('window:1:0')
  const first = fake.client.getPreview('screen:0:0')!
  assert.equal(first.jpeg.toString(), 'x')
  assert.equal(fake.client.getPreview('window:1:0'), null)
  post('screen:0:0')
  assert.ok(fake.client.getPreview('screen:0:0')!.version > first.version)
  fake.last.events.onGone('crashed')
  await fake.client.whenReady()
  assert.equal(fake.last.sent[0]!.op, 'previews')
  fake.client.setPreviewSources([], 1000, 320)
  assert.equal(fake.client.getPreview('screen:0:0'), null)
  fake.client.dispose()
})

test('source list', () => {
  const thumbnails = new Map<string, Thumbnail>()
  const raw: RawSource[] = [
    { id: 'screen:0:0', name: 'Screen 1', display_id: '11', jpeg: Buffer.from('a') },
    { id: 'screen:1:0', name: 'Screen 2', display_id: '22', jpeg: Buffer.from('b') },
    { id: 'screen:2:0', name: 'Screen 3', display_id: '33', jpeg: null },
    { id: 'window:100:0', name: 'Notes ', display_id: '', jpeg: Buffer.from('c') },
    { id: 'window:200:0', name: 'Farscreen', display_id: '', jpeg: null },
    { id: 'window:300:0', name: '', display_id: '', jpeg: null },
  ]
  const display = (id: number, label: string, internal = false) => ({ id, label, internal, size: { width: 1600, height: 1067 }, scaleFactor: 1.5 })
  const options: BuildOptions = {
    displays: [display(11, 'DELL'), display(22, 'LQ144P1JX01', true), display(33, 'IddSampleDriver')],
    primaryId: 22,
    ownIds: ['window:200:1'],
    isVirtual: name => name.startsWith('Idd'),
    thumbnails,
  }
  const list = buildSources(raw, options)
  assert.deepEqual(list.map(s => s.name), ['Built-in display', 'DELL', 'IddSampleDriver', 'Notes'])
  assert.equal(list[0]!.primary, true)
  assert.deepEqual([list[1]!.width, list[1]!.height], [2400, 1601])
  assert.equal(list[2]!.virtual, true)
  assert.equal(list[1]!.virtual, undefined)
  assert.equal(list[3]!.thumbVersion, 1)
  raw[3]!.jpeg = Buffer.from('changed')
  raw[0]!.jpeg = null
  const second = buildSources(raw, options)
  assert.equal(second[3]!.thumbVersion, 2)
  assert.equal(second[1]!.thumbVersion, 1)
  assert.equal(thumbnails.get('screen:0:0')!.jpeg.toString(), 'a')
  buildSources(raw.slice(0, 1), options)
  assert.equal(thumbnails.has('window:100:0'), false)

  const twins = buildSources(raw.slice(0, 2), { ...options, displays: [display(11, 'DELL'), display(22, 'DELL')] })
  assert.deepEqual(twins.map(s => s.name), ['DELL (1)', 'DELL (2)'])

  rememberDisplays(raw)
  assert.equal(isDisplayGone('screen:1:0', ['11', '22']), false)
  assert.equal(isDisplayGone('screen:1:0', ['11']), true)
  assert.equal(isDisplayGone('screen:9:0', ['11']), false)
})
