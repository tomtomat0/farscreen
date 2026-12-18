/**
 * Converting a file with ffmpeg while a receiver downloads it: argument building, and an HTTP
 * route that runs one ffmpeg per request and pipes its stdout into the response.
 */
import type { IncomingMessage, ServerResponse } from 'node:http'
import type { Disposable, Logger, MediaConvertTarget } from '../core/types.ts'
import type { ProbeInfo } from './formats.ts'
import type { H264Encoder, Spawner, ToolProcess } from './tools.ts'
import { encoderArgs, kill } from './tools.ts'

export interface ConvertPlan {
  /** null = copy the video stream (or there is none). */
  encodeVideo: boolean
  hasVideo: boolean
  /** Height cap when re-encoding (0 = none). */
  maxHeight: number
  audio: 'copy' | 'encode' | 'none'
  audioChannels: number
  target: MediaConvertTarget
  mime: string
}

const SURROUND_CODECS = new Set(['ac3', 'eac3'])

/** Decides what has to be re-encoded to meet `target`. */
export function planConversion(info: ProbeInfo, target: MediaConvertTarget, surroundPassthrough: boolean): ConvertPlan {
  // Containers without a built-in reader (and no ffprobe) have unknown streams: assume the usual ones.
  const unknown = !info.video && info.audio.length === 0
  const hasVideo = target.videoCodec !== null && (!!info.video || (unknown && info.kind === 'video'))
  const v = info.video
  const tooTall = !!v?.height && target.maxHeight > 0 && v.height > target.maxHeight
  const encodeVideo = hasVideo && (v?.codec !== target.videoCodec || !!v?.highBitDepth || tooTall)
  const a = info.audio[0]
  const sourceChannels = a?.channels ?? 2
  const keepSurround = surroundPassthrough && SURROUND_CODECS.has(target.audioCodec) && target.maxAudioChannels >= 6 && sourceChannels > 2
  const audioChannels = keepSurround ? Math.min(6, sourceChannels) : Math.min(2, sourceChannels, target.maxAudioChannels || 2)
  let audio: ConvertPlan['audio'] = unknown ? 'encode' : 'none'
  if (a) {
    const sameCodec = a.codec === target.audioCodec
    const fits = sourceChannels <= target.maxAudioChannels && (sourceChannels <= 2 || keepSurround)
    audio = sameCodec && fits ? 'copy' : 'encode'
  }
  const mime =
    target.container === 'mp3' ? 'audio/mpeg' : target.container === 'mpegts' ? 'video/mp2t' : hasVideo ? 'video/mp4' : 'audio/mp4'
  return { encodeVideo, hasVideo, maxHeight: target.maxHeight, audio, audioChannels: Math.max(1, audioChannels), target, mime }
}

function audioArgs(plan: ConvertPlan): string[] {
  if (plan.audio === 'none') return ['-an']
  if (plan.audio === 'copy') return ['-c:a', 'copy']
  const ch = String(plan.audioChannels)
  switch (plan.target.audioCodec) {
    case 'mp3':
      return ['-c:a', 'libmp3lame', '-b:a', '256k', '-ac', String(Math.min(2, plan.audioChannels)), '-ar', '44100']
    case 'ac3':
      return ['-c:a', 'ac3', '-b:a', plan.audioChannels > 2 ? '640k' : '192k', '-ac', ch, '-ar', '48000']
    case 'eac3':
      return ['-c:a', 'eac3', '-b:a', plan.audioChannels > 2 ? '640k' : '192k', '-ac', ch, '-ar', '48000']
    default:
      return ['-c:a', 'aac', '-b:a', plan.audioChannels > 2 ? '384k' : '192k', '-ac', ch, '-ar', '48000']
  }
}

/**
 * Full ffmpeg argument list. `-ss` goes before `-i` (fast seek; output timestamps restart at 0).
 * A copied stream starts at the demuxer's seek point (the keyframe at or before `-ss`), an encoded
 * one exactly at `-ss`; left alone, one of them would begin seconds after the other.
 * `output` replaces the container options and the `pipe:1` target (HLS written to files).
 */
