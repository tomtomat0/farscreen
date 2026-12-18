import { test } from 'node:test'
import assert from 'node:assert/strict'
import { emptyAppState } from '../../src/main/core/state-hub.ts'
import { capabilities } from '../../src/main/core/types.ts'
import type { SourcesService } from '../../src/main/core/types.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { buildServerInfo, holdDuringElevation, KeepAwake, loginArgs, runSteps, savePinned, shareWatching } from '../../src/main/shell/helpers.ts'
import { panelBounds, taskbarEdge } from '../../src/main/shell/placement.ts'
import type { DisplayArea, Rect } from '../../src/main/shell/placement.ts'
import { ToastFeed } from '../../src/main/shell/toasts.ts'
import { trayMenu } from '../../src/main/shell/tray-menu.ts'
import { allowedExternalUrl, isOwnPage } from '../../src/main/shell/trust.ts'
import { listNames, tooltip } from '../../src/main/shell/wording.ts'
import type { AppState, Receiver, Session } from '../../src/shared/model.ts'

const size = { width: 400, height: 640 }
const rect = (x: number, y: number, width: number, height: number): Rect => ({ x, y, width, height })

function inside(p: Rect, area: Rect): boolean {
  return p.x >= area.x && p.y >= area.y && p.x + p.width <= area.x + area.width && p.y + p.height <= area.y + area.height
}

test('panel sits next to the tray for every taskbar edge', () => {
  const bounds = rect(0, 0, 1600, 1067)
  const cases: Array<[string, DisplayArea, Rect, (p: Rect) => boolean]> = [
    ['bottom', { bounds, workArea: rect(0, 0, 1600, 1019) }, rect(1300, 1027, 24, 32), p => p.y + p.height === 1019 - 12 && p.x === 1112],
    ['top', { bounds, workArea: rect(0, 48, 1600, 1019) }, rect(1300, 8, 24, 32), p => p.y === 60],
    ['left', { bounds, workArea: rect(60, 0, 1540, 1067) }, rect(16, 900, 24, 24), p => p.x === 72 && p.y === 415],
    ['right', { bounds, workArea: rect(0, 0, 1540, 1067) }, rect(1550, 900, 24, 24), p => p.x === 1540 - 12 - 400],
  ]
  for (const [edge, display, tray, check] of cases) {
    assert.equal(taskbarEdge(display, tray), edge)
    const p = panelBounds(tray, display, size)
    assert.ok(check(p) && inside(p, display.workArea), `${edge}: ${JSON.stringify(p)}`)
  }
})

test('panel placement copes with odd input', () => {
  // Second display left of the primary one, negative coordinates and fractional sizes.
  const left: DisplayArea = { bounds: rect(-1706.67, -200, 1706.67, 960), workArea: rect(-1706.67, -200, 1706.67, 920) }
  const p = panelBounds(rect(-100.5, 725, 21.33, 32), left, size)
  assert.ok(inside(p, left.workArea) && Object.values(p).every(Number.isInteger))
  // No tray bounds, or bounds on another display: bottom-right corner.
  const main: DisplayArea = { bounds: rect(0, 0, 1920, 1080), workArea: rect(0, 0, 1920, 1032) }
  assert.deepEqual(panelBounds(null, main, size), rect(1508, 380, 400, 640))
  assert.deepEqual(panelBounds(rect(0, 0, 0, 0), main, size), rect(1508, 380, 400, 640))
  // Auto-hidden taskbar at the top, and a display smaller than the panel.
  const auto: DisplayArea = { bounds: main.bounds, workArea: main.bounds }
  assert.equal(taskbarEdge(auto, rect(1700, 4, 24, 24)), 'top')
  const tiny: DisplayArea = { bounds: rect(0, 0, 380, 500), workArea: rect(0, 0, 380, 460) }
  assert.ok(inside(panelBounds(null, tiny, size), tiny.workArea))
})

test('only help hosts over https are opened', () => {
  assert.equal(allowedExternalUrl('https://ffmpeg.org/download.html'), 'https://ffmpeg.org/download.html')
  for (const bad of [
    'http://ffmpeg.org/', 'https://evil.example/', 'https://ffmpeg.org@evil.example/', 'https://user@ffmpeg.org/',
    'https://ffmpeg.org.evil.example/', 'https://ffmpeg.org:8443/', 'file:///C:/Windows/System32/calc.exe', 'ms-settings:display',
    'javascript:alert(1)', '', undefined, 42, {},
  ]) assert.equal(allowedExternalUrl(bad), null, String(bad))
})

