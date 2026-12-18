/**
 * Phone remote: pairs phones, pushes them a reduced copy of the app state, relays their commands
 * and serves the pictures they show.
 */
import type { IncomingMessage, ServerResponse } from 'node:http'
import { randomId, safeEqual } from '../core/ids.ts'
import type { Disposable, EngineClient, HttpService, Logger, NetworkInfo, RemoteService, SourcesService, Unsubscribe, WebClient, WebHub } from '../core/types.ts'
import type { BaseDeps, CreateRemoteService } from '../core/wiring.ts'
import { isInputCommand } from '../../shared/commands.ts'
import type { CommandResult } from '../../shared/commands.ts'
import { WEB_PROTOCOL_VERSION } from '../../shared/web.ts'
import type { RemoteToServer, ServerToRemote } from '../../shared/web.ts'
import { sendText } from './files.ts'
import { isLoopbackAddress } from './origin.ts'
import { Pairing } from './pairing.ts'
import type { PairingLimits } from './pairing.ts'
import { projectState, scrubPaths } from './projection.ts'
import { isSourceId } from './validate.ts'

const MAX_REMOTES = 16
/** Commands of one phone that may run at the same time (pointer and key input is exempt). */
const MAX_PENDING = 24
const PREVIEW_INTERVAL_MS = 1000
const PREVIEW_WIDTH = 480

type Client = WebClient<RemoteToServer, ServerToRemote>
type Hello = Extract<RemoteToServer, { t: 'hello' }>

interface Phone {
  client: Client
  previews: string[]
  pending: number
}

export type RemoteDeps = BaseDeps & {
  net: NetworkInfo
  http: HttpService
  hub: WebHub
  engine: EngineClient
  sources: SourcesService
}

export class PhoneRemoteService implements RemoteService {
  readonly localKey = randomId(24)
  private readonly deps: RemoteDeps
  private readonly log: Logger
  private readonly pairing: Pairing
  private readonly phones = new Set<Phone>()
  private readonly cleanup: Array<Disposable | Unsubscribe> = []
  private lastState = ''
  private previewList = ''
  private readonly codeShownBy = new Set<string>()
  private disposed = false

  constructor(deps: RemoteDeps, limits?: Partial<PairingLimits>) {
    this.deps = deps
    this.log = deps.log.child('remote')
    this.pairing = new Pairing(deps.store, limits)
    deps.hub.onRemote((hello, client) => this.greet(hello, client))
    deps.bus.register('remote.resetPairing', () => this.resetPairing())
    deps.bus.register('remote.setCodeEntryOpen', ({ open }, origin) => {
      // The panel and the settings window each show the card: open while either one does.
      if (open === true) this.codeShownBy.add(origin)
      else this.codeShownBy.delete(origin)
      this.setCodeEntryOpen(this.codeShownBy.size > 0)
    })
    this.cleanup.push(
      deps.http.route('/api/thumb/', (req, res, url) => this.picture(req, res, url, id => deps.sources.getThumbnail(id))),
      deps.http.route('/api/preview/', (req, res, url) => this.picture(req, res, url, id => deps.engine.getPreview(id)?.jpeg ?? null)),
      deps.state.on('state', () => this.pushState()),
      deps.store.on('settings', settings => {
        if (!settings.remoteEnabled) this.disconnectAll('The phone remote was switched off.')
      }),
      deps.engine.on('preview', sourceId => this.announcePreview(sourceId)),
      deps.engine.on('ready', () => {
        // A restarted engine has forgotten what to preview.
        this.previewList = ''
        this.applyPreviews()
      }),
    )
  }

  get connected(): number {
    return this.phones.size
  }

  /** The key travels in the URL fragment, which browsers never send over the network. */
  pairingInfo(): { url: string; code: string } {
    const address = this.deps.net.addresses()[0]?.address ?? '127.0.0.1'
    return { url: `http://${address}:${this.deps.http.port}/remote#k=${this.pairing.pairingKey}`, code: this.pairing.code }
  }

  resetPairing(): void {
    this.pairing.reset()
    this.disconnectAll('Pairing was reset on the computer. Pair this phone again.')
    this.deps.state.invalidate()
  }

  setCodeEntryOpen(open: boolean): void {
    this.pairing.setCodeEntryOpen(open)
  }

  isValidKey(key: string): boolean {
    return key.length > 0 && (this.pairing.isPairingKey(key) || this.pairing.isIssuedKey(key))
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    for (const c of this.cleanup.splice(0)) typeof c === 'function' ? c() : c.dispose()
    this.disconnectAll('Farscreen is closing.')
  }

  // ---- connecting -----------------------------------------------------------------------------

  private greet(hello: Hello, client: Client): void {
    const deny = (reason: string): void => {
      client.send({ t: 'denied', reason })
      client.close(reason)
    }
    if (this.disposed || !this.deps.store.settings.remoteEnabled) {
      return deny('The phone remote is switched off in Farscreen settings.')
    }
    // Before authenticating: that issues keys (pushing older ones out) and uses up the code.
    if (this.phones.size >= MAX_REMOTES) return deny('Too many phones are connected.')
    const auth = this.authenticate(hello, client.remoteAddress)
    if (!auth.ok) return deny(auth.reason)

    const phone: Phone = { client, previews: [], pending: 0 }
    this.phones.add(phone)
    client.onMessage(message => this.receive(phone, message))
    client.onClose(() => {
      if (!this.phones.delete(phone)) return
      this.applyPreviews()
      if (this.phones.size === 0) this.deps.sources.setWatching(false)
      this.deps.state.invalidate()
    })
    if (this.phones.size === 1) this.deps.sources.setWatching(true)
    this.log.info(`${hello.name} (${client.remoteAddress}) connected`)
    client.send({
      t: 'welcome',
      v: WEB_PROTOCOL_VERSION,
      key: auth.key,
      state: projectState(this.deps.state.snapshot(), this.deps.app.deviceName()),
    })
    this.deps.state.invalidate()
  }