export function ffmpegArgs(
  path: string, info: ProbeInfo, plan: ConvertPlan, startSec: number, encoder: H264Encoder | null, output?: string[],
): string[] {
  const args = ['-hide_banner', '-loglevel', 'error', '-nostdin']
  const seeking = startSec > 0.5
  const copyVideo = plan.hasVideo && !plan.encodeVideo
  if (seeking) {
    // Copied video can only start at that keyframe: encoded audio starts there too (no silent lead-in).
    if (copyVideo) args.push('-noaccurate_seek')
    args.push('-ss', startSec.toFixed(3))
  }
  args.push('-i', path)
  if (plan.hasVideo) args.push('-map', info.video?.index !== undefined ? `0:${info.video.index}` : '0:v:0')
  if (plan.audio !== 'none') {
    const a = info.audio[0]
    args.push('-map', a?.index !== undefined ? `0:${a.index}` : '0:a:0?')
  }
  args.push('-sn', '-dn', '-map_metadata', '-1', '-map_chapters', '-1')
  if (!plan.hasVideo) args.push('-vn')
  else if (!plan.encodeVideo) args.push('-c:v', 'copy')
  else {
    if (plan.maxHeight > 0 && (info.video?.height ?? 0) > plan.maxHeight) args.push('-vf', `scale=-2:'min(${plan.maxHeight},ih)'`)
    args.push(...encoderArgs(encoder ?? 'libx264', info.video?.fps ?? 30))
  }
  args.push(...audioArgs(plan))
  // Encoded (or no) video starts exactly at -ss: drop the copied audio packets before it.
  if (seeking && !copyVideo && plan.audio === 'copy') args.push('-copypriorss', '0')
  if (output) {
    args.push(...output)
    return args
  }
  switch (plan.target.container) {
    case 'mp4': {
      // The MP4 muxer needs the first AC-3/E-AC-3 packet before it can write the (empty) moov.
      const surround = plan.audio !== 'none' && (plan.target.audioCodec === 'ac3' || plan.target.audioCodec === 'eac3')
      args.push('-movflags', `+frag_keyframe+empty_moov+${surround ? 'delay_moov+' : ''}default_base_moof`, '-f', 'mp4', 'pipe:1')
      break
    }
    case 'mpegts':
      args.push('-f', 'mpegts', 'pipe:1')
      break
    case 'mp3':
      args.push('-f', 'mp3', 'pipe:1')
      break
  }
  return args
}

// ---- the HTTP side ------------------------------------------------------------------------------

export interface ConvertedStreamOptions {
  log: Logger
  spawner: Spawner
  ffmpeg: string
  /** Arguments for one attempt with the given encoder (null when nothing is re-encoded). */
  args(encoder: H264Encoder | null): string[]
  /** Encoders to try in order; [null] when no video is encoded. */
  encoders(): Array<H264Encoder | null>
  /** An encoder failed before producing any output: do not use it again. */
  encoderFailed(encoder: H264Encoder): void
  mime: string
  headers: Record<string, string>
  firstByteTimeoutMs: number
  route(prefix: string, handler: (req: IncomingMessage, res: ServerResponse) => void | Promise<void>): Disposable
  prefix: string
}

const MAX_PROCESSES_PER_STREAM = 1
const STDERR_TAIL = 4096

interface Running {
  child: ToolProcess
  res: ServerResponse
}

/** One converted rendition, served at `prefix` while it is not disposed. */
export class ConvertedStream {
  readonly path: string
  private readonly opts: ConvertedStreamOptions
  private readonly running = new Set<Running>()
  private readonly routeHandle: Disposable
  private disposed = false

  constructor(opts: ConvertedStreamOptions) {
    this.opts = opts
    this.path = opts.prefix
    this.routeHandle = opts.route(opts.prefix, (req, res) => this.handle(req, res))
  }

  /** ffmpeg processes alive right now. */
  get processes(): number {
    return this.running.size
  }

  private baseHeaders(): Record<string, string> {
    return {
      'Content-Type': this.opts.mime,
      'Accept-Ranges': 'none',
      'Cache-Control': 'no-store',
      'Access-Control-Allow-Origin': '*',
      ...this.opts.headers,
    }
  }