test('only our own page may send commands', () => {
  const page = 'file:///C:/Program%20Files/Farscreen/dist/ui/index.html'
  assert.ok(isOwnPage(`${page}?window=panel`, page))
  assert.ok(isOwnPage(`${page}?window=settings#x`, page))
  for (const bad of ['file:///C:/Program%20Files/Farscreen/dist/ui/other.html', 'http://127.0.0.1/dist/ui/index.html', 'about:blank', '', undefined]) {
    assert.ok(!isOwnPage(bad, page))
  }
})

function receiver(id: string, name: string, extra: Partial<Receiver> = {}): Receiver {
  return {
    id, family: 'cast', name, kind: 'tv', host: '10.0.0.9', port: 8009, capabilities: capabilities({ liveVideo: true }), auth: 'none',
    paired: false, source: 'mdns', online: true, lastSeen: 0, meta: {}, ...extra,
  }
}
function session(receiverId: string, extra: Partial<Session> = {}): Session {
  return {
    id: `s-${receiverId}`, receiverId, source: { kind: 'display', sourceId: 'screen:0:0' }, state: 'active', transport: 'hls', latency: 'seconds',
    startedAt: 0, volume: 0.5, muted: false, ...extra,
  }
}
function state(extra: Partial<AppState> = {}): AppState {
  return {
    ...emptyAppState(),
    sources: [{ kind: 'display', sourceId: 'screen:0:0', name: 'Display 1', thumbVersion: 1 }],
    selectedSource: { kind: 'display', sourceId: 'screen:0:0' },
    receivers: [receiver('a', 'Living room'), receiver('b', 'R&B speaker'), receiver('c', 'Old box', { online: false })],
    ...extra,
  }
}

test('tray menu offers what is possible right now', () => {
  const idle = trayMenu(state())
  const send = idle.find(i => i.type === 'item' && i.label === 'Send to')
  assert.ok(send && send.type === 'item')
  assert.deepEqual(send.submenu?.map(i => i.type === 'item' && i.label), ['Living room', 'R&&B speaker'])
  const busy = trayMenu(state({ sessions: [session('a'), session('b')] }))
  const commands = busy.flatMap(i => (i.type === 'item' && i.command ? [i.command.type] : []))
  assert.deepEqual(commands, ['receiver.disconnect', 'receiver.disconnect', 'sessions.stopAll', 'media.browse', 'app.openSettings', 'app.quit'])
})

test('tooltip stays within the Windows limit', () => {
  assert.equal(tooltip(state()), 'Farscreen')
  assert.equal(tooltip(state({ sessions: [session('a')] })), 'Farscreen: sending Display 1 to Living room')
  const many = Array.from({ length: 9 }, (_, i) => receiver(`r${i}`, `Receiver with a rather long name number ${i}`))
  assert.ok(tooltip(state({ receivers: many, sessions: many.map(r => session(r.id)) })).length <= 127)
  assert.equal(listNames(['a', 'b', 'c']), 'a, b and c')
})

test('notifications only for news while the panel is hidden', () => {
  const feed = new ToastFeed()
  assert.deepEqual(feed.next(state({ notices: [{ id: '1', level: 'error', text: 'old', at: 0 }] }), false), [], 'first snapshot is the baseline')
  assert.equal(feed.next(state({ sessions: [session('a')] }), false)[0].title, 'Sending to Living room')
  assert.deepEqual(feed.next(state({ sessions: [session('a', { state: 'reconnecting' })] }), false), [])
  assert.deepEqual(feed.next(state({ sessions: [session('a')] }), false), [], 'reconnected is not new')
  const prompt = state({ authPrompt: { receiverId: 'b', kind: 'pin' } })
  assert.deepEqual(feed.next(prompt, true), [], 'seen in the panel')
  assert.deepEqual(feed.next(prompt, false), [])
  const notices = [{ id: '2', level: 'info' as const, text: 'hi', at: 0 }, { id: '3', level: 'warning' as const, text: 'careful', at: 0 }]
  assert.deepEqual(feed.next(state({ notices }), false), [{ title: 'Farscreen', body: 'careful' }])
})

