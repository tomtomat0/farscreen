/** Fan-out of one endless stream to HTTP clients, each starting at a key frame. */
import type { IncomingMessage, ServerResponse } from 'node:http'
import { dlnaContentFeatures } from '../core/dlna-features.ts'
import type { Packet } from './packets.ts'

const MAX_GOP_BYTES = 32 * 1024 * 1024
const MIN_BACKLOG = 4 * 1024 * 1024

interface Client {
  res: ServerResponse
  address: string
  /** Header and first group of pictures were sent. */
  started: boolean
}

export interface BroadcastEvents {
  clients(count: number): void
  /** Someone requested the stream (GET or HEAD), whether or not it is served. */
  fetch?(address: string): void
  /**
   * A receiver lost the stream for a reason on our side and has to load it again.
   * `address` null = all of them (the stream's format changed).
   */
  reload(address: string | null): void
}

export function peerAddress(req: IncomingMessage): string {
  return (req.socket.remoteAddress ?? '').replace(/^::ffff:/, '')
}

/** Headers shared by every answer about live content. */
export function commonHeaders(req: IncomingMessage): Record<string, string> {
  const headers: Record<string, string> = {
    'Cache-Control': 'no-cache, no-store',
    'Access-Control-Allow-Origin': '*',
    'Access-Control-Expose-Headers': 'Content-Length, Content-Range',
  }
  if (req.headers['transfermode.dlna.org'] || req.headers['getcontentfeatures.dlna.org']) {
    headers['transferMode.dlna.org'] = 'Streaming'
    // Live: not seekable (OP=00), converted content, streaming transfer, moving start.
    headers['contentFeatures.dlna.org'] = dlnaContentFeatures({ seekable: false, live: true })
  }
  return headers
}

/** Answers OPTIONS and refuses other methods than GET/HEAD. True when the request is done. */
export function handleMethod(req: IncomingMessage, res: ServerResponse): boolean {
  if (req.method === 'GET' || req.method === 'HEAD') return false
  if (req.method === 'OPTIONS') {
    res.writeHead(204, {
      'Access-Control-Allow-Origin': '*',
      'Access-Control-Allow-Methods': 'GET, HEAD, OPTIONS',
      'Access-Control-Allow-Headers': 'Content-Type, Range, Accept-Encoding',
      'Access-Control-Max-Age': '600',
    })
  } else res.writeHead(405, { Allow: 'GET, HEAD, OPTIONS' })
  res.end()
  return true
}

export class Broadcaster {
  private clients = new Set<Client>()
  private header: Buffer | null = null
  private gop: Buffer[] = []
  private gopBytes = 0
  private haveStart = false
  private closed = false
  private backlogLimit = MIN_BACKLOG
  private readonly mime: () => string
  private readonly events: BroadcastEvents

  constructor(mime: () => string, events: BroadcastEvents) {
    this.mime = mime
    this.events = events
  }

  get count(): number {
    return this.clients.size
  }

  /** Receivers that fall this far behind are disconnected: about six seconds of video. */
  setBitrate(kbps: number): void {
    this.backlogLimit = Math.max(MIN_BACKLOG, Math.round((kbps * 1000 * 6) / 8))
  }

  setHeader(header: Buffer | null, compatible: boolean): void {
    this.header = header
    this.gop = []
    this.gopBytes = 0
    this.haveStart = false
    if (compatible) return
    let dropped = false
    for (const client of [...this.clients]) {
      if (!client.started) continue // still waiting for its first byte of video: it gets the new stream
      dropped = true
      this.drop(client, false)
    }
    if (dropped) this.events.reload(null)
  }

  push(packet: Packet): void {
    if (this.closed) return
    if (packet.start) {
      this.gop = []
      this.gopBytes = 0
      this.haveStart = true
    }
    if (this.haveStart) {
      this.gop.push(packet.data)
      this.gopBytes += packet.data.length
      if (this.gopBytes > MAX_GOP_BYTES) {
        this.gop = []
        this.gopBytes = 0
        this.haveStart = false // new receivers wait for the next key frame
      }
    }
    for (const client of [...this.clients]) {
      if (!client.started) {
        if (packet.start) this.begin(client)
        continue
      }
      if (client.res.writableLength > this.backlogLimit + this.gopBytes) {
        // The receiver stopped reading. Queueing more would only add delay and memory.
        this.drop(client, true)
        this.events.reload(client.address)
        continue
      }
      client.res.write(packet.data)
    }
  }

  private begin(client: Client): void {
    client.started = true
    client.res.cork()
    if (this.header) client.res.write(this.header)
    for (const part of this.gop) client.res.write(part)
    client.res.uncork()
  }

  handle(req: IncomingMessage, res: ServerResponse): void {
    if (handleMethod(req, res)) return
    this.events.fetch?.(peerAddress(req))
    const range = /^bytes=(\d+)-/.exec(String(req.headers.range ?? ''))
    if (range && Number(range[1]) > 0) {
      // Resuming in the middle is impossible; a fresh stream would be misread as the missing part.
      res.writeHead(416, { ...commonHeaders(req), 'Content-Range': 'bytes */*', Connection: 'close' })
      res.end()
      return
    }
    if (this.closed) {
      res.writeHead(404, commonHeaders(req)).end()
      return
    }
    // The end of the body is the end of the connection; some TVs cannot read chunked encoding.
    res.sendDate = true
    res.setHeader('Connection', 'close')
    res.removeHeader('Transfer-Encoding')
    res.writeHead(200, { 'Content-Type': this.mime(), ...commonHeaders(req), 'Accept-Ranges': 'none' })
    if (req.method === 'HEAD') {
      res.end()
      return
    }
    req.socket.setNoDelay(true)
    req.socket.setTimeout(0)
    res.flushHeaders()
    const client: Client = { res, address: peerAddress(req), started: false }
    this.clients.add(client)
    const gone = (): void => {
      if (this.clients.delete(client)) this.events.clients(this.clients.size)
    }
    res.on('close', gone)
    res.on('error', gone)
    this.events.clients(this.clients.size)
    if (this.haveStart) this.begin(client)
  }

  private drop(client: Client, hard: boolean): void {
    if (!this.clients.delete(client)) return
    if (hard) client.res.destroy()
    else {
      client.res.end()
      // A receiver that never reads its last bytes must not keep the socket open.
      setTimeout(() => client.res.destroy(), 5000).unref()
    }
    this.events.clients(this.clients.size)
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    for (const client of [...this.clients]) this.drop(client, false)
    this.gop = []
    this.header = null
  }
}
