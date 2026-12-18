/**
 * Test rig for the media library: the real HTTP server, an in-memory store, and a scripted ffmpeg
 * (children made of streams, so no binary is needed).
 */
import { EventEmitter } from 'node:events'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { request } from 'node:http'
import type { IncomingHttpHeaders } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { PassThrough } from 'node:stream'
import { AppCommandBus } from '../../src/main/core/command-bus.ts'
import { Emitter } from '../../src/main/core/emitter.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { NoticeBoard } from '../../src/main/core/notices.ts'
import { AppStateHub } from '../../src/main/core/state-hub.ts'
import type { AppInfo, LanAddress, NetworkEvents, NetworkInfo, PinnedReceiver, Store, StoreEvents, StoredCredential } from '../../src/main/core/types.ts'
import { createLibrary } from '../../src/main/media/index.ts'
import type { Library, LibraryOptions } from '../../src/main/media/index.ts'
import type { ToolProcess } from '../../src/main/media/tools.ts'
import { createServerBundle } from '../../src/main/server/index.ts'
import { DEFAULT_SETTINGS } from '../../src/shared/model.ts'
import type { Settings } from '../../src/shared/model.ts'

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
  updateSettings(patch: Partial<Settings>): void {
    this.settings = { ...this.settings, ...patch }
    this.emit('settings', this.settings, Object.keys(patch) as Array<keyof Settings>)
  }
  resetSettings(): void {}
  getCredential(): StoredCredential | null {
    return null
  }
  setCredential(): void {}
  getPinned(): PinnedReceiver[] {
    return []
  }
  setPinned(): void {}
  getValue<T>(key: string, fallback: T): T {
    return this.values.has(key) ? (structuredClone(this.values.get(key)) as T) : fallback
  }
  setValue<T>(key: string, value: T): void {
    this.values.set(key, structuredClone(value))
  }
  flush(): void {}
}

class LoopbackNet extends Emitter<NetworkEvents> implements NetworkInfo {
  addresses(): LanAddress[] {
    return [{ address: '127.0.0.1', netmask: '255.0.0.0', iface: 'test', virtual: false }]
  }
  localAddressFor(): string {
    return '127.0.0.1'
  }
}

/** A scripted child process. */
export class FakeChild extends EventEmitter implements ToolProcess {
  readonly stdout = new PassThrough()
  readonly stderr = new PassThrough()
  killed = false
  exited = false
  readonly file: string
  readonly args: string[]
  constructor(file: string, args: string[]) {
    super()
    this.file = file
    this.args = args
  }
  kill(): void {
    if (this.killed || this.exited) return
    this.killed = true
    this.exit(null)
  }
  /** Ends the process: closes the pipes, then reports 'close'. */
  exit(code: number | null): void {
    if (this.exited) return
    this.exited = true
    this.stdout.end()
    this.stderr.end()
    setImmediate(() => this.emit('close', code, code === null ? 'SIGTERM' : null))
  }
  out(text: string | Buffer): void {
    if (!this.exited) this.stdout.write(text)
  }
}

export type Script = (child: FakeChild) => void

export interface FakeFfmpeg {
  children: FakeChild[]
  /** Overrides per test; return true when handled. */
  script: Script | null
  probes: Map<string, unknown>
  /** Encoders the synthetic test encode accepts. */
  workingEncoders: Set<string>
  spawner: (file: string, args: string[]) => ToolProcess
  conversions(): FakeChild[]
}

export const FFMPEG = 'C:\\tools\\ffmpeg.exe'
export const FFPROBE = 'C:\\tools\\ffprobe.exe'
const ENCODERS = ` Encoders:
 V..... = Video
 ------
 V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)
 V....D h264_qsv             H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (Intel Quick Sync Video acceleration) (codec h264)
 A....D aac                  AAC (Advanced Audio Coding)
 A....D ac3                  ATSC A/52A (AC-3)
 A....D libmp3lame           libmp3lame MP3 (MPEG audio layer 3) (codec mp3)
`

export function fakeFfmpeg(): FakeFfmpeg {
  const fake: FakeFfmpeg = {
    children: [],
    script: null,
    probes: new Map(),
    workingEncoders: new Set(['h264_qsv', 'libx264']),
    spawner: (file, args) => {
      const child = new FakeChild(file, args)
      fake.children.push(child)
      setImmediate(() => behave(fake, child))
      return child
    },
    conversions: () => fake.children.filter(c => c.args.at(-1) === 'pipe:1' && !c.args.includes('webvtt')),
  }
  return fake
}

