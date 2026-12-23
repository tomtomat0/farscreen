/**
 * Stand-in for the main process, so the windows can be opened in an ordinary browser:
 *   node scripts/build.mjs --dev, serve dist/ui, open index.html?window=panel&scene=sending
 * Scenes: idle, sending, media, files, empty, prompt, trouble (also: Bluetooth is off). Add theme=dark or window=settings.
 * platform=linux shows the Linux version on X11, platform=wayland with the sources that the desktop's dialog picks.
 * Only functions are exported and nothing runs on import, so production builds drop this file.
 */
import type { Command, CommandResult } from '../shared/commands.ts'
import type { UiBridge, UiSignal } from '../shared/ipc.ts'
import { DEFAULT_SETTINGS, IDLE_PLAYBACK } from '../shared/model.ts'
import type { AppState, CaptureSource, MediaItem, Receiver, ReceiverCapabilities, Session } from '../shared/model.ts'

const caps = (c: Partial<ReceiverCapabilities>): ReceiverCapabilities => ({
  liveVideo: false, liveAudio: false, mediaVideo: false, mediaAudio: false, images: false, volume: true, liveLatency: 'seconds', ...c,
})
const everything = { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true }
const audioOnly = { liveAudio: true, mediaAudio: true }

function receiver(r: Pick<Receiver, 'id' | 'family' | 'name' | 'kind' | 'capabilities'> & Partial<Receiver>): Receiver {
  return { host: '192.168.1.40', port: 8009, auth: 'none', paired: false, source: 'mdns', online: true, lastSeen: 0, meta: {}, ...r }
}

function receivers(): Receiver[] {
  return [
    receiver({ id: 'cast:living', family: 'cast', name: 'Living room TV', kind: 'tv', model: 'Chromecast with Google TV', capabilities: caps(everything) }),
    receiver({ id: 'browser:ipad', family: 'browser', name: 'iPad in the kitchen', kind: 'phone', host: '', source: 'web', capabilities: caps({ ...everything, liveLatency: 'realtime' }) }),
    receiver({ id: 'dlna:bedroom', family: 'dlna', name: '[TV] Samsung 7 Series (55)', kind: 'tv', model: 'UE55RU7099', source: 'ssdp', capabilities: caps(everything) }),
    receiver({ id: 'airplay:atv', family: 'airplay', name: 'Apple TV', kind: 'tv', auth: 'pin', model: 'Apple TV 4K', capabilities: caps({ ...everything, liveLatency: 'realtime' }) }),
    receiver({ id: 'cast:nest', family: 'cast', name: 'Kitchen speaker', kind: 'speaker', model: 'Google Nest Mini', capabilities: caps(audioOnly) }),
    receiver({ id: 'airplay:pod', family: 'airplay', name: 'HomePod', kind: 'speaker', auth: 'unsupported', note: 'Only accepts Apple devices', capabilities: caps(audioOnly) }),
    receiver({ id: 'dlna:office', family: 'dlna', name: 'Office projector', kind: 'tv', host: '192.168.1.77', online: false, pinned: true, source: 'manual', capabilities: caps(everything) }),
    // An Apple TV on a routed network that only Bluetooth heard of.
    receiver({
      id: 'airplay:meeting', family: 'airplay', name: 'Meeting room', kind: 'tv', host: '192.168.40.228', port: 7000, model: 'AppleTV3,2', source: 'bluetooth',
      capabilities: caps({ ...everything, liveLatency: 'realtime' }),
    }),
  ]
}

function sources(): CaptureSource[] {
  const window = (n: number, name: string): CaptureSource => ({ kind: 'window', sourceId: `window:${n}:0`, name, thumbVersion: 1 })
  return [
    { kind: 'display', sourceId: 'screen:0:0', name: 'Built-in screen', displayId: '1', width: 2400, height: 1600, primary: true, thumbVersion: 1 },
    { kind: 'display', sourceId: 'screen:1:0', name: 'Dell U2723QE', displayId: '2', width: 3840, height: 2160, thumbVersion: 1 },
    window(101, 'Quarterly numbers.xlsx - Excel'),
    window(102, 'Holiday photos - Explorer'),
    window(103, 'Visual Studio Code'),
    window(104, 'Minutes of the garden club meeting, final version (2) - Word'),
  ]
}

