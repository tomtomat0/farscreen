/**
 * The player behind the peers: fetches what a receiver is told to play, as a receiver does, and
 * keeps it. Files and endless answers come with one request from byte 0; HLS is polled like a live
 * stream, starting three segments before the end. The clock runs from the first bytes on.
 */
import { createHash } from 'node:crypto'
import { createWriteStream } from 'node:fs'
import type { WriteStream } from 'node:fs'
import { readFile } from 'node:fs/promises'
import { get } from 'node:http'
import type { ClientRequest, IncomingMessage } from 'node:http'
import { join } from 'node:path'
import { say } from './common.ts'
import { inspect, probe } from './inspect.ts'
import type { Inspection } from './inspect.ts'

export interface Played {
  url: string
  /** Where the bytes are kept. */
  file: string
  how: 'file' | 'hls'
  status: number
  headers: Record<string, unknown>
  bytes: number
  /** The answer ended by itself: a whole file. */
  whole: boolean
  sha256: string
  /** HLS: segments fetched, and requests for a segment that was gone. */
  segments: number
  missed: number
  /** A second request for the middle of a whole file, as players make when somebody seeks. */
  range: { status: number; contentRange: string | null; bytes: number; from: number; same: boolean } | null
  inspection: Inspection | null
  error?: string
}

const answerOf = (url: string, headers: Record<string, string>, onRequest?: (r: ClientRequest) => void): Promise<IncomingMessage> =>
  new Promise((resolve, reject) => {
    // One connection each, like the media stacks of TVs.
    const req = get(url, { headers, agent: false }, resolve)
    req.on('error', reject)
    req.setTimeout(15000, () => req.destroy(new Error('no data for 15 s')))
    onRequest?.(req)
  })

async function bytesOf(url: string, headers: Record<string, string> = {}): Promise<{ res: IncomingMessage; body: Buffer }> {
  const res = await answerOf(url, headers)
  const parts: Buffer[] = []
  for await (const part of res) parts.push(part as Buffer)
  return { res, body: Buffer.concat(parts) }
}

export class Play {
  readonly url: string
  readonly file: string
  readonly headers: Record<string, string>
  how: Played['how'] = 'file'
  state: 'loading' | 'playing' | 'failed' = 'loading'
  /** Known once a whole file is there. */
  durationSec: number | null = null
  paused = false
  private startSec: number
  private at = 0
  private status = 0
  private answerHeaders: Record<string, unknown> = {}
  private bytes = 0
  private whole = false
  private segments = 0
  private missed = 0
  private range: Played['range'] = null
  private error: string | undefined
  private stopped = false
  private readonly hash = createHash('sha256')
  private readonly out: WriteStream
  private request: ClientRequest | null = null
  private readonly running: Promise<void>

  constructor(url: string, file: string, headers: Record<string, string>, startSec = 0) {
    this.url = url
    this.file = file
    this.headers = headers
    this.startSec = startSec
    this.out = createWriteStream(file)
    this.running = this.run().catch(error => {
      if (this.stopped) return
      this.error = String(error)
      this.state = 'failed'
      say('failed', { url, error: this.error })
    })
  }

  get positionSec(): number {
    const since = this.state === 'playing' && !this.paused ? (Date.now() - this.at) / 1000 : 0
    return this.durationSec === null ? this.startSec + since : Math.min(this.durationSec, this.startSec + since)
  }

  get ended(): boolean {
    return this.durationSec !== null && this.positionSec >= this.durationSec
  }

  pause(paused: boolean): void {
    this.seek(this.positionSec)
    this.paused = paused
  }

  seek(positionSec: number): void {
    this.startSec = positionSec
    this.at = Date.now()
  }

  private keep(chunk: Buffer): void {
    this.bytes += chunk.length
    this.hash.update(chunk)
    this.out.write(chunk)
    if (this.state === 'loading') {
      this.state = 'playing'
      this.at = Date.now()
      say('playing', { url: this.url, how: this.how })
    }
  }

