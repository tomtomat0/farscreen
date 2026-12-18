/** Built-in HTTP server: route table, published files, the pages for other devices, /api/info. */
import { createServer } from 'node:http'
import type { IncomingMessage, Server, ServerResponse } from 'node:http'
import { join } from 'node:path'
import type {
  Disposable, HttpHandler, HttpService, Logger, NetworkInfo, PublishFileOptions, PublishedResource,
} from '../core/types.ts'
import type { BaseDeps, CreateHttpServer } from '../core/wiring.ts'
import { APP_NAME, FarscreenError } from '../../shared/model.ts'
import { CORS_HEADERS, PublishedFiles, fileBody, sendText, serveBody } from './files.ts'
import { SocketHub } from './hub.ts'
import type { HubLimits } from './hub.ts'
import { isLoopbackAddress, isTrustedHost, normalizeAddress } from './origin.ts'

export const FIRST_PORT = 4747
const PORT_ATTEMPTS = 20
const MAX_URL_LENGTH = 4096

export interface HttpLimits {
  /** Open TCP connections in total (WebSockets included). */
  maxConnections: number
  /** Open TCP connections of one address, so that one device cannot take them all. */
  maxPerAddress: number
  /** This computer's own programs (the player in the engine, the panel) are not limited per address. */
  exemptLoopback: boolean
  /** How often Node looks for requests that are too slow; the header and request timeouts act no sooner. */
  checkIntervalMs: number
}

export const DEFAULT_HTTP_LIMITS: HttpLimits = { maxConnections: 400, maxPerAddress: 64, exemptLoopback: true, checkIntervalMs: 2000 }

/** The only files that are ever served from dist/. */
const PAGES: Record<string, { file: string[]; mime: string; page?: boolean }> = {
  '/': { file: ['web', 'receiver.html'], mime: 'text/html; charset=utf-8', page: true },
  '/receiver.js': { file: ['web', 'receiver.js'], mime: 'text/javascript; charset=utf-8' },
  '/receiver.css': { file: ['web', 'receiver.css'], mime: 'text/css; charset=utf-8' },
  '/remote': { file: ['web', 'remote.html'], mime: 'text/html; charset=utf-8', page: true },
  '/remote.js': { file: ['web', 'remote.js'], mime: 'text/javascript; charset=utf-8' },
  '/remote.css': { file: ['web', 'remote.css'], mime: 'text/css; charset=utf-8' },
  '/favicon.png': { file: ['assets', 'favicon.png'], mime: 'image/png' },
  '/favicon.ico': { file: ['assets', 'favicon.png'], mime: 'image/png' },
}

const PAGE_HEADERS: Record<string, string> = {
  'X-Content-Type-Options': 'nosniff',
  'Referrer-Policy': 'no-referrer',
  'X-Frame-Options': 'DENY',
  'Content-Security-Policy': [
    "default-src 'self'",
    "style-src 'self' 'unsafe-inline'",
    'img-src * data: blob:',
    'media-src * data: blob: mediastream:',
    "connect-src 'self' ws:",
    "object-src 'none'",
    "base-uri 'none'",
    "form-action 'none'",
    "frame-ancestors 'none'",
  ].join('; '),
}

export type ServerDeps = Pick<BaseDeps, 'app' | 'log' | 'store' | 'state' | 'notices'> & { net: NetworkInfo }

export class LanHttpServer implements HttpService {
  private readonly deps: ServerDeps
  private readonly log: Logger
  private readonly hub: SocketHub
  private readonly files = new PublishedFiles()
  private readonly limits: HttpLimits
  private routes: Array<{ prefix: string; handler: HttpHandler }> = []
  private server: Server | null = null
  private boundPort = 0
  private starting: Promise<void> | null = null
  /** Bumped by stop() so that a start() in progress notices it lost the race. */
  private generation = 0
  private startingGeneration = 0

  constructor(deps: ServerDeps, hub: SocketHub, limits: Partial<HttpLimits> = {}) {
    this.deps = deps
    this.log = deps.log.child('http')
    this.hub = hub
    this.limits = { ...DEFAULT_HTTP_LIMITS, ...limits }
  }

  get port(): number {
    return this.boundPort
  }

  start(): Promise<void> {
    if (this.server) return Promise.resolve()
    if (this.starting && this.startingGeneration !== this.generation) {
      // stop() cancelled the pending start; begin again once that one has unwound.
      return this.starting.then(() => this.start(), () => this.start())
    }
    this.startingGeneration = this.generation
    this.starting ??= this.listen().finally(() => {
      this.starting = null
    })
    return this.starting
  }