function portalSources(): CaptureSource[] {
  return [
    { kind: 'display', sourceId: 'screen:portal', name: 'Shared screen or window', thumbVersion: 0 },
    { kind: 'display', sourceId: 'screen:portal-new', name: 'Choose another screen or window', thumbVersion: 0 },
    { kind: 'display', sourceId: 'screen:portal-virtual', name: 'Extra screen', virtual: true, thumbVersion: 0 },
  ]
}

function items(): MediaItem[] {
  const item = (id: string, name: string, kind: MediaItem['kind'], extra: Partial<MediaItem>): MediaItem => ({
    id, path: `C:\\Videos\\${name}`, name, title: name.replace(/\.\w+$/, ''), kind, sizeBytes: 734_000_000, mime: 'video/mp4', subtitles: [], ...extra,
  })
  return [
    item('m1', 'Coast walk in September.mp4', 'video', {
      durationSec: 1574, width: 1920, height: 1080,
      subtitles: [{ id: 's1', label: 'English', origin: 'sidecar' }, { id: 's2', label: 'Deutsch', origin: 'embedded' }],
    }),
    item('m2', 'Aunt Rosa turns 80.mkv', 'video', { durationSec: 5321, sizeBytes: 2_310_000_000 }),
    item('m3', 'Rehearsal recording.flac', 'audio', { durationSec: 242, sizeBytes: 31_000_000, mime: 'audio/flac' }),
    item('m4', 'IMG_2041.jpg', 'image', { sizeBytes: 4_100_000, mime: 'image/jpeg' }),
  ]
}

function session(receiverId: string, extra: Partial<Session> = {}): Session {
  return {
    id: `s:${receiverId}`, receiverId, source: { kind: 'display', sourceId: 'screen:0:0' }, state: 'active', transport: 'hls', latency: 'seconds',
    startedAt: Date.now(), stats: { width: 1620, height: 1080, fps: 30, bitrateKbps: 4480 }, volume: 0.45, muted: false, ...extra,
  }
}