  private handle(req: IncomingMessage, res: ServerResponse): void {
    res.on('error', () => undefined)
    if (this.disposed) return void endWith(res, 404, 'Not found')
    if (req.method === 'OPTIONS') {
      res.writeHead(204, { Allow: 'GET, HEAD, OPTIONS', 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': 'Range' })
      res.end()
      return
    }
    if (req.method === 'HEAD') {
      res.writeHead(200, this.baseHeaders())
      res.end()
      return
    }
    if (req.method !== 'GET') return void endWith(res, 405, 'Method not allowed')
    const range = /^bytes=(\d+)-/.exec(String(req.headers.range ?? ''))
    if (range && Number(range[1]) > 0) {
      // A loader resuming in the middle would take a fresh conversion for the missing part (and
      // Chromium drops that many bytes of it). Refuse, and leave the running conversion alone.
      res.writeHead(416, {
        'Content-Range': 'bytes */*', 'Cache-Control': 'no-store', 'Access-Control-Allow-Origin': '*', Connection: 'close',
      })
      res.end()
      return
    }
    // TVs open the URL more than once; the newest request is the one that plays.
    while (this.running.size >= MAX_PROCESSES_PER_STREAM) {
      const oldest = this.running.values().next().value as Running
      this.running.delete(oldest)
      kill(oldest.child)
      oldest.res.destroy()
    }
    this.attempt(res, this.opts.encoders(), 0)
  }

  private attempt(res: ServerResponse, encoders: Array<H264Encoder | null>, i: number): void {
    if (this.disposed || res.destroyed) return
    const encoder = encoders[i] ?? null
    const args = this.opts.args(encoder)
    let child: ToolProcess
    try {
      child = this.opts.spawner(this.opts.ffmpeg, args)
    } catch (err) {
      this.opts.log.warn(`ffmpeg could not start: ${(err as Error).message}`)
      return void endWith(res, 500, 'Conversion failed')
    }
    const entry: Running = { child, res }
    this.running.add(entry)
    let sent = 0
    let stderr = ''
    let done = false
    const firstByte = setTimeout(() => {
      if (sent > 0) return
      this.opts.log.warn('ffmpeg produced nothing in time; stopping it')
      finish()
      endWith(res, 504, 'Conversion timed out')
    }, this.opts.firstByteTimeoutMs)
    const finish = (): void => {
      if (done) return
      done = true
      clearTimeout(firstByte)
      this.running.delete(entry)
      kill(child)
    }
    child.stderr.on('data', (c: Buffer) => {
      stderr = (stderr + c.toString('utf8')).slice(-STDERR_TAIL)
    })
    child.stderr.on('error', () => undefined)
    child.stdout.on('error', () => undefined)
    child.stdout.once('data', (first: Buffer) => {
      if (done || res.destroyed) return
      sent += first.length
      if (!res.headersSent) res.writeHead(200, this.baseHeaders())
      res.write(first)
      child.stdout.on('data', (c: Buffer) => (sent += c.length))
      child.stdout.pipe(res)
    })
    child.on('error', err => {
      if (done) return
      finish()
      this.opts.log.warn(`ffmpeg could not run: ${err.message}`)
      if (sent === 0) endWith(res, 500, 'Conversion failed')
      else res.destroy()
    })
    child.on('close', code => {
      if (done) return
      finish()
      if (res.destroyed || this.disposed) return
      if (code === 0) {
        if (sent === 0) endWith(res, 500, 'Conversion produced nothing')
        return
      }
      const detail = stderr.trim().split('\n').slice(-3).join(' | ')
      if (sent === 0 && encoder && encoder !== 'libx264' && i + 1 < encoders.length) {
        this.opts.log.warn(`encoder ${encoder} failed (${detail}); trying ${encoders[i + 1]}`)
        this.opts.encoderFailed(encoder)
        this.attempt(res, encoders, i + 1)
        return
      }
      this.opts.log.warn(`ffmpeg stopped with code ${code}: ${detail}`)
      if (sent === 0) endWith(res, 500, 'Conversion failed')
      else res.destroy()
    })
    res.on('close', () => {
      if (!done) finish()
    })
  }

  /** Stops every conversion and removes the route. Idempotent. */
  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.routeHandle.dispose()
    for (const r of [...this.running]) {
      kill(r.child)
      r.res.destroy()
    }
    this.running.clear()
  }
}

function endWith(res: ServerResponse, status: number, text: string): void {
  if (res.destroyed) return
  if (res.headersSent) {
    res.destroy()
    return
  }
  const body = Buffer.from(text + '\n')
  res.writeHead(status, { 'Content-Type': 'text/plain; charset=utf-8', 'Content-Length': String(body.length), 'Cache-Control': 'no-store' })
  res.end(res.req?.method === 'HEAD' ? undefined : body)
}
