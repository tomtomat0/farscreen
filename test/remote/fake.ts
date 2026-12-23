/**
 * A fake Farscreen computer for the phone remote: speaks the remote side of the web protocol
 * (src/shared/web.ts) over a real WebSocket, keeps a small app state that commands change, and
 * optionally serves the built page plus placeholder pictures so the page can be tried in a browser.
 *
 *   node test/remote/serve.ts     runs it on port 4805 with a sample state
 */
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import type { Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { join } from 'node:path'
import { WebSocketServer } from 'ws'
import type { WebSocket } from 'ws'
import type { Command, CommandResult } from '../../src/shared/commands.ts'
import { IDLE_PLAYBACK } from '../../src/shared/model.ts'
import type { CaptureSource, MediaItem, Receiver, Session } from '../../src/shared/model.ts'
import type { RemoteState, RemoteToServer, ServerToRemote } from '../../src/shared/web.ts'

export interface FakeOptions {
  port?: number
  /** Directory with remote.html, remote.js and remote.css to serve. */
  staticDir?: string
  /** Key from the QR code. */
  pairingKey?: string
  code?: string
  state?: RemoteState
  pingMs?: number
  /** Answer commands after this many ms. */
  commandDelayMs?: number
  log?: boolean
}

export interface Peer {
  ws: WebSocket
  received: RemoteToServer[]
  hello: Extract<RemoteToServer, { t: 'hello' }> | null
  previews: string[]
  send(message: ServerToRemote): void
  bye(reason: string): void
}

const CAPS = { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds' as const }

export function sampleState(): RemoteState {
  const sources: CaptureSource[] = [
    { kind: 'display', sourceId: 'screen:0:0', name: 'Screen 1', displayId: '1', width: 2560, height: 1440, primary: true, thumbVersion: 1 },
    { kind: 'display', sourceId: 'screen:1:0', name: 'Screen 2', displayId: '2', width: 1920, height: 1080, thumbVersion: 1 },
    ...['Holiday slides - Presentation', 'Inbox - Mail', 'Spreadsheet: budget 2027', 'Music player', 'Notes', 'Calendar', 'Video call', 'Photos']
      .map((name, i): CaptureSource => ({ kind: 'window', sourceId: `window:${100 + i}:0`, name, thumbVersion: 1 })),
  ]
  const receiver = (id: string, name: string, family: Receiver['family'], kind: Receiver['kind'], over: Partial<Receiver> = {}): Receiver => ({
    id, name, family, kind, host: '', port: 0, capabilities: { ...CAPS }, auth: 'none', paired: false, source: 'mdns', online: true,
    lastSeen: Date.now(), meta: {}, ...over,
  })
  const receivers = [
    receiver('cast:living', 'Living room TV', 'cast', 'tv', { model: 'Chromecast with Google TV' }),
    receiver('airplay:kitchen', 'Kitchen speaker', 'airplay', 'speaker', {
      capabilities: { ...CAPS, liveVideo: false, mediaVideo: false, images: false, liveLatency: 'seconds' },
    }),
    receiver('browser:ipad', 'iPad in the hall', 'browser', 'browser', { source: 'web', capabilities: { ...CAPS, liveLatency: 'realtime' } }),
    receiver('airplay:bedroom', 'Bedroom TV', 'airplay', 'tv', { auth: 'pin' }),
    receiver('dlna:office', 'Office projector', 'dlna', 'tv', { online: false, source: 'ssdp' }),
  ]
  const item = (id: string, title: string, kind: MediaItem['kind'], durationSec?: number, subs: MediaItem['subtitles'] = []): MediaItem => ({
    id, path: `${title}.x`, name: `${title}.x`, title, kind, sizeBytes: 1e8, mime: 'video/mp4', ...(durationSec ? { durationSec } : {}), subtitles: subs,
  })
  return {
    hostName: 'Study PC',
    selectedSource: { kind: 'display', sourceId: 'screen:0:0' },
    sources,
    receivers,
    sessions: [],
    queue: {
      items: [
        item('m1', 'Summer trip 2026', 'video', 754, [{ id: 's1', label: 'English', language: 'en', origin: 'sidecar' }, { id: 's2', label: 'Deutsch', language: 'de', origin: 'sidecar' }]),
        item('m2', 'Birthday song', 'audio', 201),
        item('m3', 'Lake at dawn', 'image'),
        item('m4', 'Long lecture recording with a very long title that does not fit', 'video', 5400),
      ],
      currentId: null,
      repeat: 'off',
      shuffle: false,
      subtitleId: null,
      playback: { ...IDLE_PLAYBACK },
    },
    notices: [],
    settings: { remoteInputEnabled: true, sendAudio: true, quality: 'auto' },
  }
}

/** The same computer on Linux with Wayland, where the desktop's own dialog picks what is shared. */
export function waylandState(): RemoteState {
  const portal = (sourceId: string, name: string, extra: Partial<CaptureSource> = {}): CaptureSource => ({ kind: 'display', sourceId, name, thumbVersion: 0, ...extra })
  return {
    ...sampleState(),
    platform: 'linux',
    selectedSource: null,
    sources: [
      portal('screen:portal', 'Shared screen or window'),
      portal('screen:portal-new', 'Choose another screen or window'),
      portal('screen:portal-virtual', 'Extra screen', { virtual: true }),
    ],
    sessions: [],
  }
}

export class FakeComputer {
  readonly peers: Peer[] = []
  readonly commands: Command[] = []
  state: RemoteState
  pairingKey: string
  code: string
  /** Keys issued so far (valid for hello). */
  readonly issued = new Set<string>()
  remoteEnabled = true
  /** Commands of these types never get an answer (to test timeouts). */
  readonly silent = new Set<string>()
  /** Picture requests seen: [kind, sourceId, key]. */
  readonly pictures: Array<[string, string, string]> = []
  private readonly opts: FakeOptions
  private server: Server | null = null
  private wss: WebSocketServer | null = null
  private timers: Array<ReturnType<typeof setInterval>> = []
  private nextKey = 1
  private previewVersion = 1

  constructor(opts: FakeOptions = {}) {
    this.opts = opts
    this.state = opts.state ?? sampleState()
    this.pairingKey = opts.pairingKey ?? 'PAIRINGKEY_0123456789ab'
    this.code = opts.code ?? '246810'
  }

  get port(): number {
    return (this.server?.address() as AddressInfo | null)?.port ?? 0
  }

  get url(): string {
    return `ws://127.0.0.1:${this.port}/ws`
  }

  async start(): Promise<this> {
    const server = createServer((req, res) => {
      const url = new URL(req.url ?? '/', 'http://x')
      const dir = this.opts.staticDir
      const files: Record<string, [string, string]> = {
        '/remote': ['remote.html', 'text/html; charset=utf-8'],
        '/remote/': ['remote.html', 'text/html; charset=utf-8'],
        '/remote.js': ['remote.js', 'text/javascript; charset=utf-8'],
        '/remote.css': ['remote.css', 'text/css; charset=utf-8'],
      }
      const file = files[url.pathname]
      if (dir && file) {
        try {
          const body = readFileSync(join(dir, file[0]))
          res.writeHead(200, { 'Content-Type': file[1], 'Cache-Control': 'no-store', 'Content-Security-Policy': "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src * data: blob:; connect-src 'self' ws:" })
          res.end(body)
        } catch {
          res.writeHead(404).end()
        }
        return
      }
      const m = /^\/api\/(thumb|preview)\/(.+)$/.exec(url.pathname)
      if (m) {
        const key = url.searchParams.get('k') ?? ''
        const id = decodeURIComponent(m[2])
        this.pictures.push([m[1], id, key])
        if (!this.issued.has(key) && key !== this.pairingKey) return void res.writeHead(403).end('Forbidden')
        res.writeHead(200, { 'Content-Type': 'image/svg+xml', 'Cache-Control': 'no-store' })
        res.end(picture(id, m[1] === 'preview' ? Number(url.searchParams.get('v')) : 0))
        return
      }
      res.writeHead(404).end('Not found')
    })
    const wss = new WebSocketServer({ noServer: true, maxPayload: 256 * 1024 })
    server.on('upgrade', (req, socket, head) => {
      if ((req.url ?? '').split('?')[0] !== '/ws') return void socket.destroy()
      wss.handleUpgrade(req, socket, head, ws => this.accept(ws))
    })
    this.server = server
    this.wss = wss
    await new Promise<void>((resolve, reject) => {
      server.once('error', reject)
      server.listen(this.opts.port ?? 0, '127.0.0.1', () => resolve())
    })
    this.timers.push(setInterval(() => {
      for (const p of this.peers) if (p.hello) p.send({ t: 'ping' })
    }, this.opts.pingMs ?? 6000))
    this.timers.push(setInterval(() => this.tickPreviews(), 1000))
    this.timers.push(setInterval(() => this.tickPlayback(), 1000))
    for (const t of this.timers) t.unref()
    return this
  }

  async stop(): Promise<void> {
    for (const t of this.timers) clearInterval(t)
    this.timers = []
    for (const p of this.peers) p.ws.terminate()
    this.wss?.close()
    const server = this.server
    this.server = null
    if (server) {
      server.closeAllConnections()
      await new Promise<void>(resolve => server.close(() => resolve()))
    }
  }

  /** Online peers (greeted and open). */
  get online(): Peer[] {
    return this.peers.filter(p => p.hello && p.ws.readyState === p.ws.OPEN)
  }

  /** Changes the state and pushes it to every phone. */
  update(change: (state: RemoteState) => void): void {
    change(this.state)
    for (const p of this.online) p.send({ t: 'state', state: this.state })
  }

  dropAll(): void {
    for (const p of this.peers) p.ws.terminate()
  }

  private accept(ws: WebSocket): void {
    const peer: Peer = {
      ws,
      received: [],
      hello: null,
      previews: [],
      send: message => {
        if (ws.readyState === ws.OPEN) ws.send(JSON.stringify(message))
      },
      bye: reason => {
        peer.send({ t: 'bye', reason })
        ws.close(1000)
      },
    }
    this.peers.push(peer)
    ws.on('message', data => {
      let message: RemoteToServer
      try {
        message = JSON.parse(String(data)) as RemoteToServer
      } catch {
        return
      }
      peer.received.push(message)
      if (this.opts.log) console.log('<-', JSON.stringify(message).slice(0, 200))
      if (message.t === 'hello') return this.greet(peer, message)
      if (!peer.hello) return
      if (message.t === 'previews') peer.previews = message.sourceIds
      else if (message.t === 'command') this.command(peer, message.id, message.command)
    })
  }

  private greet(peer: Peer, hello: Extract<RemoteToServer, { t: 'hello' }>): void {
    const deny = (reason: string): void => {
      peer.send({ t: 'denied', reason })
      peer.bye(reason)
    }
    if (!this.remoteEnabled) return deny('The phone remote is switched off in Farscreen settings.')
    let key: string | null = null
    if (hello.key && this.issued.has(hello.key)) key = hello.key
    else if (hello.key && hello.key === this.pairingKey) key = this.issue()
    else if (hello.code) {
      if (hello.code === this.code) key = this.issue()
      else return deny('That code is not right. Check the code shown on the computer.')
    } else if (hello.key) return deny('This phone is not paired any more. Scan the code on the computer again.')
    else return deny('Enter the six-digit code shown on the computer.')
    peer.hello = hello
    peer.send({ t: 'welcome', v: 1, key, state: this.state })
  }

  private issue(): string {
    const key = `ISSUED_${String(this.nextKey++).padStart(4, '0')}_abcdefgh`
    this.issued.add(key)
    return key
  }

  private command(peer: Peer, id: number, command: Command): void {
    this.commands.push(command)
    if (this.silent.has(command.type)) return
    const answer = (): void => {
      const result = this.apply(command)
      peer.send({ t: 'result', id, result })
      if (result.ok && !command.type.startsWith('input.')) {
        for (const p of this.online) p.send({ t: 'state', state: this.state })
      }
    }
    const delay = this.opts.commandDelayMs ?? 0
    if (delay > 0) setTimeout(answer, delay).unref()
    else answer()
  }

  private apply(command: Command): CommandResult {
    const s = this.state
    const session = (receiverId: string): Session | undefined => s.sessions.find(x => x.receiverId === receiverId)
    switch (command.type) {
      case 'source.select':
        s.selectedSource = command.source
        for (const x of s.sessions) x.source = command.source
        return { ok: true }
      case 'receiver.connect': {
        const r = s.receivers.find(x => x.id === command.receiverId)
        if (!r) return { ok: false, error: 'That screen is gone.', errorCode: 'invalid' }
        if (!r.online) return { ok: false, error: `${r.name} is not reachable.`, errorCode: 'unreachable' }
        if (session(r.id)) return { ok: true }
        s.sessions.push({
          id: `s-${r.id}`, receiverId: r.id, source: s.selectedSource ?? { kind: 'audio' }, state: 'active', transport: 'hls',
          latency: r.capabilities.liveLatency, startedAt: Date.now(), volume: r.capabilities.volume ? 0.6 : null, muted: false,
        })
        return { ok: true }
      }
      case 'receiver.disconnect':
        s.sessions = s.sessions.filter(x => x.receiverId !== command.receiverId)
        return { ok: true }
      case 'receiver.setVolume': {
        const x = session(command.receiverId)
        if (x) x.volume = command.level
        return { ok: true }
      }
      case 'receiver.setMuted': {
        const x = session(command.receiverId)
        if (x) x.muted = command.muted
        return { ok: true }
      }
      case 'session.pause':
      case 'session.resume': {
        const x = session(command.receiverId)
        if (x) x.state = command.type === 'session.pause' ? 'paused' : 'active'
        return { ok: true }
      }
      case 'sessions.stopAll':
        s.sessions = []
        return { ok: true }
      case 'media.play': {
        const item = s.queue.items.find(i => i.id === command.itemId) ?? s.queue.items[0]
        if (!item) return { ok: false, error: 'There is nothing to play.', errorCode: 'invalid' }
        s.selectedSource = { kind: 'media' }
        s.queue.currentId = item.id
        s.queue.playback = { state: 'playing', positionSec: 0, durationSec: item.durationSec ?? null, at: Date.now() }
        return { ok: true }
      }
      case 'media.pause':
        s.queue.playback = { ...s.queue.playback, state: 'paused', at: Date.now() }
        return { ok: true }
      case 'media.resume':
        s.queue.playback = { ...s.queue.playback, state: 'playing', at: Date.now() }
        return { ok: true }
      case 'media.stop':
        s.queue.playback = { ...IDLE_PLAYBACK }
        return { ok: true }
      case 'media.seek':
        s.queue.playback = { ...s.queue.playback, positionSec: command.positionSec, at: Date.now() }
        return { ok: true }
      case 'media.next':
      case 'media.previous': {
        const i = s.queue.items.findIndex(x => x.id === s.queue.currentId)
        const next = s.queue.items[(i + (command.type === 'media.next' ? 1 : -1) + s.queue.items.length) % s.queue.items.length]
        if (next) return this.apply({ type: 'media.play', itemId: next.id })
        return { ok: true }
      }
      case 'media.setRepeat':
        s.queue.repeat = command.repeat
        return { ok: true }
      case 'media.setShuffle':
        s.queue.shuffle = command.shuffle
        return { ok: true }
      case 'media.setSubtitle':
        s.queue.subtitleId = command.subtitleId
        return { ok: true }
      case 'media.remove':
        s.queue.items = s.queue.items.filter(i => i.id !== command.itemId)
        return { ok: true }
      case 'media.clear':
        s.queue.items = []
        s.queue.currentId = null
        s.queue.playback = { ...IDLE_PLAYBACK }
        return { ok: true }
      case 'media.move': {
        const i = s.queue.items.findIndex(x => x.id === command.itemId)
        if (i < 0) return { ok: false, error: 'That file is gone.', errorCode: 'invalid' }
        const [item] = s.queue.items.splice(i, 1)
        s.queue.items.splice(Math.min(command.toIndex, s.queue.items.length), 0, item)
        return { ok: true }
      }
      case 'sources.refresh':
        for (const x of s.sources) x.thumbVersion++
        return { ok: true }
      case 'discovery.rescan':
        return { ok: true }
      case 'input.pointerMove':
      case 'input.pointerButton':
      case 'input.scroll':
      case 'input.text':
      case 'input.key':
        return s.settings.remoteInputEnabled
          ? { ok: true }
          : { ok: false, error: 'Control from the phone is switched off on the computer.', errorCode: 'invalid' }
      default:
        return { ok: false, error: 'This action is not available from a remote.', errorCode: 'invalid' }
    }
  }

  private tickPreviews(): void {
    this.previewVersion++
    for (const p of this.online) {
      for (const id of p.previews) p.send({ t: 'preview', sourceId: id, version: this.previewVersion })
    }
  }

  private tickPlayback(): void {
    const p = this.state.queue.playback
    if (p.state !== 'playing') return
    // Report now and then, like a real receiver; the page extrapolates in between.
    if (Math.floor(Date.now() / 1000) % 5 !== 0) return
    this.update(s => {
      const passed = (Date.now() - p.at) / 1000
      s.queue.playback = { ...p, positionSec: Math.min(p.positionSec + passed, p.durationSec ?? Infinity), at: Date.now() }
    })
  }
}

function picture(id: string, version: number): string {
  const hue = [...id].reduce((h, c) => (h * 31 + c.charCodeAt(0)) % 360, 7)
  const label = id.startsWith('screen') ? `Screen ${Number(id.split(':')[1]) + 1}` : 'Window'
  const bar = version > 0 ? `<rect x="0" y="170" width="${(version * 37) % 320}" height="10" fill="#ffb02e"/>` : ''
  return `<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180" viewBox="0 0 320 180">` +
    `<rect width="320" height="180" fill="hsl(${hue},45%,35%)"/>` +
    `<rect x="16" y="16" width="180" height="14" rx="3" fill="rgba(255,255,255,.5)"/>` +
    `<rect x="16" y="40" width="120" height="70" rx="6" fill="rgba(255,255,255,.25)"/>` +
    `<text x="304" y="160" font-family="sans-serif" font-size="18" fill="#fff" text-anchor="end">${label}${version ? ' live' : ''}</text>${bar}</svg>`
}
