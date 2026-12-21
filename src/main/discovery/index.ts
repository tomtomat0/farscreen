/** Finds receivers: wires mDNS, SSDP, manual addresses and the family settings to the registry. */
import { lookup } from 'node:dns/promises'
import { isIP, isIPv4 } from 'node:net'
import type { Receiver, ReceiverFamily, Settings } from '../../shared/model.ts'
import { FarscreenError, errorMessage } from '../../shared/model.ts'
import { delay } from '../core/ids.ts'
import type { DiscoveryService, LanAddress, Logger, MdnsService, ReceiverDraft, ReceiverDriver, SsdpDevice } from '../core/types.ts'
import { sameSubnet } from '../server/network.ts'
import type { CreateDiscovery, DiscoveryBundle } from '../core/wiring.ts'
import { MdnsBrowser } from './mdns.ts'
import { Registry } from './registry.ts'
import { SsdpClient, usnDevice } from './ssdp.ts'
import type { SsdpMessage } from './ssdp.ts'

export interface DiscoveryOptions {
  sweepMs: number
  probeTimeoutMs: number
  /** Background SSDP search and pinned-address check. */
  intervalMs: number
  dropAfterMs?: number
  resolveHost: (host: string) => Promise<string[]>
}

const DEFAULTS: DiscoveryOptions = {
  sweepMs: 4000,
  probeTimeoutMs: 6000,
  intervalMs: 60_000,
  resolveHost: async host => (await lookup(host, { all: true, order: 'ipv4first' })).map(a => a.address),
}

const FAMILY_SETTING: Partial<Record<ReceiverFamily, keyof Settings>> = {
  cast: 'enableCast',
  dlna: 'enableDlna',
  airplay: 'enableAirplay',
}
/** A device that answered searches but stays silent for this many intervals is gone. */
const MISSED_INTERVALS = 3.5
const SSDP_FETCH_TIMEOUT_MS = 6000
const SSDP_RETRY_MS = 20_000
const SSDP_REFETCH_MS = 300_000
const MAX_SSDP_DEVICES = 300
const MAX_SSDP_FETCHES = 6

interface SsdpEntry {
  location: string
  family: ReceiverFamily
  device: string
  /** Result of the last description fetch; null = not a receiver (or not known yet). */
  draft: ReceiverDraft | null
  fetchedAt: number
  busy: boolean
  /** Deadline without further news. */
  expires: number
  online: boolean
}

/**
 * Accepts what people type or paste: an IP address, a host name, `host:port` or a URL.
 * Throws 'invalid' otherwise.
 */
export function parseAddress(input: string): string {
  const bad = (): FarscreenError => new FarscreenError('invalid', 'Enter an IP address such as 192.168.1.20 or a device name.')
  let text = typeof input === 'string' ? input.trim() : ''
  if (!text || text.length > 300) throw bad()
  if (isIP(text)) return text
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(text)) text = `http://${text}`
  let host: string
  try {
    host = new URL(text.replace(/^[a-z][a-z0-9+.-]*:/i, 'http:')).hostname.replace(/^\[|\]$/g, '').replace(/\.$/, '')
  } catch {
    throw bad()
  }
  if (!isIP(host) && (host.length > 253 || !/^[a-z0-9_]([a-z0-9_-]*[a-z0-9_])?(\.[a-z0-9_]([a-z0-9_-]*[a-z0-9_])?)*$/i.test(host))) {
    throw bad()
  }
  return host
}

const prefixLength = (mask: string): number =>
  mask.split('.').reduce((bits, octet) => bits + [...(Number(octet) >>> 0).toString(2)].filter(b => b === '1').length, 0)

/**
 * When nothing answered at an IPv4 address that is on none of this computer's networks, says so:
 * receivers are only found on the network they are on, so the likely fix is to change networks.
 * Null when the address is on one of them, or when we know of no network at all.
 */
