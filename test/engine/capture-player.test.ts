/**
 * Engine pipelines with a played file, run against minimal stand-ins for the browser objects they
 * touch: a <video> element that records what it is told, an audio graph and a peer connection
 * that do nothing.
 */
import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { EngineEvent, PipelineSpec } from '../../src/shared/engine.ts'

class FakeVideo extends EventTarget {
  crossOrigin: string | null = null
  preload = ''
  src = ''
  paused = true
  ended = false
  seeking = false
  readyState = 0
  duration = 100
  error = null
  readonly log: string[] = []
  private time = 0

  get currentTime(): number {
    return this.time
  }

  set currentTime(value: number) {
    this.time = value
    this.log.push(`seek ${value}`)
  }

  play(): Promise<void> {
    this.paused = false
    this.ended = false
    this.log.push('play')
    return Promise.resolve()
  }

  pause(): void {
    this.paused = true
    this.log.push('pause')
  }

  load(): void {}
  removeAttribute(): void {}
  requestVideoFrameCallback(): number {
    return 0 // a paused element presents nothing
  }

  /** The browser finished reading the start of the file. */
  loaded(): void {
    this.readyState = 4
    this.dispatchEvent(new Event('loadedmetadata'))
    this.dispatchEvent(new Event('loadeddata'))
  }
}

class FakeNode {
  connect(): void {}
  disconnect(): void {}
}

const videos: FakeVideo[] = []
const g = globalThis as Record<string, unknown>
g.window = globalThis
g.farscreenEngine = { sendEvent() {}, sendChunk() {}, sendPcm() {}, onRequest() {}, prepareCapture: async () => {} }
g.document = {
  createElement() {
    const video = new FakeVideo()
    videos.push(video)
    return video
  },
}
Object.defineProperty(globalThis.navigator, 'mediaDevices', { value: { addEventListener() {} }, configurable: true })
g.AudioContext = class { state = 'running'; currentTime = 0; onstatechange = null; resume = async () => {}; suspend = async () => {} }
g.GainNode = class extends FakeNode {}
g.MediaElementAudioSourceNode = class extends FakeNode {}
g.HTMLMediaElement = { HAVE_METADATA: 1, HAVE_FUTURE_DATA: 3 }
g.MediaError = { MEDIA_ERR_NETWORK: 2, MEDIA_ERR_DECODE: 3 }
g.VideoFrame = class {
  readonly displayWidth = 640
  readonly displayHeight = 360
  close(): void {}
}
g.RTCPeerConnection = class {
  signalingState = 'stable'
  connectionState = 'new'
  onicecandidate = null
  onconnectionstatechange = null
  createOffer = async () => ({ type: 'offer', sdp: 'v=0' })
  setLocalDescription = async () => {}
  getStats = async () => new Map()
  close(): void {}
}

const { Pipeline } = await import('../../src/capture/pipeline.ts')
const { acquirePlayer } = await import('../../src/capture/player.ts')

const until = async (check: () => boolean): Promise<void> => {
  for (let i = 0; i < 200 && !check(); i++) await new Promise(resolve => setTimeout(resolve, 5))
  assert.ok(check(), 'timed out')
}

const input = (name: string) => ({ kind: 'player' as const, url: `http://127.0.0.1:1/${name}`, hasVideo: false })

test('a new file waits for play, and actions sent after a switch reach the new file', async () => {
  videos.length = 0
  const events: EngineEvent[] = []
  const sink = { event: (e: EngineEvent) => events.push(e), chunk() {}, pcm() {} }
  const spec: PipelineSpec = { id: 'p', input: input('a.mp3'), video: null, audio: null, output: { kind: 'webrtc' } }
  const pipeline = new Pipeline(spec, sink, () => {})
  pipeline.start()

  await until(() => videos.length === 1)
  const [a] = videos
  a.loaded()
  await until(() => events.some(e => e.ev === 'pipeline' && e.state === 'running'))
  // Main has not said 'play' yet: the receiver may still be loading.
  assert.deepEqual(a.log, [])
  pipeline.player({ action: 'play' })
  await until(() => a.log.length > 0)
  assert.deepEqual(a.log, ['play'])

  // A plays to its end; the queue moves on to B, which main starts from the beginning.
  a.paused = true
  a.ended = true
  pipeline.update({ input: input('b.mp3') })
  pipeline.player({ action: 'seek', positionSec: 0 })
  pipeline.player({ action: 'play' })
  await until(() => videos.length === 2)
  const b = videos[1]
  await new Promise(resolve => setTimeout(resolve, 20))
  assert.deepEqual(a.log, ['play'], 'nothing may restart the finished file')
  assert.deepEqual(b.log, [], 'B is still opening')

  b.loaded()
  await until(() => b.log.length >= 2)
  assert.deepEqual(b.log, ['seek 0', 'play'])
  assert.deepEqual(a.log, ['play', 'pause'], 'A was only let go')
  pipeline.stop()
})

test('a file with pictures has its first one before anyone presses play', async () => {
  videos.length = 0
  const opening = acquirePlayer('http://127.0.0.1:1/c.mp4', true, { onPlayer() {} })
  await until(() => videos.length === 1)
  videos[0].loaded()
  const held = await opening
  assert.notEqual(held.frames.latest, null)
  assert.deepEqual(videos[0].log, [])
  held.release()
})

test('the player only seeks when told to seek, even from the end: playing is main\'s call', async () => {
  videos.length = 0
  const opening = acquirePlayer('http://127.0.0.1:1/d.mp3', false, { onPlayer() {} })
  await until(() => videos.length === 1)
  const [v] = videos
  v.loaded()
  const held = await opening
  assert.equal(v.paused, true, 'a new element starts paused')
  v.ended = true
  held.act({ action: 'seek', positionSec: 10 })
  assert.deepEqual(v.log, ['seek 10'])
  assert.equal(v.paused, true, 'seeking back from the end does not start it')
  held.act({ action: 'play' })
  assert.deepEqual(v.log, ['seek 10', 'play'])
  held.release()
})
