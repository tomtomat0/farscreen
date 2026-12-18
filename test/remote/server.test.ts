/** The remote page's controller against the real phone remote service and WebSocket hub of the app. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { Emitter } from '../../src/main/core/emitter.ts'
import type { EngineClient, EngineClientEvents, SourcesEvents, SourcesService } from '../../src/main/core/types.ts'
import { PhoneRemoteService } from '../../src/main/server/remote.ts'
import { RemoteController } from '../../src/web/remote/controller.ts'
import type { SocketLike } from '../../src/web/remote/link.ts'
import { keyStore, readHashKey } from '../../src/web/remote/pairing.ts'
import { pictureUrl } from '../../src/web/remote/logic.ts'
import { createRig, until } from '../server/helpers.ts'

class FakeEngine extends Emitter<EngineClientEvents> {
  previews: string[][] = []
  setPreviewSources(ids: string[]): void {
    this.previews.push(ids)
  }
  getPreview(id: string): { jpeg: Buffer; version: number } | null {
    return id === 'screen:0:0' ? { jpeg: Buffer.from([0xff, 0xd8, 0xff, 0xd9]), version: 7 } : null
  }
}

class FakeSources extends Emitter<SourcesEvents> {
  setWatching(): void {}
  getThumbnail(id: string): Buffer | null {
    return id === 'window:12:0' ? Buffer.from([0xff, 0xd8, 0xff, 0xd9]) : null
  }
}

const timers = {
  set: (fn: () => void, ms: number): unknown => {
    const t = setTimeout(fn, ms)
    t.unref()
    return t
  },
  clear: (h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>),
}

test('the page pairs, controls, sees pictures and handles revocation with the real server', async () => {
  const rig = await createRig()
  const engine = new FakeEngine()
  const remote = new PhoneRemoteService({
    ...rig.deps, http: rig.http, hub: rig.hub,
    engine: engine as unknown as EngineClient, sources: new FakeSources() as unknown as SourcesService,
  })
  remote.setCodeEntryOpen(true) // the pairing card is shown on the computer
  const map = new Map<string, string>()
  const keys = keyStore({ getItem: k => map.get(k) ?? null, setItem: (k, v) => void map.set(k, v), removeItem: k => void map.delete(k) })
  const info = remote.pairingInfo()
  const ctl = new RemoteController({
    url: `ws://127.0.0.1:${rig.http.port}/ws`,
    socket: url => new WebSocket(url) as unknown as SocketLike,
    keys,
    hashKey: readHashKey(info.url.slice(info.url.indexOf('#'))),
    name: 'Test phone',
    timers,
    link: { firstDelayMs: 40, maxDelayMs: 200 },
  })
  try {
    const ran: unknown[] = []
    rig.bus.register('media.seek', c => void ran.push(c))
    rig.bus.register('input.pointerMove', c => void ran.push(c))

    ctl.setPreviews(['screen:0:0'])
    ctl.start()
    await until(() => ctl.current.phase === 'online')
    assert.equal(ctl.current.state?.hostName, 'Study PC')
    const key = keys.get()!
    assert.ok(key && remote.isValidKey(key) && key !== readHashKey(info.url.slice(info.url.indexOf('#'))))

    // Commands go through the bus; a forbidden one comes back as a plain sentence.
    assert.deepEqual(await ctl.run({ type: 'media.seek', positionSec: 12 }), { ok: true })
    const quit = await ctl.run({ type: 'app.quit' }, true)
    assert.equal(quit.ok, false)
    assert.match(quit.error ?? '', /not available from a remote/)

    // Input needs the setting; with it, motion arrives.
    rig.store.updateSettings({ remoteInputEnabled: true })
    ctl.input({ type: 'input.pointerMove', dx: 3, dy: -2 })
    await until(() => ran.length === 2)
    assert.deepEqual(ran, [{ type: 'media.seek', positionSec: 12 }, { type: 'input.pointerMove', dx: 3, dy: -2 }])

    // Previews: the service hears what to capture and announces new pictures, which load with the key.
    await until(() => (engine.previews[engine.previews.length - 1] ?? []).join() === 'screen:0:0')
    engine.emit('preview', 'screen:0:0', Buffer.alloc(0), 1, 1)
    await until(() => ctl.current.previews['screen:0:0'] === 7)
    const base = `http://127.0.0.1:${rig.http.port}`
    const preview = await fetch(base + pictureUrl('preview', 'screen:0:0', ctl.current.key, 7))
    assert.equal(preview.status, 200)
    assert.equal(preview.headers.get('content-type'), 'image/jpeg')
    const thumb = await fetch(base + pictureUrl('thumb', 'window:12:0', ctl.current.key, 1))
    assert.equal(thumb.status, 200)
    assert.equal((await fetch(base + pictureUrl('thumb', 'window:12:0', 'wrong-key-123', 1))).status, 403)

    // Pairing reset on the computer: bye, a retry with the old key, a refusal, the code screen.
    await rig.bus.execute({ type: 'remote.resetPairing' }, 'settings')
    await until(() => ctl.current.phase === 'pair')
    assert.match(ctl.current.reason ?? '', /not paired any more/)

    // Pair again by code.
    ctl.submitCode(remote.pairingInfo().code)
    await until(() => ctl.current.phase === 'online')
    assert.notEqual(keys.get(), key)
    assert.equal(remote.connected, 1)
  } finally {
    ctl.dispose()
    remote.dispose()
    await rig.stop()
  }
})