function initialState(scene: string, theme: string | null, system: string | null): AppState {
  const state: AppState = {
    appVersion: '0.1.0-alpha.2',
    platform: 'win32',
    settings: { ...DEFAULT_SETTINGS, deviceName: 'DESK-PC', theme: theme === 'dark' || theme === 'light' ? theme : 'system' },
    selectedSource: null,
    sources: sources(),
    receivers: receivers(),
    sessions: [],
    queue: { items: [], currentId: null, repeat: 'off', shuffle: false, subtitleId: null, playback: { ...IDLE_PLAYBACK } },
    server: {
      port: 4747, baseUrls: ['http://192.168.1.23:4747', 'http://172.20.0.1:4747'], receiverUrl: 'http://192.168.1.23:4747/',
      remoteUrl: 'http://192.168.1.23:4747/remote?k=3mJ0yV9cQb7eXw2LrT5uZA', remoteCode: '482913', localKey: 'mock', firewallBlocked: false,
    },
    virtualDisplay: { driverInstalled: false, controllable: false, active: false },
    tools: { ffmpegPath: 'C:\\Program Files\\ffmpeg\\bin\\ffmpeg.exe', ffmpegVersion: '8.0.1', ffprobePath: null },
    notices: [],
    authPrompt: null,
    remotes: 0,
    scanning: false,
    bluetooth: 'on',
    panelPinned: false,
    update: { status: 'idle', checkedAt: Date.now() },
  }
  if (system === 'linux' || system === 'wayland') {
    state.platform = 'linux'
    state.tools = { ffmpegPath: '/usr/bin/ffmpeg', ffmpegVersion: '6.1.1', ffprobePath: '/usr/bin/ffprobe' }
    state.virtualDisplay.hint = system === 'linux' ? 'An extra screen needs Wayland. This desktop runs on X11.' : undefined
    if (system === 'wayland') state.sources = portalSources()
    state.update = { status: 'ready', version: '0.3.0' }
  }
  const now = Date.now()
  switch (scene) {
    case 'sending':
      state.selectedSource = { kind: 'display', sourceId: 'screen:0:0' }
      state.sessions = [session('cast:living'), session('browser:ipad', { startedAt: now + 1, transport: 'webrtc', stats: { height: 1080, fps: 30, bitrateKbps: 6200 }, muted: true })]
      break
    case 'media':
      state.selectedSource = { kind: 'media' }
      state.queue = { ...state.queue, items: items(), currentId: 'm1', subtitleId: 's1', repeat: 'one', playback: { state: 'playing', positionSec: 431, durationSec: 1574, at: now } }
      state.sessions = [session('cast:living', { source: { kind: 'media' }, transport: 'media-url', stats: undefined })]
      break
    case 'files':
      state.selectedSource = { kind: 'media' }
      break
    case 'empty':
      Object.assign(state, { receivers: [], sources: [], scanning: true })
      break
    case 'prompt':
      state.authPrompt = { receiverId: 'airplay:atv', kind: 'pin', error: 'That code was not right. A new one is on the screen.' }
      state.sessions = [session('airplay:atv', { state: 'connecting' })]
      break
    case 'trouble':
      state.bluetooth = 'off'
      state.server.firewallBlocked = true
      state.tools = { ffmpegPath: null, ffmpegVersion: null, ffprobePath: null }
      state.notices = [{ id: 'n1', level: 'warning', text: 'Another app already uses Ctrl+Shift+F. Pick a different shortcut to open Farscreen in Settings.', at: now }]
      state.sessions = [
        session('dlna:bedroom', { state: 'error', error: 'The TV refused the stream. It may be busy with another app.', volume: null }),
        session('cast:nest', { state: 'reconnecting', startedAt: now + 1 }),
        session('cast:living', { state: 'paused', startedAt: now + 2 }),
      ]
      break
  }
  if (system === 'wayland' && state.selectedSource?.kind === 'display') {
    state.selectedSource = { kind: 'display', sourceId: 'screen:portal' }
    state.sessions = state.sessions.map((s, i) => ({ ...s, source: { kind: 'display', sourceId: 'screen:portal' }, state: i ? 'connecting' : 'active' }))
  }
  return state
}

