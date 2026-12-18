import { mkdtempSync, rmSync } from 'node:fs'
import { request } from 'node:http'
import type { IncomingHttpHeaders } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { WebSocket } from 'ws'
import { AppCommandBus } from '../../src/main/core/command-bus.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { NoticeBoard } from '../../src/main/core/notices.ts'
import { AppStateHub } from '../../src/main/core/state-hub.ts'
import type {
  AppInfo, LanAddress, NetworkEvents, NetworkInfo, PinnedReceiver, ReceiverDraft, ReceiverRegistry,
  RegistryEvents, Store, StoreEvents, StoredCredential, WebClient, WebHub,
} from '../../src/main/core/types.ts'
import { createServerBundle } from '../../src/main/server/index.ts'
import type { HubLimits } from '../../src/main/server/hub.ts'
import { DEFAULT_SETTINGS } from '../../src/shared/model.ts'
import type { Receiver, Settings } from '../../src/shared/model.ts'
import type { ReceiverToServer, ServerToReceiver } from '../../src/shared/web.ts'

export const sleep = (ms: number): Promise<void> => new Promise(r => setTimeout(r, ms))

export async function until(check: () => boolean, ms = 3000): Promise<void> {
  const end = Date.now() + ms
  while (!check()) {
    if (Date.now() > end) throw new Error('condition not reached in time')
    await sleep(5)
  }
}

export class MemoryStore extends Emitter<StoreEvents> implements Store {
  settings: Settings = { ...DEFAULT_SETTINGS }
  values = new Map<string, unknown>()
  /** Stands in for the sealed part of the settings file. */
  credentials = new Map<string, StoredCredential>()
  updateSettings(patch: Partial<Settings>): void {
    this.settings = { ...this.settings, ...patch }
    this.emit('settings', this.settings, Object.keys(patch) as Array<keyof Settings>)
  }
  resetSettings(): void {}
  getCredential(id: string): StoredCredential | null {
    const c = this.credentials.get(id)
    return c ? structuredClone(c) : null
  }
  setCredential(id: string, credential: StoredCredential | null): void {
    if (credential) this.credentials.set(id, structuredClone(credential))
    else this.credentials.delete(id)
  }
  getPinned(): PinnedReceiver[] {
    return []
  }
  setPinned(): void {}
  getValue<T>(key: string, fallback: T): T {
    return this.values.has(key) ? (structuredClone(this.values.get(key)) as T) : fallback
  }
  setValue<T>(key: string, value: T): void {
    if (value === undefined) this.values.delete(key)
    else this.values.set(key, structuredClone(value))
  }
  flush(): void {}
}

export class FakeNet extends Emitter<NetworkEvents> implements NetworkInfo {
  list: LanAddress[] = [{ address: '127.0.0.1', netmask: '255.0.0.0', iface: 'test', virtual: false }]
  addresses(): LanAddress[] {
    return this.list
  }
  localAddressFor(): string {
    return '127.0.0.1'
  }
}

export class FakeRegistry extends Emitter<RegistryEvents> implements ReceiverRegistry {
  map = new Map<string, Receiver>()
  list(): Receiver[] {
    return [...this.map.values()]
  }
  get(id: string): Receiver | undefined {
    return this.map.get(id)
  }
  upsert(draft: ReceiverDraft, source: Receiver['source']): Receiver {
    const r: Receiver = { ...draft, source, online: true, lastSeen: Date.now(), paired: false }
    this.map.set(r.id, r)
    return r
  }
  markOffline(id: string): void {
    const r = this.map.get(id)
    if (r) this.map.set(id, { ...r, online: false })
  }
  remove(id: string): void {
    this.map.delete(id)
  }
  refreshPaired(): void {}
  setInUse(): void {}
}

export interface Rig {
  dir: string
  base: string
  store: MemoryStore
  state: AppStateHub
  bus: AppCommandBus
  notices: NoticeBoard
  app: AppInfo
  net: FakeNet
  http: ReturnType<typeof createServerBundle>['http']
  hub: ReturnType<typeof createServerBundle>['hub']
  deps: Parameters<typeof createServerBundle>[0] & { bus: AppCommandBus }
  stop(): Promise<void>
}

export async function createRig(limits?: Partial<HubLimits>): Promise<Rig> {
  const dir = mkdtempSync(join(tmpdir(), 'farscreen-test-'))
  const store = new MemoryStore()
  store.settings.serverPort = 0
  const state = new AppStateHub()
  const bus = new AppCommandBus(nullLogger, () => store.settings)
  const notices = new NoticeBoard(() => undefined)
  const app: AppInfo = {
    version: '1.2.3', platform: 'win32', rootDir: dir, distDir: join(dir, 'dist'), userDataDir: dir, dev: false,
    deviceName: () => 'Study PC',
  }
  const net = new FakeNet()
  const deps = { app, log: nullLogger, store, state, bus, notices, net }
  const { http, hub } = createServerBundle(deps, limits)
  await http.start()
  return {
    dir, base: `http://127.0.0.1:${http.port}`, store, state, bus, notices, app, net, http, hub, deps,
    async stop() {
      await http.stop()
      state.dispose()
      notices.dispose()
      rmSync(dir, { recursive: true, force: true })
    },
  }
}

