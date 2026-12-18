/**
 * Serves one byte source (file or buffer) with conditional requests, ranges and HEAD, and keeps
 * the table of published resources behind unguessable tokens.
 */
import { createReadStream } from 'node:fs'
import { stat } from 'node:fs/promises'
import type { IncomingMessage, ServerResponse } from 'node:http'
import { basename } from 'node:path'
import { Readable } from 'node:stream'
import { randomId } from '../core/ids.ts'
import type { PublishFileOptions } from '../core/types.ts'
import { FarscreenError } from '../../shared/model.ts'
import { ifRangeMatches, noneMatchHits, parseRange, safeUrlName } from './range.ts'
import type { ByteRange } from './range.ts'

export interface Body {
  size: number
  mtimeMs: number
  mime: string
  etag: string
  open(range: ByteRange): Readable
}

export const CORS_HEADERS: Record<string, string> = {
  'Access-Control-Allow-Origin': '*',
  'Access-Control-Allow-Methods': 'GET, HEAD, OPTIONS',
  'Access-Control-Allow-Headers': 'Range, Content-Type, If-Range, If-None-Match, Accept-Encoding',
  'Access-Control-Expose-Headers': 'Content-Length, Content-Range, Accept-Ranges, Content-Type, ETag',
  'Access-Control-Max-Age': '600',
}

/**
 * Published files share the origin of our pages (and the phone's stored key). A file that a
 * browser renders as a document, such as an SVG opened in its own tab, must not run scripts there.
 * Ignored for pictures, video and subtitles used inside a page and by TVs.
 */
export const PUBLISHED_HEADERS: Record<string, string> = {
  // Only 'sandbox': stricter fetch rules would stop some browsers from showing a file opened directly.
  'Content-Security-Policy': 'sandbox',
}

export function sendText(res: ServerResponse, status: number, text: string, headers: Record<string, string> = {}): void {
  if (res.headersSent || res.destroyed) {
    res.destroy()
    return
  }
  const data = Buffer.from(text + '\n')
  res.writeHead(status, {
    'Content-Type': 'text/plain; charset=utf-8',
    'Content-Length': String(data.length),
    'Cache-Control': 'no-store',
    'X-Content-Type-Options': 'nosniff',
    ...headers,
  })
  res.end(res.req.method === 'HEAD' ? undefined : data)
}

/** Answers GET/HEAD (with Range) and rejects other methods. Resolves when the response is over. */
export async function serveBody(
  req: IncomingMessage,
  res: ServerResponse,
  body: Body,
  headers: Record<string, string> = {},
): Promise<void> {
  if (req.method !== 'GET' && req.method !== 'HEAD') {
    sendText(res, 405, 'Method not allowed', { Allow: 'GET, HEAD, OPTIONS' })
    return
  }
  const base: Record<string, string> = {
    'Content-Type': body.mime,
    'Accept-Ranges': 'bytes',
    ETag: body.etag,
    'Last-Modified': new Date(body.mtimeMs).toUTCString(),
    'Cache-Control': 'no-cache',
    ...headers,
  }
  if (noneMatchHits(req.headers['if-none-match'], body.etag)) {
    const { 'Content-Type': _type, ...rest } = base
    res.writeHead(304, rest)
    res.end()
    return
  }
  // Ranges are defined for GET only; HEAD always describes the whole file.
  const ifRange = req.headers['if-range']
  const range =
    req.method === 'GET' && ifRangeMatches(typeof ifRange === 'string' ? ifRange : undefined, body.etag, body.mtimeMs)
      ? parseRange(req.headers.range, body.size)
      : null
  if (range === 'unsatisfiable') {
    sendText(res, 416, 'Range not satisfiable', {
      ...headers,
      'Accept-Ranges': 'bytes',
      'Content-Range': `bytes */${body.size}`,
    })
    return
  }
  const slice = range ?? { start: 0, end: body.size - 1 }
  base['Content-Length'] = String(slice.end - slice.start + 1)
  if (range) base['Content-Range'] = `bytes ${range.start}-${range.end}/${body.size}`
  res.writeHead(range ? 206 : 200, base)
  if (req.method === 'HEAD' || body.size === 0) {
    res.end()
    return
  }
  await pipeBody(body.open(slice), res)
}