export function otherNetworkHint(host: string, lan: LanAddress[]): string | null {
  const real = lan.filter(a => !a.virtual)
  if (real.length === 0 || lan.some(a => sameSubnet(a.address, host, a.netmask))) return null
  const here = real[0]
  const bits = prefixLength(here.netmask)
  const network = here.address.split('.').map((o, i) => Number(o) & Number(here.netmask.split('.')[i])).join('.')
  return (
    `No supported receiver answered at ${host}. That address is not on the network this PC is connected to ` +
    `(${here.iface}, ${network}/${bits}), so the device is probably on another network. ` +
    'Connect this PC to the same network as the device, then try again.'
  )
}

export class Discovery implements DiscoveryService {
  readonly registry: Registry
  private readonly deps: Parameters<CreateDiscovery>[0]
  private readonly log: Logger
  private readonly options: DiscoveryOptions
  private readonly mdns: MdnsBrowser
  private readonly ssdp: SsdpClient
  /** Which advertised services make up a receiver; it is offline when the last one is gone. */
  private mdnsOwners = new Map<string, { id: string; family: ReceiverFamily }>()
  private ssdpEntries = new Map<string, SsdpEntry>()
  private ssdpQueue: Array<() => Promise<void>> = []
  private ssdpActive = 0
  private running = false
  private abort = new AbortController()
  private sweep: Promise<void> | null = null
  private interval: ReturnType<typeof setInterval> | null = null
  private netTimer: ReturnType<typeof setTimeout> | null = null
  private interfaces = ''
  private offs: Array<() => void> = []

  constructor(deps: Parameters<CreateDiscovery>[0], options: Partial<DiscoveryOptions> = {}) {
    this.deps = deps
    this.log = deps.log.child('discovery')
    this.options = { ...DEFAULTS, ...options }
    this.registry = new Registry(deps.store, this.options.dropAfterMs)
    this.registry.on('change', () => deps.state.invalidate())
    this.registry.onReleased = id => {
      const r = this.registry.get(id)
      if (r && !this.enabled(r.family)) this.registry.remove(id)
    }
    this.mdns = new MdnsBrowser(this.log, {
      up: service => this.onMdnsUp(service),
      down: (type, name) => this.onMdnsDown(type, name),
    })
    this.ssdp = new SsdpClient(this.log, message => this.onSsdp(message))
    deps.state.provide('receivers', () => this.registry.list())
    deps.bus.register('discovery.rescan', () => {
      void this.rescan() // progress shows through `scanning`
    })
    deps.bus.register('receiver.addByAddress', async c => {
      await this.addByAddress(c.address)
    })
    deps.bus.register('receiver.forget', c => {
      this.unpin(c.receiverId)
      deps.store.setCredential(c.receiverId, null)
      this.registry.refreshPaired(c.receiverId)
    })
  }

  get scanning(): boolean {
    return this.sweep !== null
  }

  private enabled(family: ReceiverFamily): boolean {
    const key = FAMILY_SETTING[family]
    return key ? this.deps.store.settings[key] !== false : true
  }

  private drivers(): ReceiverDriver[] {
    return this.deps.drivers.all().filter(d => this.enabled(d.family))
  }

  async start(): Promise<void> {
    if (this.running) return
    this.running = true
    this.abort = new AbortController()
    this.offs.push(
      this.deps.store.on('settings', (_settings, changed) => {
        if (changed.some(k => Object.values(FAMILY_SETTING).includes(k))) this.applyFamilies()
      }),
      this.deps.net.on('change', () => {
        // Adapters come and go in bursts (docking, VPN, resume from sleep).
        if (this.netTimer) clearTimeout(this.netTimer)
        this.netTimer = setTimeout(() => {
          if (this.openSockets()) void this.rescan()
        }, 500)
        this.netTimer.unref()
      }),
    )
    for (const pin of this.deps.store.getPinned()) {
      for (const r of pin.receivers) if (this.enabled(r.family)) this.registry.restore(r)
    }
    this.applyTypes()
    this.openSockets(true)
    this.interval = setInterval(() => this.background(), this.options.intervalMs)
    this.interval.unref()
    void this.rescan()
  }

  async stop(): Promise<void> {
    if (!this.running) return
    this.running = false
    this.abort.abort(new FarscreenError('cancelled', 'Discovery was stopped.'))
    for (const off of this.offs.splice(0)) off()
    if (this.interval) clearInterval(this.interval)
    if (this.netTimer) clearTimeout(this.netTimer)
    this.interval = this.netTimer = null
    this.mdns.stop()
    this.ssdp.stop()
    this.ssdpQueue = []
    this.registry.dispose()
    await this.sweep
  }

