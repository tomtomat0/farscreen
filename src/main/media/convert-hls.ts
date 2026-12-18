/**
 * Converted media for receivers that read files with byte ranges (AirPlay video: Apple's player
 * refuses an endless response without Content-Length and Range support).
 *
 * Why HLS written to files: a converted file only gets its final length once ffmpeg is done, and
 * a whole film takes minutes to convert, so neither "publish the growing file" (receivers would
 * read the length of the moment and stop there) nor "wait for ffmpeg to finish" works. Instead
 * ffmpeg writes an EVENT playlist of short segments into a private temporary folder. Every segment
 * is complete when it appears (`temp_file`), so it is served as an ordinary file, with Range,
 * Content-Length and ETag. The playlist grows until ffmpeg adds #EXT-X-ENDLIST. HLS is what these
 * receivers play natively. Like the piped conversion, it starts at `startSec` and is announced as
 * not seekable: a seek prepares the file again from the new position.
 */
import { mkdirSync, readdirSync, rmSync, statSync } from 'node:fs'
import { readFile, rm } from 'node:fs/promises'
import type { IncomingMessage, ServerResponse } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { randomId } from '../core/ids.ts'
import type { Disposable, Logger, PublishedResource } from '../core/types.ts'
import type { H264Encoder, Spawner, ToolProcess } from './tools.ts'
import { kill } from './tools.ts'

export const HLS_MIME = 'application/vnd.apple.mpegurl'
/** Segments that must exist before the playlist is handed out (or the end of the conversion). */
const MIN_SEGMENTS = 2
const SEGMENT_SEC = 4
const POLL_MS = 200
const STDERR_TAIL = 4096

/** Parent of every conversion folder; each running app owns `<pid>-<random>` folders in it. */
export function convertRoot(): string {
  return join(tmpdir(), 'farscreen-convert')
}

/**
 * Removes folders left behind by earlier runs (crash, power loss). Folders of a process that is
 * still alive are kept: they may belong to a second instance.
 */
export function cleanStaleConversions(root = convertRoot(), alive: (pid: number) => boolean = processAlive): number {
  let removed = 0
  let names: string[]
  try {
    names = readdirSync(root)
  } catch {
    return 0
  }
  for (const name of names) {
    // Only folders this code made (`<pid>-<random>`): anything else is not ours to delete.
    const match = /^(\d+)-[\w-]+$/.exec(name)
    if (!match) continue
    const pid = Number(match[1])
    if (pid === process.pid || (pid > 0 && alive(pid))) continue
    try {
      rmSync(join(root, name), { recursive: true, force: true, maxRetries: 2 })
      removed++
    } catch {
      // in use or protected: try again next time
    }
  }
  return removed
}

function processAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch (err) {
    return (err as NodeJS.ErrnoException).code === 'EPERM'
  }
}

/** Output options that make ffmpeg write HLS into `dir`. */
export function hlsOutputArgs(folder: string, segments: 'fmp4' | 'mpegts'): string[] {
  const ext = segments === 'fmp4' ? 'm4s' : 'ts'
  // Forward slashes: ffmpeg's hls muxer finds the folder of the playlist (where it puts init.mp4)
  // only by '/'. With Windows backslashes it wrote init.mp4 into the working directory (ffmpeg 9.1).
  const dir = folder.replace(/\\/g, '/')
  const inDir = (name: string): string => `${dir.replace(/\/+$/, '')}/${name}`
  return [
    '-f', 'hls', '-hls_time', String(SEGMENT_SEC), '-hls_list_size', '0', '-hls_playlist_type', 'event',
    '-hls_segment_type', segments,
    ...(segments === 'fmp4' ? ['-hls_fmp4_init_filename', 'init.mp4'] : []),
    // temp_file: segments appear under their final name only once complete.
    '-hls_flags', 'temp_file+independent_segments',
    '-hls_segment_filename', inDir(`seg-%05d.${ext}`),
    inDir('index.m3u8'),
  ]
}

