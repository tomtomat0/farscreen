/**
 * Driver for devices that opened our receiver page. Pages announce themselves over the WebSocket
 * hub; each one becomes a Receiver `browser:<hash of deviceId>` while it is open.
 *
 * The device id is a secret the page keeps in its own storage: whoever presents it while the page
 * is away takes its place. So it never leaves this driver; receiver ids (which phones and the panel
 * see) carry a hash of it. A second connection that presents the id of a page that still answers
 * is turned away, whoever sends it.
 */
import { createHash } from 'node:crypto'
import type {
  HttpService, LiveFormat, LiveLimits, Logger, MediaSupport, NetworkInfo, ReceiverConnection, ReceiverDraft, ReceiverDriver,
  ReceiverRegistry, WebClient,
} from '../../core/types.ts'
import { capabilities } from '../../core/types.ts'
import type { CreateBrowserDriver, DriverDeps } from '../../core/wiring.ts'
import { FarscreenError } from '../../../shared/model.ts'
import type { MediaItem, Receiver, ReceiverKind } from '../../../shared/model.ts'
import { WEB_PROTOCOL_VERSION } from '../../../shared/web.ts'
import type { ReceiverPageCaps, ReceiverToServer, ServerToReceiver } from '../../../shared/web.ts'
import { BYE_DUPLICATE } from '../../../web/receiver/bye.ts'
import { BrowserConnection } from './connection.ts'
import type { PageLink } from './connection.ts'
import { browserMediaSupport } from './formats.ts'

type Hello = Extract<ReceiverToServer, { t: 'hello' }>
type Client = WebClient<ReceiverToServer, ServerToReceiver>

export interface BrowserDriverTimings {
  /** How long a receiver stays online without its page (reload, Wi-Fi hiccup). */
  graceMs: number
  /** How long a connected page has to prove it is alive when its id shows up a second time. */
  challengeMs: number
  /** How long a returning page has to say that it is still playing before the content is sent again. */
  resumeMs: number
}

const DEFAULT_TIMINGS: BrowserDriverTimings = { graceMs: 8000, challengeMs: 2000, resumeMs: 800 }

/**
 * Pages known at once (open or within their grace period), per address and in total. Anyone on
 * the network can say hello with made-up ids; every new one becomes a receiver in the list.
 */
export interface BrowserDriverLimits {
  devicesPerAddress: number
  devices: number
}

const DEFAULT_LIMITS: BrowserDriverLimits = { devicesPerAddress: 6, devices: 48 }

/** Receiver id of a page. The device id itself is the page's secret and must not be derivable from it. */
export function browserReceiverId(deviceId: string): string {
  return `browser:${createHash('sha256').update(`farscreen-receiver:${deviceId}`).digest('base64url').slice(0, 22)}`
}

class Device implements PageLink {
  readonly id: string
  readonly receiverId: string
  readonly localUrl: (url: string) => string
  name: string
  caps: ReceiverPageCaps
  userAgent: string
  client: Client | null = null
  /** Address of the latest connection; counts against the per-address limit. */
  address = ''
  connection: BrowserConnection | null = null
  volume = { level: 1, muted: false }
  graceTimer: ReturnType<typeof setTimeout> | null = null
  challenger: Client | null = null
  /** connect() calls waiting for the page to come back; called with false when it did not. */
  readonly waiting = new Set<(back: boolean) => void>()

  constructor(hello: Hello, localUrl: (url: string) => string) {
    this.id = hello.deviceId
    this.receiverId = browserReceiverId(hello.deviceId)
    this.name = hello.name
    this.caps = hello.caps
    this.userAgent = hello.userAgent
    this.localUrl = localUrl
  }

  get connected(): boolean {
    return this.client?.open === true
  }
  get webrtc(): boolean {
    return this.caps.webrtc
  }
  send(message: ServerToReceiver): void {
    this.client?.send(message)
  }
  released(connection: BrowserConnection): void {
    if (this.connection === connection) this.connection = null
  }
}

/** Used for the icon only. */
export function guessKind(userAgent: string): ReceiverKind {
  if (/smart-?tv|web0s|webos|tizen|bravia|aft[a-z]|googletv|android tv|hbbtv|crkey|viera|netcast|roku|playstation|xbox|\btv\b/i.test(userAgent)) return 'tv'
  if (/iphone|ipad|android|mobile/i.test(userAgent)) return 'phone'
  if (/windows nt|macintosh|x11|cros/i.test(userAgent)) return 'computer'
  return 'browser'
}