  /** (Re)opens sockets when the set of local addresses changed. Returns true when it did. */
  private openSockets(force = false): boolean {
    if (!this.running) return false
    const list = [...new Set(this.deps.net.addresses().map(a => a.address))]
    const key = list.join(' ')
    if (!force && key === this.interfaces) return false
    this.interfaces = key
    this.log.info(`looking for receivers on ${key || 'no network'}`)
    this.mdns.start(list)
    this.ssdp.start(list)
    return true
  }

  private applyTypes(): void {
    const drivers = this.drivers()
    this.mdns.setTypes([...new Set(drivers.flatMap(d => (d.fromMdns ? (d.mdnsTypes ?? []) : [])))])
    this.ssdp.setTargets([...new Set(drivers.flatMap(d => (d.fromSsdp ? (d.ssdpTargets ?? []) : [])))])
  }

  private applyFamilies(): void {
    // Owners first: withdrawn services must not mark receivers offline that a session still uses.
    for (const [key, owner] of this.mdnsOwners) if (!this.enabled(owner.family)) this.mdnsOwners.delete(key)
    for (const [key, entry] of this.ssdpEntries) if (!this.enabled(entry.family)) this.ssdpEntries.delete(key)
    for (const r of this.registry.list()) {
      if (!this.enabled(r.family) && !this.registry.isInUse(r.id)) this.registry.remove(r.id)
    }
    for (const pin of this.deps.store.getPinned()) {
      for (const r of pin.receivers) if (this.enabled(r.family) && !this.registry.get(r.id)) this.registry.restore(r)
    }
    this.applyTypes()
    void this.rescan()
  }

  // ---- mDNS -------------------------------------------------------------------------------------

  /** Public for tests: what the browser reports. */
  onMdnsUp(service: MdnsService): void {
    const key = `${service.type}\n${service.name}`
    for (const driver of this.drivers()) {
      if (!driver.fromMdns || !driver.mdnsTypes?.some(t => t.toLowerCase() === service.type)) continue
      try {
        const ownId = driver.idFromMdns?.(service.type, service.name) ?? this.mdnsOwners.get(key)?.id
        let draft = driver.fromMdns(service, ownId ? this.registry.get(ownId) : undefined)
        if (!draft) {
          this.onMdnsDown(service.type, service.name)
          continue
        }
        // The id was not known before: let the driver merge with what another service told us.
        const existing = draft.id === ownId ? undefined : this.registry.get(draft.id)
        if (existing) draft = driver.fromMdns(service, existing) ?? draft
        const previous = this.mdnsOwners.get(key)
        if (previous && previous.id !== draft.id) this.onMdnsDown(service.type, service.name)
        this.mdnsOwners.set(key, { id: draft.id, family: driver.family })
        this.registry.upsert(draft, 'mdns')
        this.savePinned(draft.id)
      } catch (err) {
        this.log.warn(`${driver.family}: cannot read the advertisement of "${service.name}"`, err)
      }
    }
  }

  onMdnsDown(type: string, name: string): void {
    const key = `${type}\n${name}`
    const owner = this.mdnsOwners.get(key)
    if (!owner) return
    this.mdnsOwners.delete(key)
    if (![...this.mdnsOwners.values()].some(o => o.id === owner.id)) this.registry.markOffline(owner.id)
  }

  // ---- SSDP -------------------------------------------------------------------------------------