/** Raw request: unlike fetch it allows any Host header and unnormalised paths. */
export function raw(
  port: number,
  path: string,
  options: { method?: string; headers?: Record<string, string> } = {},
): Promise<{ status: number; headers: IncomingHttpHeaders; body: Buffer }> {
  return new Promise((resolve, reject) => {
    const req = request({ host: '127.0.0.1', port, path, method: options.method ?? 'GET', headers: options.headers, agent: false }, res => {
      const chunks: Buffer[] = []
      res.on('data', c => chunks.push(c))
      res.on('end', () => resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(chunks) }))
      res.on('error', reject)
    })
    req.on('error', reject)
    req.end()
  })
}

/** Scripted web page: collects messages and answers pings unless told not to. */
export class Page {
  readonly ws: WebSocket
  readonly messages: any[] = []
  closed = false
  status = 0
  answerPings = true
  constructor(port: number, options: { origin?: string; host?: string } = {}) {
    this.ws = new WebSocket(`ws://127.0.0.1:${port}/ws`, {
      origin: options.origin,
      headers: options.host ? { Host: options.host } : {},
    })
    this.ws.on('message', data => {
      const m = JSON.parse(String(data))
      if (m.t === 'ping' && this.answerPings) this.send({ t: 'pong' })
      else this.messages.push(m)
    })
    this.ws.on('close', () => (this.closed = true))
    this.ws.on('error', () => (this.closed = true))
    this.ws.on('unexpected-response', (_req, res) => {
      this.status = res.statusCode ?? 0
      this.closed = true
      res.resume()
    })
  }
  async opened(): Promise<this> {
    await until(() => this.ws.readyState === WebSocket.OPEN || this.closed)
    return this
  }
  send(message: unknown): void {
    if (this.ws.readyState === WebSocket.OPEN) this.ws.send(typeof message === 'string' ? message : JSON.stringify(message))
  }
  async next(t: string, ms = 3000): Promise<any> {
    await until(() => this.messages.some(m => m.t === t), ms)
    return this.messages.splice(this.messages.findIndex(m => m.t === t), 1)[0]
  }
  has(t: string): boolean {
    return this.messages.some(m => m.t === t)
  }
}

export const CAPS = {
  webrtc: true, mse: true, rtcVideoCodecs: ['video/h264', 'video/vp8'],
  playable: ['video/mp4', 'video/mp4; codecs="avc1.640028"', 'audio/mp4; codecs="mp4a.40.2"', 'video/webm', 'audio/mpeg'],
  screenWidth: 1920, screenHeight: 1080,
}

export type ReceiverHello = Extract<ReceiverToServer, { t: 'hello' }>

export function receiverHello(deviceId: string, over: Partial<ReceiverHello> = {}): ReceiverHello {
  return { t: 'hello', role: 'receiver', v: 1, deviceId, name: 'Kitchen', userAgent: 'Mozilla/5.0 (X11; Linux x86_64)', caps: CAPS, ...over }
}

/** In-memory WebClient for driver tests. */
export class FakeClient implements WebClient<ReceiverToServer, ServerToReceiver> {
  readonly id = Math.random().toString(36).slice(2)
  readonly userAgent = 'test'
  readonly remoteAddress: string
  open = true
  answerPings = true
  sent: ServerToReceiver[] = []
  private message = new Set<(m: ReceiverToServer) => void>()
  private closing = new Set<() => void>()
  constructor(remoteAddress = '192.168.1.50') {
    this.remoteAddress = remoteAddress
  }
  send(m: ServerToReceiver): void {
    if (!this.open) return
    if (m.t === 'ping') {
      if (this.answerPings) setImmediate(() => this.say({ t: 'pong' }))
      return
    }
    this.sent.push(m)
  }
  onMessage(l: (m: ReceiverToServer) => void): () => void {
    this.message.add(l)
    return () => this.message.delete(l)
  }
  onClose(l: () => void): () => void {
    this.closing.add(l)
    return () => this.closing.delete(l)
  }
  close(reason: string): void {
    this.send({ t: 'bye', reason })
    this.drop()
  }
  drop(): void {
    if (!this.open) return
    this.open = false
    for (const l of [...this.closing]) l()
  }
  say(m: ReceiverToServer): void {
    if (this.open) for (const l of [...this.message]) l(m)
  }
  last<T extends ServerToReceiver['t']>(t: T): Extract<ServerToReceiver, { t: T }> | undefined {
    return this.sent.filter(m => m.t === t).at(-1) as Extract<ServerToReceiver, { t: T }> | undefined
  }
}

export class FakeHub implements WebHub {
  receiver!: Parameters<WebHub['onReceiver']>[0]
  remote!: Parameters<WebHub['onRemote']>[0]
  onReceiver(h: Parameters<WebHub['onReceiver']>[0]): void {
    this.receiver = h
  }
  onRemote(h: Parameters<WebHub['onRemote']>[0]): void {
    this.remote = h
  }
}
