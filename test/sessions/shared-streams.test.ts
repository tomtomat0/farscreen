import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { LiveStream, LiveStreamRequest } from '../../src/main/core/types.ts'
import { deferred } from '../../src/main/sessions/async.ts'
import type { LivePlan } from '../../src/main/sessions/plan.ts'
import { SharedStreams } from '../../src/main/sessions/shared-streams.ts'
import { FakeStream, tick } from './fakes.ts'

const plan = (key: string): LivePlan => ({
  key,
  format: { transport: 'hls', segments: 'mpegts', videoCodec: 'h264', audioCodec: 'aac' },
  input: { kind: 'desktop', sourceId: 'screen:0:0', audio: true },
  video: null,
  audio: null,
}) as unknown as LivePlan

test('a lease given up late does not end the stream a newer lease of the same holder uses', async () => {
  const started = deferred<LiveStream>()
  const created: FakeStream[] = []
  const shared = new SharedStreams({
    create: (r: LiveStreamRequest) => {
      created.push(new FakeStream(r))
      return started.promise
    },
    pickFormat: () => null,
    dispose: () => undefined,
  })
  const session = { wantedKey: () => 'A' }
  // First wish for A (later abandoned), then the same session wants A again while it still starts.
  const first = shared.acquire(plan('A'), session)
  const second = shared.acquire(plan('A'), session)
  assert.equal(created.length, 1)
  started.resolve(created[0] as unknown as LiveStream)
  const [old, current] = await Promise.all([first, second])
  // The abandoned step hands its lease back only now.
  old.release()
  await tick()
  assert.equal(created[0].stopped, false)
  assert.equal(current.sole, true)
  current.release()
  assert.equal(created[0].stopped, true)
})

test('sole counts receivers, not leases', async () => {
  const shared = new SharedStreams({
    create: async (r: LiveStreamRequest) => new FakeStream(r) as unknown as LiveStream,
    pickFormat: () => null,
    dispose: () => undefined,
  })
  const one = { wantedKey: () => 'A' }
  const two = { wantedKey: () => 'A' }
  const a = await shared.acquire(plan('A'), one)
  const b = await shared.acquire(plan('A'), two)
  assert.equal(a.stream, b.stream)
  assert.deepEqual([a.sole, b.sole], [false, false])
  b.release()
  assert.equal(a.sole, true)
  a.release()
  assert.equal((a.stream as unknown as FakeStream).stopped, true)
})