  async stop(): Promise<void> {
    this.generation++
    await this.starting?.catch(() => undefined)
    const server = this.server
    this.server = null
    this.boundPort = 0
    this.hub.stop()
    if (!server) return
    await closeServer(server)
    this.deps.state.invalidate()
  }

  private async listen(): Promise<void> {
    const generation = this.generation
    const wanted = this.deps.store.settings.serverPort
    const automatic = Array.from({ length: PORT_ATTEMPTS }, (_, i) => FIRST_PORT + i)
    const fixed = Number.isInteger(wanted) && wanted > 0 && wanted < 65536
    const candidates = fixed ? [wanted, ...automatic, 0] : [...automatic, 0]
    let lastError: unknown
    for (const port of candidates) {
      const server = this.build()
      try {
        await bind(server, port)
      } catch (err) {
        // Taken, or inside a range Windows reserves (EACCES): try the next one.
        lastError = err
        if (generation === this.generation) continue
      }
      if (generation !== this.generation) {
        await closeServer(server)
        throw new FarscreenError('cancelled', 'The server was stopped.')
      }
      const address = server.address()
      this.server = server
      this.boundPort = typeof address === 'object' && address ? address.port : port
      this.hub.start()
      this.log.info(`listening on port ${this.boundPort}`)
      if (fixed && this.boundPort !== wanted) {
        const text = `Port ${wanted} is in use by another program, so Farscreen uses port ${this.boundPort} for now.`
        this.deps.notices.add('warning', text)
      }
      this.deps.state.invalidate()
      return
    }
    throw new FarscreenError('internal', 'Farscreen could not open a network port for other devices.', { cause: lastError })
  }