function readCaps(receiver: Receiver): ReceiverPageCaps {
  try {
    return JSON.parse(receiver.meta.caps ?? '') as ReceiverPageCaps
  } catch {
    return { webrtc: false, mse: false, rtcVideoCodecs: [], playable: [], screenWidth: 0, screenHeight: 0 }
  }
}

export class BrowserDriver implements ReceiverDriver {
  readonly family = 'browser' as const
  private readonly deps: DriverDeps
  private readonly log: Logger
  private readonly registry: () => ReceiverRegistry
  private readonly timings: BrowserDriverTimings
  private readonly limits: BrowserDriverLimits
  /** By device id (the page's secret). */
  private readonly devices = new Map<string, Device>()
  private readonly offSettings: () => void
  private disposed = false

  constructor(
    deps: Parameters<CreateBrowserDriver>[0],
    timings: Partial<BrowserDriverTimings> = {},
    limits: Partial<BrowserDriverLimits> = {},
  ) {
    this.deps = deps
    this.log = deps.log.child('browser')
    this.registry = deps.registry
    this.timings = { ...DEFAULT_TIMINGS, ...timings }
    this.limits = { ...DEFAULT_LIMITS, ...limits }
    deps.hub.onReceiver((hello, client) => this.greet(hello, client))
    this.offSettings = deps.store.on('settings', (_s, changed) => {
      if (!changed.includes('deviceName')) return
      for (const device of this.devices.values()) device.send(this.welcome(device))
    })
  }

  // ---- capabilities ---------------------------------------------------------------------------

  liveFormats(receiver: Receiver, want: { video: boolean; audio: boolean }): LiveFormat[] {
    return readCaps(receiver).webrtc && (want.video || want.audio) ? [{ transport: 'webrtc' }] : []
  }

  liveLimits(receiver: Receiver): LiveLimits {
    const caps = readCaps(receiver)
    // Browsers on TVs report odd sizes (960x540 is common), so never go below Full HD.
    const large = Math.max(caps.screenWidth, caps.screenHeight) > 2000 && receiver.kind !== 'tv'
    return large
      ? { maxWidth: 3840, maxHeight: 2160, maxFps: 60, maxVideoKbps: 30_000 }
      : { maxWidth: 1920, maxHeight: 1080, maxFps: 60, maxVideoKbps: receiver.kind === 'tv' ? 12_000 : 20_000 }
  }

  mediaSupport(receiver: Receiver, item: MediaItem): MediaSupport {
    return browserMediaSupport(receiver.name, readCaps(receiver), item)
  }

  // ---- sessions -------------------------------------------------------------------------------

  async connect(receiver: Receiver): Promise<ReceiverConnection> {
    const device = [...this.devices.values()].find(d => d.receiverId === receiver.id)
    const gone = new FarscreenError('unreachable', `${receiver.name} is not connected. Open the Farscreen page on it again.`)
    if (!device || this.disposed) throw gone
    if (!device.connected) {
      const back = await new Promise<boolean>(resolve => device.waiting.add(resolve))
      if (!back || !device.connected) throw gone
    }
    await device.connection?.close()
    const connection = new BrowserConnection(device, this.timings.resumeMs)
    device.connection = connection
    // Lets the caller subscribe before it learns the current volume.
    setTimeout(() => {
      if (device.connection === connection) connection.emit('volume', device.volume.level, device.volume.muted)
    }, 0)
    return connection
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.offSettings()
    for (const device of [...this.devices.values()]) this.forget(device)
  }

  // ---- pages coming and going -------------------------------------------------------------------

  private greet(hello: Hello, client: Client): void {
    if (this.disposed) return client.close('Farscreen is closing.')
    const device = this.devices.get(hello.deviceId)
    if (device?.connected) this.challenge(device, hello, client)
    else this.attach(hello, client)
  }

  /**
   * The id is already connected. Usually a second tab, sometimes a page that came back before its
   * dead socket was noticed, possibly someone else who learned the id: the one that answers wins.
   */
  private challenge(device: Device, hello: Hello, newcomer: Client): void {
    const current = device.client!
    if (device.challenger) return newcomer.close(BYE_DUPLICATE)
    device.challenger = newcomer
    const offs: Array<() => void> = []
    const decide = (accept: boolean): void => {
      if (device.challenger !== newcomer) return
      device.challenger = null
      clearTimeout(timer)
      for (const off of offs) off()
      if (!newcomer.open) return
      if (!accept || this.disposed) return newcomer.close(BYE_DUPLICATE)
      if (current.open) current.close('This screen was opened again elsewhere.')
      this.attach(hello, newcomer)
    }
    const timer = setTimeout(() => decide(true), this.timings.challengeMs)
    offs.push(
      current.onMessage(() => decide(false)),
      current.onClose(() => queueMicrotask(() => decide(true))), // after our own close handler
      newcomer.onClose(() => decide(false)),
    )
    current.send({ t: 'ping' })
  }