test('sources are watched while anybody wants it', () => {
  const calls: boolean[] = []
  const fake = Object.assign(new Emitter(), {
    list: () => [], refresh: async () => [], getThumbnail: () => null, setWatching: (on: boolean) => void calls.push(on),
  }) as unknown as SourcesService
  const view = shareWatching(fake)
  const [panel, remote] = [view(), view()]
  panel.setWatching(true)
  remote.setWatching(true)
  remote.setWatching(false)
  assert.deepEqual(calls, [true])
  panel.setWatching(false)
  panel.setWatching(false)
  assert.deepEqual(calls, [true, false])
})

test('keep awake follows sessions and the setting', () => {
  const log: string[] = []
  let id = 0
  const awake = new KeepAwake({ start: type => (log.push(type), ++id), stop: n => void log.push(`stop ${n}`) })
  awake.update([], { keepAwake: true })
  awake.update([session('a', { state: 'error' })], { keepAwake: true })
  assert.deepEqual(log, [])
  awake.update([session('a')], { keepAwake: true })
  awake.update([session('a'), session('b')], { keepAwake: true })
  awake.update([session('a', { source: { kind: 'audio' } })], { keepAwake: true })
  awake.update([session('a', { source: { kind: 'audio' } })], { keepAwake: false })
  awake.dispose()
  assert.deepEqual(log, ['prevent-display-sleep', 'prevent-app-suspension', 'stop 1', 'stop 2'])
})

test('server info', () => {
  const pairing = { url: 'http://10.0.0.2:4747/remote?k=x', code: '123456' }
  const info = buildServerInfo({ port: 4747, addresses: ['10.0.0.2', '192.168.56.1'], pairing, localKey: 'k', firewallBlocked: true })
  assert.equal(info.receiverUrl, 'http://10.0.0.2:4747/')
  assert.equal(info.baseUrls.length, 2)
  const down = buildServerInfo({ port: 0, addresses: ['10.0.0.2'], pairing, localKey: 'k', firewallBlocked: true })
  assert.deepEqual([down.receiverUrl, down.remoteUrl, down.firewallBlocked], ['', '', false])
})

test('shutdown continues past failing and hanging steps', async () => {
  const done: string[] = []
  const failed: string[] = []
  await runSteps(
    [
      { name: 'throws', ms: 50, run: () => { throw new Error('x') } },
      { name: 'hangs', ms: 20, run: () => new Promise(() => undefined) },
      { name: 'rejects', ms: 50, run: async () => { throw new Error('y') } },
      { name: 'works', ms: 50, run: () => done.push('works') },
    ],
    name => failed.push(name),
  )
  assert.deepEqual(failed, ['throws', 'hangs', 'rejects'])
  assert.deepEqual(done, ['works'])
  assert.deepEqual(loginArgs(false, 'C:\\My apps\\fs'), ['"C:\\My apps\\fs"', '--hidden'])
})

test('switching the virtual display runs inside the hold that keeps the panel open', async () => {
  const steps: string[] = []
  const platform = {
    async setVirtualDisplay(enabled: boolean) {
      steps.push(`switch ${enabled}`)
      return { driverInstalled: true, controllable: true, active: enabled }
    },
  }
  holdDuringElevation(platform, async work => {
    steps.push('hold')
    try {
      return await work()
    } finally {
      steps.push('release')
    }
  })
  assert.equal((await platform.setVirtualDisplay(true)).active, true)
  assert.deepEqual(steps, ['hold', 'switch true', 'release'])
  const failing = { setVirtualDisplay: (_enabled: boolean): Promise<never> => Promise.reject(new Error('cancelled')) }
  let released = false
  holdDuringElevation(failing, async work => {
    try {
      return await work()
    } finally {
      released = true
    }
  })
  await assert.rejects(failing.setVirtualDisplay(false), /cancelled/)
  assert.equal(released, true)
})

test('a pin for this run only does not change the saved choice', () => {
  const saved: Array<[string, unknown]> = []
  let invalidated = 0
  const onPinned = savePinned({ setValue: (key, value) => void saved.push([key, value]) }, { invalidate: () => void invalidated++ }, 'panelPinned')
  // No tray icon this time: the panel stays open, but the next start must still hide it on blur.
  onPinned(true, false)
  assert.deepEqual(saved, [])
  onPinned(false, true)
  assert.deepEqual(saved, [['panelPinned', false]])
  assert.equal(invalidated, 2)
})