  private authenticate(hello: Hello, address: string): { ok: true; key: string } | { ok: false; reason: string } {
    if (hello.key) {
      if (this.pairing.isIssuedKey(hello.key)) {
        this.pairing.touch(hello.key)
        return { ok: true, key: hello.key }
      }
      if (this.pairing.isPairingKey(hello.key)) return { ok: true, key: this.pairing.issue(hello.name) }
      if (!hello.code) return { ok: false, reason: 'This phone is not paired any more. Scan the code on the computer again.' }
    }
    if (!hello.code) return { ok: false, reason: 'Enter the six-digit code shown on the computer.' }
    const before = this.pairing.code
    const result = this.pairing.tryCode(hello.code, address)
    if (this.pairing.code !== before) this.deps.state.invalidate() // the panel shows the new code
    if (result.ok) return { ok: true, key: this.pairing.issue(hello.name) }
    if (result.reason === 'closed') {
      return { ok: false, reason: 'Open "Phone remote" in Farscreen on the computer, then type the code shown there.' }
    }
    if (result.reason === 'wrong') return { ok: false, reason: 'That code is not right. Check the code shown on the computer.' }
    this.log.warn(`code entry from ${address} is locked for ${Math.ceil(result.retryInMs / 1000)} s`)
    const minutes = Math.ceil(result.retryInMs / 60_000)
    return { ok: false, reason: `Too many wrong codes. Try again in ${minutes === 1 ? 'a minute' : `${minutes} minutes`}.` }
  }

  private disconnectAll(reason: string): void {
    for (const phone of [...this.phones]) phone.client.close(reason)
  }

  // ---- messages -------------------------------------------------------------------------------

  private receive(phone: Phone, message: RemoteToServer): void {
    if (message.t === 'previews') {
      phone.previews = message.sourceIds
      this.applyPreviews()
    } else if (message.t === 'command') {
      void this.relay(phone, message)
    }
  }

  private async relay(phone: Phone, { id, command }: Extract<RemoteToServer, { t: 'command' }>): Promise<void> {
    const reply = (result: CommandResult): void => phone.client.send({ t: 'result', id, result })
    const counted = !isInputCommand(command.type)
    if (counted && phone.pending >= MAX_PENDING) {
      return reply({ ok: false, error: 'The computer is still busy with earlier requests.', errorCode: 'busy' })
    }
    if (counted) phone.pending++
    try {
      const result = await this.deps.bus.execute(command, 'remote')
      reply(result.error === undefined ? result : { ...result, error: scrubPaths(result.error) })
    } catch (err) {
      this.log.error('command failed', err)
      reply({ ok: false, error: 'Something went wrong.', errorCode: 'internal' })
    } finally {
      if (counted) phone.pending--
    }
  }

  private pushState(): void {
    if (this.phones.size === 0) {
      this.lastState = ''
      return
    }
    const state = projectState(this.deps.state.snapshot(), this.deps.app.deviceName())
    const text = JSON.stringify(state)
    if (text === this.lastState) return
    this.lastState = text
    for (const phone of [...this.phones]) phone.client.send({ t: 'state', state })
  }

  // ---- pictures -------------------------------------------------------------------------------

  private applyPreviews(): void {
    const wanted = [...new Set([...this.phones].flatMap(p => p.previews))].sort()
    const key = wanted.join('\n')
    if (key === this.previewList) return
    this.previewList = key
    this.deps.engine.setPreviewSources(wanted, PREVIEW_INTERVAL_MS, PREVIEW_WIDTH)
  }

  private announcePreview(sourceId: string): void {
    const version = this.deps.engine.getPreview(sourceId)?.version ?? Date.now()
    for (const phone of [...this.phones]) {
      if (phone.previews.includes(sourceId)) phone.client.send({ t: 'preview', sourceId, version })
    }
  }

  private mayRead(req: IncomingMessage, key: string): boolean {
    if (isLoopbackAddress(req.socket.remoteAddress) && safeEqual(key, this.localKey)) return true
    return this.deps.store.settings.remoteEnabled && this.isValidKey(key)
  }

  private picture(req: IncomingMessage, res: ServerResponse, url: URL, read: (sourceId: string) => Buffer | null): void {
    if (req.method !== 'GET' && req.method !== 'HEAD') return sendText(res, 405, 'Method not allowed', { Allow: 'GET, HEAD' })
    if (!this.mayRead(req, url.searchParams.get('k') ?? '')) return sendText(res, 403, 'Forbidden')
    let sourceId = ''
    try {
      sourceId = decodeURIComponent(url.pathname.split('/').slice(3).join('/'))
    } catch {
      // malformed escape: falls through to 404
    }
    const jpeg = isSourceId(sourceId) ? read(sourceId) : null
    if (!jpeg) return sendText(res, 404, 'No picture')
    res.writeHead(200, {
      'Content-Type': 'image/jpeg',
      'Content-Length': String(jpeg.length),
      'Cache-Control': 'no-store',
      'X-Content-Type-Options': 'nosniff',
    })
    res.end(req.method === 'HEAD' ? undefined : jpeg)
  }
}

export const createRemoteService: CreateRemoteService = deps => new PhoneRemoteService(deps)