  private build(): Server {
    const limits = {
      maxHeaderSize: 16 * 1024,
      headersTimeout: 15_000,
      requestTimeout: 60_000,
      keepAliveTimeout: 15_000,
      connectionsCheckingInterval: this.limits.checkIntervalMs,
    }
    const server = createServer(limits, (req, res) => void this.dispatch(req, res))
    server.maxConnections = this.limits.maxConnections
    const perAddress = new Map<string, number>()
    server.on('connection', socket => {
      const address = normalizeAddress(socket.remoteAddress)
      if (this.limits.exemptLoopback && isLoopbackAddress(address)) return
      const count = perAddress.get(address) ?? 0
      if (count >= this.limits.maxPerAddress) {
        this.log.warn(`refused a connection from ${address}: too many connections`)
        socket.destroy()
        return
      }
      perAddress.set(address, count + 1)
      socket.once('close', () => {
        const left = (perAddress.get(address) ?? 1) - 1
        if (left > 0) perAddress.set(address, left)
        else perAddress.delete(address)
      })
    })
    server.on('upgrade', (req, socket, head) => this.hub.handleUpgrade(req, socket, head))
    server.on('clientError', (_err, socket) => {
      if (socket.writable) socket.end('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
      else socket.destroy()
    })
    return server
  }

  // ---- URLs and registrations ---------------------------------------------------------------

  baseUrlFor(remoteHost: string | null): string {
    const address = remoteHost === null ? '127.0.0.1' : this.deps.net.localAddressFor(remoteHost)
    return `http://${address}:${this.boundPort}`
  }

  route(prefix: string, handler: HttpHandler): Disposable {
    const entry = { prefix, handler }
    this.routes = [entry, ...this.routes].sort((a, b) => b.prefix.length - a.prefix.length)
    return {
      dispose: () => {
        this.routes = this.routes.filter(r => r !== entry)
      },
    }
  }

  publishFile(filePath: string, options: PublishFileOptions): PublishedResource {
    return this.resource(this.files.addFile(filePath, options))
  }

  publishBuffer(data: Buffer | string, options: PublishFileOptions & { name: string }): PublishedResource {
    return this.resource(this.files.addBuffer(data, options))
  }

  private resource({ token, path }: { token: string; path: string }): PublishedResource {
    return {
      path,
      urlFor: remoteHost => this.baseUrlFor(remoteHost) + path,
      dispose: () => this.files.remove(token),
    }
  }

  // ---- requests -----------------------------------------------------------------------------

  private async dispatch(req: IncomingMessage, res: ServerResponse): Promise<void> {
    res.on('error', () => undefined) // an aborted download is normal
    req.on('error', () => undefined)
    try {
      const url = requestUrl(req.url)
      if (!url) return sendText(res, (req.url?.length ?? 0) > MAX_URL_LENGTH ? 414 : 400, 'Bad request')
      const path = url.pathname
      // Control endpoints refuse foreign host names (DNS rebinding). Media URLs carry a secret
      // token instead, because some TVs send unusual Host headers.
      if (path.startsWith('/api/') && !isTrustedHost(req.headers.host)) return sendText(res, 403, 'Forbidden')
      // Not /api/info: other web sites have no business reading this computer's name.
      if (/^\/(?:media|sub|live|hls)\//.test(path)) {
        for (const [k, v] of Object.entries(CORS_HEADERS)) res.setHeader(k, v)
      }
      const route = this.routes.find(r => path === r.prefix || (r.prefix.endsWith('/') && path.startsWith(r.prefix)))
      if (route) return await route.handler(req, res, url)
      if (path.startsWith('/media/') || path.startsWith('/sub/')) return await this.files.handle(req, res, url)
      if (path === '/api/info') return this.info(req, res)
      await this.page(req, res, path === '/remote/' ? '/remote' : path)
    } catch (err) {
      this.log.error(`request failed: ${req.method} ${(req.url ?? '').split('?')[0]}`, err)
      sendText(res, 500, 'Something went wrong')
    }
  }

  private info(req: IncomingMessage, res: ServerResponse): void {
    if (req.method === 'OPTIONS') {
      res.writeHead(204, { Allow: 'GET, HEAD, OPTIONS' })
      res.end()
      return
    }
    if (req.method !== 'GET' && req.method !== 'HEAD') {
      return sendText(res, 405, 'Method not allowed', { Allow: 'GET, HEAD, OPTIONS' })
    }
    const { app } = this.deps
    const body = JSON.stringify({ app: APP_NAME, name: app.deviceName(), version: app.version })
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Content-Length': String(Buffer.byteLength(body)),
      'Cache-Control': 'no-store',
    })
    res.end(req.method === 'HEAD' ? undefined : body)
  }

  private async page(req: IncomingMessage, res: ServerResponse, path: string): Promise<void> {
    const entry = Object.hasOwn(PAGES, path) ? PAGES[path] : undefined
    if (!entry) return sendText(res, 404, 'Not found')
    if (entry.page && !isTrustedHost(req.headers.host)) {
      // Opened by computer name: the page would load but its WebSocket would be refused, so send
      // the browser to the address form of the same page.
      const location = this.baseUrlFor(normalizeAddress(req.socket.remoteAddress)) + path
      return sendText(res, 302, `See ${location}`, { Location: location })
    }
    const salt = this.deps.app.version.replace(/[^\w.]/g, '')
    const body = await fileBody(join(this.deps.app.distDir, ...entry.file), entry.mime, salt)
    if (!body) return sendText(res, 404, 'Not found')
    await serveBody(req, res, body, PAGE_HEADERS)
  }
}

function requestUrl(raw: string | undefined): URL | null {
  if (!raw || raw.length > MAX_URL_LENGTH) return null
  try {
    // Absolute-form targets (proxies, a few TVs) are allowed; anything else must be a path.
    if (raw.startsWith('/')) return new URL('http://localhost' + raw)
    return /^http:\/\//i.test(raw) ? new URL(raw) : null
  } catch {
    return null
  }
}

function bind(server: Server, port: number): Promise<void> {
  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen({ port, host: '0.0.0.0', exclusive: true }, () => {
      server.off('error', reject)
      server.on('error', () => undefined)
      resolve()
    })
  })
}

/** Endless live responses never finish by themselves, so connections are cut after a moment. */
function closeServer(server: Server): Promise<void> {
  return new Promise(resolve => {
    const timer = setTimeout(() => server.closeAllConnections(), 300)
    server.close(() => {
      clearTimeout(timer)
      resolve()
    })
    server.closeIdleConnections()
  })
}

export function createServerBundle(
  deps: ServerDeps,
  limits?: Partial<HubLimits>,
  httpLimits?: Partial<HttpLimits>,
): { http: LanHttpServer; hub: SocketHub } {
  const hub = new SocketHub(deps.log, limits)
  return { http: new LanHttpServer(deps, hub, httpLimits), hub }
}

export const createHttpServer: CreateHttpServer = deps => createServerBundle(deps)