/** Pipes with backpressure; whichever side ends first takes the other one down. */
function pipeBody(source: Readable, res: ServerResponse): Promise<void> {
  return new Promise(resolve => {
    const finish = (): void => {
      source.destroy()
      resolve()
    }
    source.on('error', () => {
      // The status line is already out: cutting the connection is the only honest signal left.
      res.destroy()
      finish()
    })
    res.on('error', finish)
    res.on('close', finish)
    if (res.destroyed) return finish()
    source.pipe(res)
  })
}

/** Opens a regular file; null when it does not exist (any more) or is not a file. */
export async function fileBody(path: string, mime: string, salt = ''): Promise<Body | null> {
  const info = await stat(path).catch(() => null)
  if (!info || !info.isFile()) return null
  return {
    size: info.size,
    mtimeMs: info.mtimeMs,
    mime,
    etag: `"${info.size.toString(36)}-${Math.floor(info.mtimeMs).toString(36)}${salt ? `-${salt}` : ''}"`,
    open: range => createReadStream(path, { start: range.start, end: range.end, highWaterMark: 256 * 1024 }),
  }
}

function bufferBody(data: Buffer, mime: string): Body {
  return {
    size: data.length,
    mtimeMs: Date.now(),
    mime,
    etag: `"${randomId(9)}"`,
    open: range => Readable.from([data.subarray(range.start, range.end + 1)], { objectMode: false }),
  }
}

interface Published {
  headers: Record<string, string>
  body(): Promise<Body | null>
  active: Set<ServerResponse>
}

/** Published files and documents, looked up by the token in the URL only. */
export class PublishedFiles {
  private readonly items = new Map<string, Published>()

  addFile(filePath: string, options: PublishFileOptions): { token: string; path: string } {
    const name = safeUrlName(options.name ?? basename(filePath))
    return this.add(name, options, () => fileBody(filePath, options.mime))
  }

  addBuffer(data: Buffer | string, options: PublishFileOptions & { name: string }): { token: string; path: string } {
    const buffer = typeof data === 'string' ? Buffer.from(data, 'utf8') : Buffer.from(data)
    let mime = options.mime
    if (mime.startsWith('text/') && !/charset=/i.test(mime)) mime += '; charset=utf-8'
    const body = bufferBody(buffer, mime)
    return this.add(safeUrlName(options.name), options, async () => body)
  }

  private add(name: string, options: PublishFileOptions, body: Published['body']): { token: string; path: string } {
    const headers = options.headers ?? {}
    for (const value of [options.mime, ...Object.keys(headers), ...Object.values(headers)]) {
      if (/[\r\n\0]/.test(value)) throw new FarscreenError('internal', 'A published file has an invalid header.')
    }
    const token = randomId(18)
    this.items.set(token, { headers: { ...headers }, body, active: new Set() })
    return { token, path: options.mime.startsWith('text/vtt') ? `/sub/${token}.vtt` : `/media/${token}/${name}` }
  }

  /** Forgets the resource and cuts transfers that are still running. */
  remove(token: string): void {
    const item = this.items.get(token)
    if (!item) return
    this.items.delete(token)
    for (const res of item.active) res.destroy()
  }

  async handle(req: IncomingMessage, res: ServerResponse, url: URL): Promise<void> {
    // The file name after the token is decoration: some players re-encode it.
    const m = /^\/(?:media\/([A-Za-z0-9_-]{20,40})(?:\/[^/]*)?|sub\/([A-Za-z0-9_-]{20,40})\.vtt)$/.exec(url.pathname)
    const item = m ? this.items.get((m[1] ?? m[2])!) : undefined
    if (!item) return sendText(res, 404, 'Not found')
    if (req.method === 'OPTIONS') {
      res.writeHead(204, { Allow: 'GET, HEAD, OPTIONS' })
      res.end()
      return
    }
    item.active.add(res)
    res.on('close', () => item.active.delete(res))
    const body = await item.body()
    if (res.destroyed) return
    if (!body) return sendText(res, 404, 'The file is no longer available')
    await serveBody(req, res, body, { ...item.headers, ...PUBLISHED_HEADERS })
  }
}