export interface HlsConversionOptions {
  log: Logger
  spawner: Spawner
  ffmpeg: string
  /** Full arguments for one attempt, writing with `output` (see hlsOutputArgs). */
  args(encoder: H264Encoder | null, output: string[]): string[]
  encoders(): Array<H264Encoder | null>
  encoderFailed(encoder: H264Encoder): void
  segments: 'fmp4' | 'mpegts'
  /** How long a playlist request waits for the first segments. */
  firstSegmentTimeoutMs: number
  /** Serves a finished file (with Range) and returns its resource. */
  publish(path: string, mime: string, name: string): PublishedResource
  route(prefix: string, handler: (req: IncomingMessage, res: ServerResponse) => void | Promise<void>): Disposable
  prefix: string
  /** Address of the receiver, for the absolute segment URLs in the playlist. */
  host: string | null
  root?: string
}

/** One conversion into a temporary folder, served as an HLS playlist at `<prefix>index.m3u8`. */
export class HlsConversion {
  readonly path: string
  readonly dir: string
  private readonly opts: HlsConversionOptions
  private readonly routeHandle: Disposable
  private readonly published = new Map<string, PublishedResource>()
  private child: ToolProcess | null = null
  private finished = false
  private failed = false
  private disposed = false

  constructor(opts: HlsConversionOptions) {
    this.opts = opts
    this.path = opts.prefix
    this.dir = join(opts.root ?? convertRoot(), `${process.pid}-${randomId(9)}`)
    mkdirSync(this.dir, { recursive: true })
    this.routeHandle = opts.route(opts.prefix, (req, res) => this.handle(req, res))
    this.attempt(opts.encoders(), 0)
  }

  /** True once ffmpeg wrote the whole file. */
  get done(): boolean {
    return this.finished
  }

  private attempt(encoders: Array<H264Encoder | null>, i: number): void {
    if (this.disposed) return
    const encoder = encoders[i] ?? null
    clearDir(this.dir)
    let child: ToolProcess
    try {
      child = this.opts.spawner(this.opts.ffmpeg, this.opts.args(encoder, hlsOutputArgs(this.dir, this.opts.segments)))
    } catch (err) {
      this.opts.log.warn(`ffmpeg could not start: ${(err as Error).message}`)
      this.failed = true
      return
    }
    this.child = child
    let stderr = ''
    child.stderr.on('data', (c: Buffer) => {
      stderr = (stderr + c.toString('utf8')).slice(-STDERR_TAIL)
    })
    child.stderr.on('error', () => undefined)
    child.stdout.on('error', () => undefined)
    child.stdout.resume()
    let ended = false
    const end = (code: number | null, error?: Error): void => {
      if (ended || this.child !== child) return
      ended = true
      this.child = null
      if (this.disposed) return
      if (code === 0) {
        this.finished = true
        return
      }
      const detail = error ? error.message : stderr.trim().split('\n').slice(-3).join(' | ')
      if (segmentCount(this.dir) === 0 && encoder && encoder !== 'libx264' && i + 1 < encoders.length) {
        this.opts.log.warn(`encoder ${encoder} failed (${detail}); trying ${encoders[i + 1]}`)
        this.opts.encoderFailed(encoder)
        this.attempt(encoders, i + 1)
        return
      }
      this.opts.log.warn(`ffmpeg stopped with code ${code}: ${detail}`)
      this.failed = true
    }
    child.on('error', err => end(null, err))
    child.on('close', code => end(code))
  }

  private async handle(req: IncomingMessage, res: ServerResponse): Promise<void> {
    res.on('error', () => undefined)
    const cors = { 'Access-Control-Allow-Origin': '*' }
    if (req.method === 'OPTIONS') {
      res.writeHead(204, { Allow: 'GET, HEAD, OPTIONS', ...cors, 'Access-Control-Allow-Headers': 'Range' })
      res.end()
      return
    }
    if (req.method !== 'GET' && req.method !== 'HEAD') return void send(res, 405, 'text/plain', 'Method not allowed\n')
    const name = new URL(req.url ?? '/', 'http://x').pathname.slice(this.path.length)
    if (this.disposed || name !== 'index.m3u8') return void send(res, 404, 'text/plain', 'Not found\n')
    const playlist = await this.waitForPlaylist(req)
    if (res.destroyed) return
    if (playlist === null) {
      return void send(res, this.failed || this.disposed ? 500 : 503, 'text/plain', 'The conversion has not produced anything yet.\n', { 'Retry-After': '1' })
    }
    send(res, 200, HLS_MIME, this.rewrite(playlist), { 'Cache-Control': 'no-cache, no-store', ...cors }, req.method === 'HEAD')
  }