  onSsdp(message: SsdpMessage): void {
    if (!this.running) return
    const device = usnDevice(message.device.usn)
    if (message.kind === 'byebye') {
      for (const e of this.ssdpEntries.values()) if (e.device === device) this.ssdpOffline(e)
      return
    }
    const now = Date.now()
    const target = message.device.target.toLowerCase()
    for (const driver of this.drivers()) {
      if (!driver.fromSsdp || !driver.ssdpTargets?.some(t => t.toLowerCase() === target)) continue
      const key = `${driver.family}\n${device}`
      let entry = this.ssdpEntries.get(key)
      if (!entry) {
        if (this.ssdpEntries.size >= MAX_SSDP_DEVICES) continue
        entry = { location: '', family: driver.family, device, draft: null, fetchedAt: 0, busy: false, expires: 0, online: false }
        this.ssdpEntries.set(key, entry)
      }
      // Devices that answer searches are checked every interval; pure announcers get their max-age.
      entry.expires = message.searched
        ? now + this.options.intervalMs * MISSED_INTERVALS
        : Math.max(entry.expires, now + message.maxAgeSec * 1000)
      if (entry.busy) continue
      if (entry.location === message.device.location) {
        if (entry.draft) {
          if (entry.online) this.registry.touch(entry.draft.id)
          else {
            entry.online = true
            this.registry.upsert(entry.draft, 'ssdp')
          }
          // Names change rarely: no need to read the description on every answer.
          if (now - entry.fetchedAt < SSDP_REFETCH_MS) continue
        } else if (now - entry.fetchedAt < SSDP_RETRY_MS) continue
      }
      this.describe(driver, entry, message.device)
    }
  }

  private describe(driver: ReceiverDriver, entry: SsdpEntry, device: SsdpDevice): void {
    entry.busy = true
    entry.location = device.location
    const { signal } = this.abort
    this.ssdpQueue.push(async () => {
      try {
        const draft = await driver.fromSsdp!(device, AbortSignal.any([signal, AbortSignal.timeout(SSDP_FETCH_TIMEOUT_MS)]))
        // Discovery stopped or the family was switched off meanwhile.
        if (signal.aborted || ![...this.ssdpEntries.values()].includes(entry)) return
        if (entry.draft && draft?.id !== entry.draft.id) this.ssdpOffline(entry)
        entry.draft = draft
        if (draft) {
          entry.online = true
          this.registry.upsert(draft, 'ssdp')
          this.savePinned(draft.id)
        }
      } catch (err) {
        if (!signal.aborted) this.log.debug(`${driver.family}: no description from ${device.location}: ${errorMessage(err)}`)
      } finally {
        entry.busy = false
        entry.fetchedAt = Date.now()
      }
    })
    this.pump()
  }

  private pump(): void {
    while (this.ssdpActive < MAX_SSDP_FETCHES && this.ssdpQueue.length > 0) {
      const job = this.ssdpQueue.shift()!
      this.ssdpActive++
      void job().finally(() => {
        this.ssdpActive--
        this.pump()
      })
    }
  }

  private ssdpOffline(entry: SsdpEntry): void {
    if (!entry.online) return
    entry.online = false
    if (entry.draft) this.registry.markOffline(entry.draft.id)
  }

  private background(): void {
    if (!this.running) return
    const now = Date.now()
    for (const [key, entry] of this.ssdpEntries) {
      if (entry.expires > now || entry.busy) continue
      this.ssdpOffline(entry)
      this.ssdpEntries.delete(key)
    }
    this.ssdp.search()
    void this.checkPinned()
  }

  // ---- sweeps and manual addresses --------------------------------------------------------------

  async rescan(): Promise<void> {
    if (!this.running) return
    if (this.sweep) return this.sweep
    this.mdns.burst()
    this.ssdp.search()
    this.sweep = Promise.all([
      delay(this.options.sweepMs, this.abort.signal).catch(() => undefined),
      this.checkPinned(),
    ]).then(() => {
      this.sweep = null
      this.deps.state.invalidate()
    })
    this.deps.state.invalidate()
    return this.sweep
  }

  /** Pinned receivers that nothing else keeps an eye on are probed at their address. */
  private async checkPinned(): Promise<void> {
    const { signal } = this.abort
    const watched = (id: string): boolean => {
      const r = this.registry.get(id)
      return !!r && r.online && r.source !== 'manual'
    }
    await Promise.all(
      this.deps.store.getPinned().map(async pin => {
        const ids = pin.receivers.filter(r => this.enabled(r.family)).map(r => r.id)
        if (ids.every(watched)) return
        const found = await this.probe(pin.address).catch(() => [])
        if (signal.aborted) return
        for (const draft of found) {
          if (!ids.includes(draft.id) || watched(draft.id)) continue
          this.registry.upsert(draft, 'manual')
          this.savePinned(draft.id)
        }
        for (const id of ids) {
          // While a session runs its own connection is the better witness.
          if (!found.some(d => d.id === id) && !watched(id) && !this.registry.isInUse(id)) this.registry.markOffline(id)
        }
      }),
    )
  }