export function createMockBridge(query: URLSearchParams): UiBridge {
  let state = initialState(query.get('scene') ?? 'idle', query.get('theme'), query.get('platform'))
  const listeners = new Set<(state: AppState) => void>()
  const signals = new Set<(signal: UiSignal) => void>()
  let counter = 100

  const set = (patch: Partial<AppState>): void => {
    state = { ...state, ...patch }
    setTimeout(() => listeners.forEach(l => l(state)))
  }
  const patchSession = (receiverId: string, patch: Partial<Session>): void =>
    set({ sessions: state.sessions.map(s => (s.receiverId === receiverId ? { ...s, ...patch } : s)) })
  const queue = (patch: Partial<AppState['queue']>): void => set({ queue: { ...state.queue, ...patch } })
  const playback = (patch: Partial<AppState['queue']['playback']>): void => queue({ playback: { ...state.queue.playback, at: Date.now(), ...patch } })
  const step = (by: number): void => {
    const list = state.queue.items
    if (list.length === 0) return
    const at = Math.max(0, list.findIndex(i => i.id === state.queue.currentId))
    play(list[(at + by + list.length) % list.length].id)
  }
  const play = (id: string | undefined): void => {
    const item = state.queue.items.find(i => i.id === id) ?? state.queue.items[0]
    if (!item) return
    set({ selectedSource: { kind: 'media' } })
    queue({ currentId: item.id, playback: { state: 'playing', positionSec: 0, durationSec: item.durationSec ?? null, at: Date.now() } })
  }
  const now = (): number => state.queue.playback.positionSec + (state.queue.playback.state === 'playing' ? (Date.now() - state.queue.playback.at) / 1000 : 0)

  const connect = (receiverId: string, source = state.selectedSource): CommandResult => {
    const r = state.receivers.find(x => x.id === receiverId)
    if (!r || !source) return { ok: false, error: 'This device is gone.' }
    const fresh = session(receiverId, { state: 'connecting', source, volume: r.capabilities.volume ? 0.4 : null, stats: undefined })
    set({ selectedSource: source, sessions: [...state.sessions.filter(s => s.receiverId !== receiverId), fresh] })
    if (r.auth === 'pin' && !r.paired) {
      set({ authPrompt: { receiverId, kind: 'pin' } })
      return { ok: false, errorCode: 'auth-required', error: 'A code is needed.' }
    }
    setTimeout(() => patchSession(receiverId, { state: 'active', stats: { height: 1080, fps: 30, bitrateKbps: 4400 } }), 900)
    return { ok: true }
  }

  const handle = (c: Command): CommandResult | void => {
    switch (c.type) {
      case 'source.select':
        return set({ selectedSource: c.source, sessions: state.sessions.map(s => ({ ...s, source: c.source })) })
      case 'sources.refresh':
        return set({ sources: state.sources.map(s => ({ ...s, thumbVersion: s.thumbVersion + 1 })) })
      case 'receiver.connect':
        return connect(c.receiverId, c.source ?? state.selectedSource)
      case 'receiver.disconnect':
        return set({ sessions: state.sessions.filter(s => s.receiverId !== c.receiverId) })
      case 'receiver.setVolume':
        return patchSession(c.receiverId, { volume: c.level })
      case 'receiver.setMuted':
        return patchSession(c.receiverId, { muted: c.muted })
      case 'receiver.addByAddress':
        return { ok: false, error: `Nothing that Farscreen can send to answered at ${c.address}.`, errorCode: 'unreachable' }
      case 'receiver.forget':
        return set({ receivers: state.receivers.filter(r => r.id !== c.receiverId) })
      case 'receiver.submitAuth':
        if (c.secret !== '1234') {
          set({ authPrompt: { receiverId: c.receiverId, kind: 'pin', error: 'That code was not right. (It is 1234 here.)' } })
          return { ok: false, error: 'That code was not right. (It is 1234 here.)', errorCode: 'auth-failed' }
        }
        set({ authPrompt: null, receivers: state.receivers.map(r => (r.id === c.receiverId ? { ...r, paired: true } : r)) })
        return connect(c.receiverId)
      case 'receiver.cancelAuth':
        return set({ authPrompt: null, sessions: state.sessions.filter(s => s.receiverId !== c.receiverId) })
      case 'discovery.rescan':
        set({ scanning: true })
        setTimeout(() => set({ scanning: false, receivers: state.receivers.length ? state.receivers : receivers() }), 3000)
        return
      case 'session.pause':
        return patchSession(c.receiverId, { state: 'paused' })
      case 'session.resume':
        return patchSession(c.receiverId, { state: 'active' })
      case 'sessions.stopAll':
        return set({ sessions: [] })
      case 'media.browse':
        return queue({ items: items(), currentId: null })
      case 'media.add': {
        const added = c.paths.map((path): MediaItem => {
          const name = path.split(/[\\/]/).pop() ?? path
          return { id: `m${counter++}`, path, name, title: name, kind: 'video', sizeBytes: 1e8, mime: 'video/mp4', durationSec: 300, subtitles: [] }
        })
        return queue({ items: [...state.queue.items, ...added] })
      }
      case 'media.remove':
        return queue({ items: state.queue.items.filter(i => i.id !== c.itemId) })
      case 'media.clear':
        return queue({ items: [], currentId: null, playback: { ...IDLE_PLAYBACK } })
      case 'media.move': {
        const list = state.queue.items.filter(i => i.id !== c.itemId)
        const item = state.queue.items.find(i => i.id === c.itemId)
        if (item) list.splice(c.toIndex, 0, item)
        return queue({ items: list })
      }
      case 'media.play':
        return play(c.itemId)
      case 'media.pause':
        return playback({ state: 'paused', positionSec: now() })
      case 'media.resume':
        return playback({ state: 'playing' })
      case 'media.stop':
        return playback({ state: 'idle', positionSec: 0 })
      case 'media.seek':
        return playback({ positionSec: c.positionSec })
      case 'media.next':
        return step(1)
      case 'media.previous':
        return step(-1)
      case 'media.setRepeat':
        return queue({ repeat: c.repeat })
      case 'media.setShuffle':
        return queue({ shuffle: c.shuffle })
      case 'media.setSubtitle':
        return queue({ subtitleId: c.subtitleId })
      case 'settings.update':
        return set({ settings: { ...state.settings, ...c.patch } })
      case 'settings.reset':
        return set({
          settings: {
            ...DEFAULT_SETTINGS, deviceName: 'DESK-PC',
            serverPort: state.settings.serverPort, remoteEnabled: state.settings.remoteEnabled, launchAtLogin: state.settings.launchAtLogin,
          },
        })
      case 'notice.dismiss':
        return set({ notices: state.notices.filter(n => n.id !== c.noticeId) })
      case 'app.setPanelPinned':
        return set({ panelPinned: c.pinned })
      case 'remote.resetPairing':
        return set({ server: { ...state.server, remoteCode: String(Math.floor(1e5 + Math.random() * 9e5)) } })
      case 'app.openSettings':
        location.search = `?window=settings&section=${c.section ?? 'general'}`
        return
      default:
        // eslint-disable-next-line no-console
        console.info('[mock] command', c)
    }
  }

  return {
    windowKind: query.get('window') === 'settings' ? 'settings' : 'panel',
    getState: async () => state,
    onState(listener) {
      listeners.add(listener)
      return () => void listeners.delete(listener)
    },
    onSignal(listener) {
      signals.add(listener)
      return () => void signals.delete(listener)
    },
    command: async command => handle(command) ?? { ok: true },
    pathForFile: file => `C:\\Dropped\\${file.name}`,
  }
}

