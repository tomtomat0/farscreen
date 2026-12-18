/**
 * Which addresses of this computer other devices can use to reach us, best first.
 *
 * Answers are synchronous. The default-route address needs an (asynchronous) look at the OS
 * routing table, so it is refreshed in the background together with a 5 s poll of the interfaces;
 * both start on first use and never keep the process alive.
 */
import { createSocket } from 'node:dgram'
import { isIPv4 } from 'node:net'
import { networkInterfaces } from 'node:os'
import type { NetworkInterfaceInfo } from 'node:os'
import { Emitter } from '../core/emitter.ts'
import type { Unsubscribe } from '../core/emitter.ts'
import type { LanAddress, Logger, NetworkEvents, NetworkInfo } from '../core/types.ts'
import type { CreateNetworkInfo } from '../core/wiring.ts'
import { isLoopbackAddress, normalizeAddress } from './origin.ts'

const POLL_MS = 5000
const CACHE_MS = 1500
/** TEST-NET-1: any public address works, connecting a UDP socket sends nothing. */
const ROUTE_PROBE_TARGET = '192.0.2.1'

const VIRTUAL_NAME =
  /vmware|vmnet|virtualbox|vethernet|hyper-v|wsl|docker|loopback|npcap|bluetooth|tailscale|zerotier|wireguard|^wg\d|netbird|^wt\d|\btap|\btun|^utun|vpn|hamachi|nordlynx|proton|^br-|^veth|^virbr/i
const VIRTUAL_OUI = ['00:50:56', '00:0c:29', '00:05:69', '08:00:27', '0a:00:27', '00:15:5d', '02:42', '00:1c:42']

export type InterfaceMap = NodeJS.Dict<NetworkInterfaceInfo[]>

const toInt = (ip: string): number => ip.split('.').reduce((a, o) => ((a << 8) | Number(o)) >>> 0, 0)
const inNet = (ip: string, net: string, bits: number): boolean => toInt(ip) >>> (32 - bits) === toInt(net) >>> (32 - bits)

export function sameSubnet(a: string, b: string, mask: string): boolean {
  return (toInt(a) & toInt(mask)) >>> 0 === (toInt(b) & toInt(mask)) >>> 0
}

/** Usable IPv4 addresses, best first. */
export function rankInterfaces(interfaces: InterfaceMap, defaultRoute: string | null): LanAddress[] {
  const scored: Array<{ lan: LanAddress; score: number }> = []
  for (const [iface, entries] of Object.entries(interfaces)) {
    for (const e of entries ?? []) {
      if (e.family !== 'IPv4' || e.internal || isLoopbackAddress(e.address)) continue
      if (inNet(e.address, '169.254.0.0', 16)) continue // self-assigned: no DHCP on that link
      const overlay = inNet(e.address, '100.64.0.0', 10) || e.netmask === '255.255.255.255'
      const mac = e.mac.toLowerCase()
      const virtual = overlay || VIRTUAL_NAME.test(iface) || VIRTUAL_OUI.some(p => mac.startsWith(p))
      let score = virtual ? -100 : 0
      if (inNet(e.address, '10.0.0.0', 8) || inNet(e.address, '172.16.0.0', 12) || inNet(e.address, '192.168.0.0', 16)) score += 20
      if (/^(wi-?fi|wlan|ethernet|en\w*\d|eth\d)/i.test(iface)) score += 10
      if (e.address === defaultRoute) score += 40
      scored.push({ lan: { address: e.address, netmask: e.netmask, iface, virtual }, score })
    }
  }
  return scored.sort((a, b) => b.score - a.score).map(s => s.lan)
}

/** The local address the OS would use to reach `target`; null when there is no route. */
function probeRoute(target: string): Promise<string | null> {
  return new Promise(resolve => {
    const socket = createSocket('udp4')
    socket.unref()
    let settled = false
    const done = (address: string | null): void => {
      if (settled) return
      settled = true
      try {
        socket.close()
      } catch {
        // already closed
      }
      resolve(address)
    }
    socket.on('error', () => done(null))
    try {
      socket.connect(9, target, () => {
        try {
          const { address } = socket.address()
          done(address === '0.0.0.0' ? null : address)
        } catch {
          done(null)
        }
      })
    } catch {
      done(null)
    }
  })
}

export interface NetworkProbes {
  interfaces(): InterfaceMap
  defaultRoute(): Promise<string | null>
}

const systemProbes: NetworkProbes = {
  interfaces: networkInterfaces,
  defaultRoute: () => probeRoute(ROUTE_PROBE_TARGET),
}

export class LanNetworkInfo extends Emitter<NetworkEvents> implements NetworkInfo {
  private readonly log: Logger
  private readonly probes: NetworkProbes
  private list: LanAddress[] = []
  private signature: string | null = null
  private readAt = 0
  private route: string | null = null
  private timer: ReturnType<typeof setInterval> | null = null

  constructor(log: Logger, probes: NetworkProbes = systemProbes) {
    super()
    this.log = log.child('network')
    this.probes = probes
  }

  override on<K extends keyof NetworkEvents>(event: K, listener: (...args: NetworkEvents[K]) => void): Unsubscribe {
    this.watch()
    return super.on(event, listener)
  }

  addresses(): LanAddress[] {
    this.watch()
    if (Date.now() - this.readAt > CACHE_MS) this.read()
    return this.list.map(a => ({ ...a }))
  }

  localAddressFor(remoteHost: string | null): string {
    const list = this.addresses()
    const remote = normalizeAddress(remoteHost)
    if (remote && isLoopbackAddress(remote)) return '127.0.0.1'
    if (isIPv4(remote)) {
      const near = list
        .filter(a => sameSubnet(a.address, remote, a.netmask))
        .sort((a, b) => toInt(b.netmask) - toInt(a.netmask))[0]
      if (near) return near.address
      if (this.route && !isLoopbackAddress(this.route)) return this.route
    }
    return list[0]?.address ?? '127.0.0.1'
  }

  /** Re-reads interfaces and the default route now. Emits 'change' when the list differs. */
  async refresh(): Promise<void> {
    this.route = await this.probes.defaultRoute().catch(() => null)
    this.read()
  }

  dispose(): void {
    if (this.timer) clearInterval(this.timer)
    this.timer = null
    this.removeAllListeners()
  }

  private watch(): void {
    if (this.timer) return
    this.timer = setInterval(() => void this.refresh(), POLL_MS)
    this.timer.unref()
    this.read()
    void this.refresh()
  }

  private read(): void {
    let next: LanAddress[]
    try {
      next = rankInterfaces(this.probes.interfaces(), this.route)
    } catch (err) {
      this.log.warn('could not read the network interfaces', err)
      return
    }
    this.readAt = Date.now()
    const signature = next.map(a => `${a.iface}|${a.address}|${a.netmask}`).join(',')
    const first = this.signature === null
    if (signature === this.signature) return
    this.signature = signature
    this.list = next
    if (first) return // the first reading is not a change
    this.log.info(`addresses: ${next.map(a => a.address).join(', ') || 'none'}`)
    this.emit('change', next.map(a => ({ ...a })))
  }
}

export const createNetworkInfo: CreateNetworkInfo = deps => new LanNetworkInfo(deps.log)