  /** Asks every enabled driver about an address. Rejects only when the name cannot be resolved. */
  private async probe(address: string): Promise<ReceiverDraft[]> {
    const host = parseAddress(address)
    let hosts = [host]
    if (!isIP(host)) {
      hosts = await this.options.resolveHost(host).catch(() => [])
      if (hosts.length === 0) throw new FarscreenError('unreachable', `No device named "${host}" was found on the network.`)
    }
    const { probeTimeoutMs } = this.options
    const timeout = AbortSignal.any([this.abort.signal, AbortSignal.timeout(probeTimeoutMs)])
    const results = await Promise.all(
      this.drivers().filter(d => d.probe).map(driver => {
        const ask = async (): Promise<ReceiverDraft[]> => {
          for (const h of hosts.slice(0, 3)) {
            if (timeout.aborted) break
            try {
              const drafts = await driver.probe!(h, timeout)
              if (drafts.length > 0) return drafts
            } catch (err) {
              this.log.debug(`${driver.family}: nothing at ${h}: ${errorMessage(err)}`)
            }
          }
          return []
        }
        // A driver that ignores its signal must not hold up the others.
        return Promise.race([ask(), delay(probeTimeoutMs + 100).then(() => [])])
      }),
    )
    return results.flat()
  }

  async addByAddress(address: string): Promise<Receiver[]> {
    const host = parseAddress(address)
    const drafts = await this.probe(address)
    if (drafts.length === 0) {
      const elsewhere = isIPv4(host) ? otherNetworkHint(host, this.deps.net.addresses()) : null
      throw new FarscreenError(
        'unreachable',
        elsewhere ??
          `No supported receiver answered at ${host}. Check the address and that the device is switched on and on the same network.`,
      )
    }
    const receivers = drafts.map(d => {
      // Keep the live source when discovery already tracks this receiver.
      const known = this.registry.get(d.id)
      this.registry.upsert(d, known?.online ? known.source : 'manual')
      this.registry.setPinned(d.id, true)
      return this.registry.get(d.id)!
    })
    const ids = new Set(receivers.map(r => r.id))
    const others = this.deps.store.getPinned()
      .map(p => ({ ...p, receivers: p.receivers.filter(r => !ids.has(r.id)) }))
      .filter(p => p.receivers.length > 0)
    const same = others.find(p => p.address === address.trim())
    if (same) same.receivers.push(...receivers)
    else others.push({ address: address.trim(), receivers })
    this.deps.store.setPinned(others)
    return receivers
  }

  unpin(receiverId: string): void {
    const pins = this.deps.store.getPinned()
    if (!pins.some(p => p.receivers.some(r => r.id === receiverId))) return
    this.deps.store.setPinned(
      pins.map(p => ({ ...p, receivers: p.receivers.filter(r => r.id !== receiverId) })).filter(p => p.receivers.length > 0),
    )
    this.registry.setPinned(receiverId, false)
    const r = this.registry.get(receiverId)
    if (r && (!r.online || r.source === 'manual') && !this.registry.isInUse(receiverId)) this.registry.remove(receiverId)
  }

  /** Remember the current name and address of a pinned receiver for the next start. */
  private savePinned(id: string): void {
    const now = this.registry.get(id)
    if (!now?.pinned) return
    const pins = this.deps.store.getPinned()
    const old = pins.flatMap(p => p.receivers).find(r => r.id === id)
    if (!old || (old.name === now.name && old.host === now.host && old.port === now.port)) return
    this.deps.store.setPinned(pins.map(p => ({ ...p, receivers: p.receivers.map(r => (r.id === id ? now : r)) })))
  }
}

export const createDiscovery: CreateDiscovery = (deps): DiscoveryBundle => {
  const discovery = new Discovery(deps)
  return { registry: discovery.registry, discovery }
}