  private attach(hello: Hello, client: Client): void {
    let device = this.devices.get(hello.deviceId)
    if (!device) {
      // Only new ids are limited: a page that is known may always come back.
      const all = [...this.devices.values()]
      const here = all.filter(d => d.address === client.remoteAddress).length
      if (all.length >= this.limits.devices || here >= this.limits.devicesPerAddress) {
        this.log.warn(`refused a new receiver page from ${client.remoteAddress}: too many pages`)
        return client.close('Too many screens are connected to Farscreen right now. Close one and try again.')
      }
      device = new Device(hello, url => this.localUrl(url))
      this.devices.set(device.id, device)
    }
    const d = device
    if (d.graceTimer) clearTimeout(d.graceTimer)
    d.graceTimer = null
    d.client = client
    d.address = client.remoteAddress
    d.name = hello.name
    d.caps = hello.caps
    d.userAgent = hello.userAgent || client.userAgent
    client.onMessage(message => this.receive(d, client, message))
    client.onClose(() => this.detach(d, client))
    this.announce(d)
    // Before the welcome: the page reports its volume on welcome, and that report must already
    // carry a change made while it was away, or it would overwrite that change here.
    d.connection?.sendDueVolume()
    client.send(this.welcome(d))
    if (d.connection) d.connection.reattached()
    else client.send({ t: 'idle' })
    this.log.info(`"${d.name}" (${client.remoteAddress}) is open`)
    for (const resolve of [...d.waiting]) resolve(true)
    d.waiting.clear()
  }

  private detach(device: Device, client: Client): void {
    if (device.client !== client) return
    device.client = null
    if (this.disposed) return
    device.connection?.interrupted()
    device.graceTimer = setTimeout(() => {
      this.log.info(`"${device.name}" is gone`)
      this.forget(device)
      this.registry().markOffline(device.receiverId)
    }, this.timings.graceMs)
    device.graceTimer.unref()
  }

  private forget(device: Device): void {
    if (device.graceTimer) clearTimeout(device.graceTimer)
    device.graceTimer = null
    if (this.devices.get(device.id) === device) this.devices.delete(device.id)
    device.connection?.lost()
    for (const resolve of [...device.waiting]) resolve(false)
    device.waiting.clear()
  }

  private receive(device: Device, client: Client, message: ReceiverToServer): void {
    if (device.client !== client) return
    if (message.t === 'rename') {
      if (message.name === device.name) return
      device.name = message.name
      this.announce(device)
      return
    }
    if (message.t === 'volume') device.volume = { level: message.level, muted: message.muted }
    device.connection?.handle(message)
  }

  private welcome(device: Device): ServerToReceiver {
    return { t: 'welcome', v: WEB_PROTOCOL_VERSION, hostName: this.deps.app.deviceName(), receiverId: device.receiverId }
  }

  private announce(device: Device): void {
    const { caps } = device
    const audio = caps.playable.some(p => p.startsWith('audio/'))
    const draft: ReceiverDraft = {
      id: device.receiverId,
      family: 'browser',
      name: device.name,
      kind: guessKind(device.userAgent),
      host: '',
      port: 0,
      capabilities: capabilities({
        liveVideo: caps.webrtc,
        liveAudio: caps.webrtc,
        mediaVideo: caps.playable.some(p => p.startsWith('video/')),
        mediaAudio: audio,
        images: true,
        volume: true,
        liveLatency: 'realtime',
        // <track> elements on the receiver page.
        subtitles: caps.playable.some(p => p.startsWith('video/')),
      }),
      auth: 'none',
      ...(caps.webrtc ? {} : { note: 'This browser can play files but cannot show a live screen.' }),
      meta: { caps: JSON.stringify(caps) },
    }
    this.registry().upsert(draft, 'web')
  }

  private localUrl(url: string): string {
    const { net, http }: { net: NetworkInfo; http: HttpService } = this.deps
    try {
      const u = new URL(url)
      const ours = u.hostname === '127.0.0.1' || u.hostname === 'localhost' || net.addresses().some(a => a.address === u.hostname)
      if (ours && u.protocol === 'http:' && Number(u.port || 80) === http.port) return u.pathname + u.search
    } catch {
      // not an absolute URL: pass it on unchanged
    }
    return url
  }
}

export const createBrowserDriver: CreateBrowserDriver = deps => new BrowserDriver(deps)