  private async run(): Promise<void> {
    const res = await answerOf(this.url, { ...this.headers, Range: 'bytes=0-' }, r => (this.request = r))
    this.status = res.statusCode ?? 0
    this.answerHeaders = res.headers
    say('answer', { url: this.url, status: this.status, headers: res.headers })
    if (this.status !== 200 && this.status !== 206) throw new Error(`status ${this.status}`)
    if (/mpegurl/i.test(String(res.headers['content-type']))) {
      res.resume()
      this.how = 'hls'
      return this.hls(this.url)
    }
    for await (const chunk of res) this.keep(chunk as Buffer)
    this.whole = true
    await new Promise<void>(resolve => this.out.end(resolve))
    const { format } = await probe(this.file)
    if (format?.duration) this.durationSec = Number(format.duration)
    // An endless answer that ended has no middle to ask for.
    if (res.headers['content-length'] && !this.stopped) await this.askForMiddle()
  }

  private async hls(url: string): Promise<void> {
    let playlist = url
    let next = -1
    let map = ''
    while (!this.stopped) {
      const { res, body } = await bytesOf(playlist, this.headers)
      if (res.statusCode !== 200) throw new Error(`playlist: status ${res.statusCode}`)
      const lines = body.toString().split(/\r?\n/).filter(Boolean)
      if (lines[0] !== '#EXTM3U') throw new Error('playlist: no #EXTM3U')
      const variant = lines.findIndex(l => l.startsWith('#EXT-X-STREAM-INF'))
      if (variant >= 0) {
        playlist = new URL(lines[variant + 1]!, playlist).href
        continue
      }
      const uris = lines.filter(l => !l.startsWith('#'))
      const first = Number(lines.find(l => l.startsWith('#EXT-X-MEDIA-SEQUENCE:'))?.split(':')[1] ?? 0)
      if (next < 0 && uris.length) next = first + Math.max(0, uris.length - 3)
      if (next >= 0 && next < first) {
        this.missed += first - next
        next = first
      }
      const init = /#EXT-X-MAP:URI="([^"]+)"/.exec(body.toString())?.[1]
      if (init && init !== map && uris.length) {
        map = init
        this.keep((await bytesOf(new URL(init, playlist).href, this.headers)).body)
      }
      for (; next >= 0 && next < first + uris.length && !this.stopped; next++) {
        const segment = await bytesOf(new URL(uris[next - first]!, playlist).href, this.headers)
        if (segment.res.statusCode === 200) {
          this.segments++
          this.keep(segment.body)
        } else this.missed++
      }
      if (lines.includes('#EXT-X-ENDLIST')) {
        this.whole = true
        return
      }
      await new Promise(r => setTimeout(r, 500))
    }
  }

  /** Hangs up. */
  stop(): void {
    this.stopped = true
    if (!this.whole) this.request?.destroy()
  }

  /** Asks for 1000 bytes from the middle, while the file is still published. */
  private async askForMiddle(): Promise<void> {
    if (this.bytes < 4000) return
    const from = this.bytes >> 1
    const { res, body } = await bytesOf(this.url, { ...this.headers, Range: `bytes=${from}-${from + 999}` })
    const same = body.equals((await readFile(this.file)).subarray(from, from + 1000))
    this.range = { status: res.statusCode ?? 0, contentRange: (res.headers['content-range'] as string) ?? null, bytes: body.length, from, same }
  }

  async report(): Promise<Played> {
    this.stop()
    await this.running
    if (!this.out.writableEnded) await new Promise<void>(resolve => this.out.end(resolve))
    return {
      url: this.url, file: this.file, how: this.how, status: this.status, headers: this.answerHeaders, bytes: this.bytes, whole: this.whole,
      sha256: this.hash.digest('hex'), segments: this.segments, missed: this.missed, range: this.range,
      inspection: this.bytes ? await inspect(this.file) : null, ...(this.error ? { error: this.error } : {}),
    }
  }
}

/** Every load of a peer, newest last. */
export class Player {
  readonly plays: Play[] = []
  private readonly out: string
  private readonly headers: Record<string, string>

  constructor(out: string, headers: Record<string, string> = {}) {
    this.out = out
    this.headers = headers
  }

  get current(): Play | undefined {
    return this.plays.at(-1)
  }

  load(url: string, startSec = 0): Play {
    this.current?.stop()
    const play = new Play(url, join(this.out, `play-${this.plays.length + 1}.bin`), this.headers, startSec)
    this.plays.push(play)
    return play
  }

  async report(): Promise<Played[]> {
    const all: Played[] = []
    for (const play of this.plays) all.push(await play.report())
    return all
  }
}
