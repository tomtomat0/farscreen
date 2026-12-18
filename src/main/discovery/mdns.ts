/** mDNS browser: sockets and query schedule around MdnsCache. */
import { createSocket } from 'node:dgram'
import type { Socket } from 'node:dgram'
import type { Logger } from '../core/types.ts'
import { TYPE, decodeMessage, encodeMessage, splitName } from './dns.ts'
import type { DnsQuestion } from './dns.ts'
import { MdnsCache } from './mdns-cache.ts'
import type { MdnsCacheEvents } from './mdns-cache.ts'

const GROUP = '224.0.0.251'
const PORT = 5353
/** Pauses between queries after start(); the last one repeats. */
const SCHEDULE_MS = [0, 1000, 3000, 9000, 27000, 60000]
const LEGACY_TTL_SEC = 150
const MAX_PACKET = 1400

interface Link {
  iface: string
  /** Shares port 5353: hears announcements and multicast answers. Null when the port is taken. */
  shared: Socket | null
  /**
   * Own port: answers come back by unicast. Works when 5353 is unavailable, and also when the
   * Windows firewall drops inbound multicast, because replies to our own datagrams are let in.
   */
  own: Socket | null
}

export class MdnsBrowser {
  readonly cache: MdnsCache
  private readonly log: Logger
  private links: Link[] = []
  private types: string[] = []
  private ticker: ReturnType<typeof setInterval> | null = null
  private timer: ReturnType<typeof setTimeout> | null = null
  private step = 0
  private running = false
  private badPackets = 0

  constructor(log: Logger, events: MdnsCacheEvents) {
    this.log = log.child('mdns')
    this.cache = new MdnsCache(events)
  }

  start(interfaces: string[]): void {
    this.stop()
    this.running = true
    this.links = interfaces.map(iface => ({
      iface,
      shared: this.open(iface, true),
      own: this.open(iface, false),
    }))
    this.ticker = setInterval(() => {
      const due = this.cache.tick(Date.now())
      if (due.length > 0) this.send(due)
    }, 1000)
    this.ticker.unref()
    this.step = 0
    this.schedule()
  }

  stop(): void {
    this.running = false
    if (this.ticker) clearInterval(this.ticker)
    if (this.timer) clearTimeout(this.timer)
    this.ticker = this.timer = null
    for (const link of this.links) {
      for (const s of [link.shared, link.own]) if (s) close(s)
    }
    this.links = []
  }

  setTypes(types: string[]): void {
    this.types = types
    this.cache.setTypes(types)
    if (this.running) this.burst()
  }

  /** Start the query schedule over: several questions within the next seconds. */
  burst(): void {
    if (!this.running) return
    this.step = 0
    if (this.timer) clearTimeout(this.timer)
    this.schedule()
  }

  private schedule(): void {
    const wait = SCHEDULE_MS[Math.min(this.step++, SCHEDULE_MS.length - 1)]
    this.timer = setTimeout(() => {
      if (!this.running) return
      this.send(this.types.map(t => ({ name: splitName(t), type: TYPE.PTR, unicast: false })))
      this.schedule()
    }, wait)
    this.timer.unref()
  }

  private open(iface: string, shared: boolean): Socket | null {
    let socket: Socket
    try {
      socket = createSocket({ type: 'udp4', reuseAddr: shared })
    } catch (err) {
      this.log.warn(`cannot create a socket for ${iface}`, err)
      return null
    }
    const link = (): Link | undefined => this.links.find(l => l.iface === iface)
    socket.on('error', err => {
      this.log.debug(`${shared ? 'port 5353' : 'own port'} on ${iface}: ${err.message}`)
      close(socket)
      const l = link()
      if (l?.shared === socket) l.shared = null
      if (l?.own === socket) l.own = null
    })
    socket.on('message', (data, from) => {
      try {
        this.cache.handle(decodeMessage(data), Date.now(), shared ? 0 : LEGACY_TTL_SEC)
      } catch (err) {
        // Anybody can send us garbage; mention it once.
        if (this.badPackets++ === 0) this.log.debug(`ignoring malformed packet from ${from.address}: ${String(err)}`)
      }
    })
    socket.on('listening', () => {
      try {
        socket.setMulticastTTL(255)
        socket.setMulticastInterface(iface)
        if (shared) socket.addMembership(GROUP, iface)
      } catch (err) {
        this.log.debug(`multicast is not available on ${iface}`, err)
      }
    })
    socket.bind(shared ? { port: PORT, address: '0.0.0.0', exclusive: false } : { port: 0, address: iface })
    socket.unref()
    return socket
  }

  private send(questions: DnsQuestion[]): void {
    for (const link of this.links) {
      if (link.shared) this.sendOn(link.shared, questions, false)
      if (link.own) this.sendOn(link.own, questions, true)
    }
  }

  private sendOn(socket: Socket, questions: DnsQuestion[], unicast: boolean): void {
    let batch: DnsQuestion[] = []
    let size = 12
    const flush = (): void => {
      if (batch.length === 0) return
      const packet = encodeMessage({ questions: batch })
      batch = []
      size = 12
      try {
        socket.send(packet, PORT, GROUP, () => undefined)
      } catch {
        // Not bound yet or just closed: the schedule sends again soon.
      }
    }
    for (const q of questions) {
      // Names come from other devices: one that cannot be encoded must not spoil the rest.
      if (!encodable(q)) continue
      const bytes = q.name.reduce((n, l) => n + Buffer.byteLength(l) + 1, 5)
      if (size + bytes > MAX_PACKET) flush()
      batch.push({ ...q, unicast })
      size += bytes
    }
    flush()
  }
}

function close(socket: Socket): void {
  try {
    socket.close()
  } catch {
    // already closed
  }
}

function encodable(question: DnsQuestion): boolean {
  try {
    encodeMessage({ questions: [question] })
    return true
  } catch {
    return false
  }
}