/** Invented desktop and window pictures. */
export function mockThumb(source: CaptureSource): string {
  if (source.sourceId === 'window:103:0') return '' // shows the placeholder
  const hue = [...source.sourceId].reduce((n, ch) => n + ch.charCodeAt(0) * 17, 0) % 360
  const wide = source.kind === 'display'
  const line = (x: number, y: number, w: number): string => `<rect x="${x}" y="${y}" width="${w}" height="8" rx="4" fill="#0003"/>`
  const pane = (x: number, y: number, w: number, h: number, n: number): string =>
    `<g><rect x="${x}" y="${y}" width="${w}" height="${h}" rx="8" fill="#fff"/><rect x="${x}" y="${y}" width="${w}" height="26" rx="8" fill="#dfe3ee"/>` +
    Array.from({ length: n }, (_, i) => line(x + 20, y + 46 + i * 20, (w - 60) * (0.5 + ((i * 37) % 50) / 100))).join('') + '</g>'
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" width="720" height="${wide ? 480 : 420}"><defs><linearGradient id="g" x2="1" y2="1">` +
    `<stop stop-color="hsl(${hue} 45% 62%)"/><stop offset="1" stop-color="hsl(${(hue + 40) % 360} 50% 38%)"/></linearGradient></defs>` +
    `<rect width="720" height="480" fill="url(#g)"/>` +
    (wide ? pane(60, 50, 380, 300, 10) + pane(380, 130, 290, 240, 7) + '<rect y="448" width="720" height="32" fill="#1b2030"/>' : pane(0, 0, 720, 420, 16)) +
    '</svg>'
  return `data:image/svg+xml,${encodeURIComponent(svg)}`
}
