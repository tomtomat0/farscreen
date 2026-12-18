/**
 * Screen mirroring sessions (AirPlay 'airplay-mirror'): the picture pipeline and the sound
 * pipeline behind one delivery, picture-only receivers, and a window that closes while starting.
 */
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { Emitter } from '../../src/main/core/emitter.ts'
import { capabilities } from '../../src/main/core/types.ts'
import type { LiveFormat, MirrorFormat, MirrorSinkEvents } from '../../src/main/core/types.ts'
import type { EncodedChunkMeta, PcmBlockMeta } from '../../src/shared/engine.ts'
import { CAPS, FarscreenError, SCREEN, WINDOW, World, until } from './fakes.ts'

class FakeMirror extends Emitter<MirrorSinkEvents> {
  format: MirrorFormat
  audio: boolean
  pictures = 0
  sound: PcmBlockMeta[] = []
  soundFlushes = 0
  closed = false
  constructor(want: MirrorFormat, audio: boolean) {
    super()
    this.format = { ...want, width: Math.min(want.width, 1280), height: Math.min(want.height, 720) }
    this.audio = audio
  }
  write(_m: EncodedChunkMeta, _d: Buffer): void { this.pictures++ }
  writeAudio(_b: Buffer, meta: PcmBlockMeta): void { this.sound.push(meta) }
  flushAudio(): void { this.soundFlushes++ }
  async close(): Promise<void> { this.closed = true }
}

/** An Apple TV that mirrors; `takesSound` = whether it opens the sound stream. */
function mirroringWorld(takesSound = true): { w: World; mirrors: Array<{ want: MirrorFormat; audio: boolean; sink: FakeMirror }> } {
  const w = new World()
  CAPS.encodedVideoCodecs = ['h264']
  const mirrors: Array<{ want: MirrorFormat; audio: boolean; sink: FakeMirror }> = []
  const d = w.drivers.airplay
  d.liveFormats = (_r, want): LiveFormat[] => want.video
    ? [{ transport: 'airplay-mirror', videoCodec: 'h264', audioCodec: want.audio ? 'alac' : null }]
    : []
  const connect = d.connect
  d.connect = async (r, c) => {
    const conn = await connect(r, c)
    Object.assign(conn, {
      openMirror: async (want: MirrorFormat, options?: { audio: boolean }) => {
        const sink = new FakeMirror(want, takesSound && options?.audio === true)
        mirrors.push({ want, audio: options?.audio ?? false, sink })
        return sink
      },
    })
    return conn
  }
  w.add('atv', 'airplay', { capabilities: capabilities({ liveVideo: true, liveAudio: true, liveLatency: 'realtime', volume: true }) })
  return { w, mirrors }
}

test('mirroring with sound: an encoded picture pipeline and a 44.1 kHz sound pipeline feed one sink', async () => {
  const { w, mirrors } = mirroringWorld()
  w.changeSettings({ sendAudio: true })
  await w.connect('atv', SCREEN)
  const [picture, sound] = w.pipelines
  assert.equal(w.pipelines.length, 2)
  assert.equal(picture!.spec.output.kind, 'encoded')
  assert.equal(picture!.spec.audio, null)
  assert.deepEqual(sound!.spec.output, { kind: 'pcm', sampleRate: 44100, blockFrames: 352 })
  assert.equal(sound!.spec.video, null)
  assert.ok(sound!.spec.audio)
  assert.equal(mirrors[0]!.audio, true)
  const sink = mirrors[0]!.sink
  // The picture stays within what the receiver accepted.
  assert.ok((picture!.spec.video?.maxWidth ?? 0) <= 1280)

  picture!.emit('encoded', { kind: 'video', key: true, captureMs: 0, encodedMs: 0, width: 1280, height: 720 }, Buffer.alloc(8))
  sound!.emit('pcm', { frameIndex: 0, frames: 352, silent: false }, Buffer.alloc(1408))
  assert.deepEqual([sink.pictures, sink.sound.length], [1, 1])
  const s = w.session('atv')!
  assert.deepEqual([s.transport, s.latency, s.withSound], ['airplay-mirror', 'realtime', true])

  // Pause: both pipelines, the sound restarts afterwards.
  await w.run({ type: 'session.pause', receiverId: 'atv' })
  assert.deepEqual([picture!.paused, sound!.paused], [[true], [true]])
  assert.ok(sink.soundFlushes >= 1)
  await w.run({ type: 'session.resume', receiverId: 'atv' })

  // Another window: switched in place, the picture stays silent, the sound follows the source.
  await w.run({ type: 'source.select', source: WINDOW })
  assert.equal(w.pipelines.length, 2)
  const pictureUpdate = picture!.updates.at(-1) as { audio: unknown; input: { sourceId: string } }
  assert.equal(pictureUpdate.audio, null)
  assert.equal(pictureUpdate.input.sourceId, WINDOW.sourceId)
  assert.equal((sound!.updates.at(-1) as { input: { sourceId: string } }).input.sourceId, WINDOW.sourceId)

  await w.run({ type: 'receiver.disconnect', receiverId: 'atv' })
  assert.deepEqual([picture!.stopped, sound!.stopped, sink.closed], [true, true, true])
})

test('without sound, or when the receiver does not take it, the session says so', async () => {
  const off = mirroringWorld()
  off.w.changeSettings({ sendAudio: false })
  await off.w.connect('atv', SCREEN)
  assert.equal(off.w.pipelines.length, 1)
  assert.equal(off.mirrors[0]!.audio, false)
  assert.equal(off.w.session('atv')!.withSound, false)

  const deaf = mirroringWorld(false)
  deaf.w.changeSettings({ sendAudio: true })
  await deaf.w.connect('atv', SCREEN)
  assert.equal(deaf.mirrors[0]!.audio, true, 'sound was asked for')
  assert.equal(deaf.w.pipelines.length, 1, 'no sound capture for a receiver that takes none')
  assert.equal(deaf.w.session('atv')!.withSound, false)

  // The sound capture cannot start: the picture still goes, without sound.
  const broken = mirroringWorld()
  broken.w.changeSettings({ sendAudio: true })
  broken.w.engineStart = async p => {
    if (p.spec.output.kind === 'pcm') throw new FarscreenError('internal', 'Computer audio could not be captured.')
  }
  await broken.w.connect('atv', SCREEN)
  assert.equal(broken.w.session('atv')!.state, 'active')
  assert.equal(broken.w.session('atv')!.withSound, false)
})

test('a window that closes while its mirroring capture starts goes to the manager (source-gone), not to the next format', async () => {
  const { w } = mirroringWorld()
  w.changeSettings({ sendAudio: false })
  w.engineStart = async () => {
    w.sourceList = w.sourceList.filter(s => s.kind === 'display')
    throw new FarscreenError('closed', 'The capture ended.')
  }
  await w.connect('atv', WINDOW).catch(() => undefined)
  await until(() => w.manager.list().length === 0, 'session ended')
  assert.ok(w.notices.list().some(n => /window .* closed/.test(n.text)))
  assert.equal(w.notices.list().some(n => n.level === 'error'), false, 'no engine error shown')
})