function behave(fake: FakeFfmpeg, c: FakeChild): void {
  const { args } = c
  if (args.includes('-version')) {
    c.out(`${c.file.includes('ffprobe') ? 'ffprobe' : 'ffmpeg'} version 7.1-fake Copyright (c) 2000-2024\n`)
    return c.exit(0)
  }
  if (args.includes('-encoders')) {
    c.out(ENCODERS)
    return c.exit(0)
  }
  if (args.includes('lavfi')) {
    const encoder = args[args.indexOf('-c:v') + 1]!
    return c.exit(fake.workingEncoders.has(encoder) ? 0 : 1)
  }
  if (c.file === FFPROBE) {
    const path = args.at(-1)!
    const json = fake.probes.get(path)
    if (!json) {
      c.stderr.write('Invalid data found when processing input\n')
      return c.exit(1)
    }
    c.out(JSON.stringify(json))
    return c.exit(0)
  }
  if (fake.script) return fake.script(c)
  if (args.includes('webvtt')) {
    c.out('WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nFrom the file\n\n00:00:35.000 --> 00:00:36.500\nLater on\n')
    return c.exit(0)
  }
  // A conversion: emit data until killed.
  const timer = setInterval(() => {
    if (c.exited) return clearInterval(timer)
    c.out(Buffer.alloc(1024, 0x47))
  }, 5)
  c.on('close', () => clearInterval(timer))
}

export interface Rig {
  dir: string
  base: string
  store: MemoryStore
  bus: AppCommandBus
  state: AppStateHub
  notices: NoticeBoard
  http: ReturnType<typeof createServerBundle>['http']
  ff: FakeFfmpeg
  library: Library
  app: AppInfo
  file(name: string, data: Buffer | string): string
  newLibrary(options?: Partial<LibraryOptions>): Library
  stop(): Promise<void>
}

export async function createRig(options: { ffmpeg?: boolean; ffprobe?: boolean } = {}): Promise<Rig> {
  const dir = mkdtempSync(join(tmpdir(), 'farscreen-media-'))
  const store = new MemoryStore()
  const state = new AppStateHub()
  const bus = new AppCommandBus(nullLogger, () => store.settings)
  const notices = new NoticeBoard(() => undefined)
  const app: AppInfo = {
    version: '1.0.0', platform: 'win32', rootDir: dir, distDir: join(dir, 'dist'), userDataDir: dir, dev: false, deviceName: () => 'Test PC',
  }
  const base = { app, log: nullLogger, store, state, bus, notices }
  const { http } = createServerBundle({ ...base, net: new LoopbackNet() })
  await http.start()
  const ff = fakeFfmpeg()
  const libraries: Library[] = []
  const newLibrary = (extra: Partial<LibraryOptions> = {}): Library => {
    const lib = createLibrary({ ...base, http }, {
      spawner: ff.spawner,
      candidates: async () => ({ ffmpeg: options.ffmpeg === false ? [] : [FFMPEG], ffprobe: options.ffprobe === false ? [] : [FFPROBE] }),
      firstByteTimeoutMs: 2000,
      ...extra,
    })
    libraries.push(lib)
    return lib
  }
  const library = newLibrary()
  return {
    dir, base: `http://127.0.0.1:${http.port}`, store, bus, state, notices, http, ff, library, app, newLibrary,
    file(name, data) {
      const path = join(dir, name)
      writeFileSync(path, data)
      return path
    },
    async stop() {
      for (const l of libraries) l.dispose()
      await http.stop()
      state.dispose()
      notices.dispose()
      rmSync(dir, { recursive: true, force: true })
    },
  }
}

export interface Fetched {
  status: number
  headers: IncomingHttpHeaders
  body: Buffer
}

/** HTTP request like a TV makes it; `maxBytes` hangs up after that many bytes. */
export function fetchRaw(url: string, options: { method?: string; headers?: Record<string, string>; maxBytes?: number } = {}): Promise<Fetched> {
  return new Promise((resolve, reject) => {
    const req = request(url, { method: options.method ?? 'GET', headers: options.headers, agent: false }, res => {
      const chunks: Buffer[] = []
      let size = 0
      res.on('data', (c: Buffer) => {
        chunks.push(c)
        size += c.length
        if (options.maxBytes !== undefined && size >= options.maxBytes) {
          req.destroy()
          resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(chunks) })
        }
      })
      res.on('end', () => resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(chunks) }))
      res.on('error', () => resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(chunks) }))
    })
    // A connection cut before any response (the server dropped a superseded request) reads as status 0.
    req.on('error', err => ((err as NodeJS.ErrnoException).code === 'ECONNRESET' ? resolve({ status: 0, headers: {}, body: Buffer.alloc(0) }) : reject(err)))
    req.end()
  })
}