  /** The playlist once it lists enough segments (or the conversion ended), null after the timeout. */
  private async waitForPlaylist(req: IncomingMessage): Promise<string | null> {
    const deadline = Date.now() + this.opts.firstSegmentTimeoutMs
    let closed = false
    req.socket.once('close', () => (closed = true))
    for (;;) {
      const text = await readFile(join(this.dir, 'index.m3u8'), 'utf8').catch(() => null)
      const over = this.finished || this.failed || this.disposed
      if (text !== null && (segmentLines(text).length >= MIN_SEGMENTS || over)) {
        // A conversion that broke off still ends cleanly at what was converted.
        return this.failed && !text.includes('#EXT-X-ENDLIST') ? `${text.trimEnd()}\n#EXT-X-ENDLIST\n` : text
      }
      if (over || closed || Date.now() >= deadline) return null
      await new Promise(resolve => setTimeout(resolve, POLL_MS))
    }
  }

  /** Relative names become the published (Range-capable) URLs of the finished files. */
  private rewrite(playlist: string): string {
    const url = (name: string): string | null => {
      if (!/^[\w.-]+$/.test(name) || name.endsWith('.tmp')) return null
      let res = this.published.get(name)
      if (!res) {
        const mime = name.endsWith('.ts') ? 'video/mp2t' : 'video/mp4'
        res = this.opts.publish(join(this.dir, name), mime, name)
        this.published.set(name, res)
      }
      return res.urlFor(this.opts.host)
    }
    return playlist
      .split(/\r?\n/)
      .map(line => {
        if (line.startsWith('#EXT-X-MAP:')) return line.replace(/URI="([^"]+)"/, (m, n: string) => (url(n) ? `URI="${url(n)}"` : m))
        if (line === '' || line.startsWith('#')) return line
        return url(line.trim()) ?? line
      })
      .join('\n')
  }

  /** Stops ffmpeg, withdraws every URL and deletes the folder. Idempotent. */
  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.routeHandle.dispose()
    if (this.child) kill(this.child)
    for (const res of this.published.values()) res.dispose()
    this.published.clear()
    const dir = this.dir
    const remove = (attempt: number): void => {
      // ffmpeg may still hold a file for a moment after kill (Windows refuses to delete it then).
      void rm(dir, { recursive: true, force: true }).catch(() => {
        if (attempt < 5) setTimeout(() => remove(attempt + 1), 500 * (attempt + 1)).unref()
      })
    }
    remove(0)
  }
}

function segmentLines(playlist: string): string[] {
  return playlist.split(/\r?\n/).filter(l => l !== '' && !l.startsWith('#'))
}

function segmentCount(dir: string): number {
  try {
    return readdirSync(dir).filter(n => /^seg-\d+\.(m4s|ts)$/.test(n) && statSync(join(dir, n)).size > 0).length
  } catch {
    return 0
  }
}

function clearDir(dir: string): void {
  try {
    for (const n of readdirSync(dir)) rmSync(join(dir, n), { force: true, recursive: true })
  } catch {
    // nothing there yet
  }
}

function send(res: ServerResponse, status: number, mime: string, body: string, headers: Record<string, string> = {}, head = false): void {
  if (res.destroyed || res.headersSent) return
  const data = Buffer.from(body, 'utf8')
  res.writeHead(status, { 'Content-Type': mime, 'Content-Length': String(data.length), ...headers })
  res.end(head ? undefined : data)
}
