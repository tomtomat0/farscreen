/**
 * Record cache and DNS-SD resolution, free of sockets and timers: feed it messages, call tick()
 * regularly, and it reports services that appeared, changed or vanished and what to ask for next.
 */
import type { MdnsService } from '../core/types.ts'
import { TYPE, nameKey, splitName } from './dns.ts'
import type { DnsMessage, DnsQuestion, DnsRecord } from './dns.ts'

interface Timed {
  /** Wall-clock ms. */
  expires: number
  received: number
  ttlMs: number
  /** Refresh queries already sent for this record (at 80 % and 90 % of its life). */
  refreshed: number
}

interface Instance extends Timed {
  labels: string[]
  type: string
  srv: (Timed & { port: number; target: string[] }) | null
  txt: (Timed & { txt: Record<string, string> }) | null
  firstSeen: number
  /** Follow-up questions asked so far and when the next one is due. */
  asked: number
  nextAsk: number
  /** JSON of the last reported service, null while unresolved. */
  reported: string | null
}

export interface MdnsCacheEvents {
  up(service: MdnsService): void
  down(type: string, name: string): void
}

const MAX_INSTANCES = 1000
const MAX_HOSTS = 1000
const MAX_ADDRESSES = 16
/** Records with the flush bit replace others only if those are older than this (RFC 6762 10.2). */
const FLUSH_GRACE_MS = 1000
/** Resolve without TXT after this long; a few devices never answer the TXT question. */
const TXT_WAIT_MS = 2500
const MAX_TTL_SEC = 4500

function serviceType(labels: string[]): string {
  return labels.join('.').toLowerCase()
}

export class MdnsCache {
  private types = new Set<string>()
  private instances = new Map<string, Instance>()
  private hosts = new Map<string, Map<string, Timed>>()
  private readonly events: MdnsCacheEvents

  constructor(events: MdnsCacheEvents) {
    this.events = events
  }

  setTypes(types: string[]): void {
    this.types = new Set(types.map(t => t.toLowerCase()))
    for (const [key, inst] of this.instances) if (!this.types.has(inst.type)) this.drop(key, inst)
  }

  /** Forget everything (the network changed) and report all services as gone. */
  clear(): void {
    for (const [key, inst] of [...this.instances]) this.drop(key, inst)
    this.hosts.clear()
  }

  services(): MdnsService[] {
    const out: MdnsService[] = []
    for (const inst of this.instances.values()) if (inst.reported) out.push(JSON.parse(inst.reported) as MdnsService)
    return out
  }

  /**
   * `minTtlSec`: answers to our ephemeral port come from responders in "legacy unicast" mode,
   * which cap TTLs at ten seconds; those must not make devices flicker.
   */
  handle(message: DnsMessage, now: number, minTtlSec = 0): void {
    if (!message.response) return
    const fresh = (r: DnsRecord): Timed => {
      // TTL 0 announces departure; the record lives one more second in case of a quick comeback.
      const ttlMs = r.ttl === 0 ? 1000 : Math.min(Math.max(r.ttl, minTtlSec), MAX_TTL_SEC) * 1000
      return { expires: now + ttlMs, received: now, ttlMs, refreshed: r.ttl === 0 ? 9 : 0 }
    }
    for (const r of message.records) {
      if (r.data.type !== 'PTR') continue
      const type = serviceType(r.name)
      const target = r.data.target
      if (!this.types.has(type) || target.length < 2 || serviceType(target.slice(1)) !== type) continue
      const key = nameKey(target)
      const known = this.instances.get(key)
      if (known) Object.assign(known, fresh(r))
      else if (r.ttl > 0 && this.instances.size < MAX_INSTANCES) {
        this.instances.set(key, {
          ...fresh(r), labels: target, type, srv: null, txt: null, firstSeen: now, asked: 0, nextAsk: now + 300, reported: null,
        })
      }
    }
    for (const r of message.records) {
      const { data } = r
      if (data.type === 'SRV' || data.type === 'TXT') {
        const inst = this.instances.get(nameKey(r.name))
        if (!inst) continue
        if (r.ttl === 0) {
          const part = data.type === 'SRV' ? inst.srv : inst.txt
          if (part) Object.assign(part, fresh(r))
        } else if (data.type === 'SRV') {
          if (data.port > 0) inst.srv = { ...fresh(r), port: data.port, target: data.target }
        } else inst.txt = { ...fresh(r), txt: data.txt }
      } else if (data.type === 'A' || data.type === 'AAAA') {
        // Link-local IPv6 is useless without its interface.
        if (data.type === 'AAAA' && /^fe[89ab]/i.test(data.address)) continue
        if (data.address === '0.0.0.0' || data.address === '::') continue
        const key = nameKey(r.name)
        let list = this.hosts.get(key)
        if (!list) {
          if (r.ttl === 0 || this.hosts.size >= MAX_HOSTS) continue
          this.hosts.set(key, (list = new Map()))
        }
        if (r.flush) {
          const v6 = data.type === 'AAAA'
          for (const [a, t] of list) if (a.includes(':') === v6 && now - t.received > FLUSH_GRACE_MS) list.delete(a)
        }
        if (r.ttl === 0 && !list.has(data.address)) continue
        if (list.size < MAX_ADDRESSES || list.has(data.address)) list.set(data.address, fresh(r))
      }
    }
    this.resolve(now)
  }

  /** Expires records and returns the questions that are due. Call about once per second. */
  tick(now: number): DnsQuestion[] {
    const questions: DnsQuestion[] = []
    const ask = (name: string[], type: number): void => void questions.push({ name, type, unicast: false })
    const refresh = (t: Timed, name: string[], type: number): void => {
      const age = (now - t.received) / t.ttlMs
      if (t.refreshed < 2 && age >= (t.refreshed === 0 ? 0.8 : 0.9)) {
        t.refreshed++
        ask(name, type)
      }
    }
    for (const [key, list] of this.hosts) {
      for (const [a, t] of list) if (t.expires <= now) list.delete(a)
      if (list.size === 0) this.hosts.delete(key)
    }
    for (const [key, inst] of [...this.instances]) {
      if (inst.expires <= now || (inst.srv && inst.srv.expires <= now)) {
        this.drop(key, inst)
        continue
      }
      refresh(inst, splitName(inst.type), TYPE.PTR)
      if (inst.txt && inst.txt.expires <= now) inst.txt = null
      const addresses = inst.srv ? this.hosts.get(nameKey(inst.srv.target)) : undefined
      if (inst.srv) refresh(inst.srv, inst.labels, TYPE.SRV)
      if (inst.txt) refresh(inst.txt, inst.labels, TYPE.TXT)
      if (inst.srv && addresses) {
        for (const [a, t] of addresses) refresh(t, inst.srv.target, a.includes(':') ? TYPE.AAAA : TYPE.A)
      }
      if (inst.srv && inst.txt && addresses) {
        inst.asked = 0
        continue
      }
      if (now < inst.nextAsk || inst.asked >= 6) continue
      inst.nextAsk = now + 1000 * 2 ** inst.asked++
      if (!inst.srv) ask(inst.labels, TYPE.SRV)
      if (!inst.txt) ask(inst.labels, TYPE.TXT)
      if (inst.srv && !addresses) {
        ask(inst.srv.target, TYPE.A)
        ask(inst.srv.target, TYPE.AAAA)
      }
    }
    this.resolve(now)
    // Several services of one device share a host: ask once.
    const seen = new Set<string>()
    return questions.filter(q => {
      const k = `${q.type} ${nameKey(q.name)}`
      return seen.has(k) ? false : (seen.add(k), true)
    })
  }

  private resolve(now: number): void {
    for (const [key, inst] of [...this.instances]) {
      const list = inst.srv ? this.hosts.get(nameKey(inst.srv.target)) : undefined
      if (!inst.srv || !list || list.size === 0) {
        // Addresses ran out: unreachable until they are announced again.
        if (inst.reported && inst.srv && !list) {
          inst.reported = null
          this.events.down(inst.type, inst.labels[0])
        }
        continue
      }
      if (!inst.txt && !inst.reported && now - inst.firstSeen < TXT_WAIT_MS) continue
      const rank = (a: string): number => (a.includes(':') ? 2 : a.startsWith('169.254.') ? 1 : 0)
      const service: MdnsService = {
        type: inst.type,
        name: inst.labels[0],
        hostName: inst.srv.target.join('.'),
        // Same order every time, otherwise every repeated answer would look like a change.
        addresses: [...list.keys()].sort((a, b) => rank(a) - rank(b) || (a < b ? -1 : 1)),
        port: inst.srv.port,
        // A TXT record that only expired keeps its last known content.
        txt: inst.txt?.txt ?? (inst.reported ? (JSON.parse(inst.reported) as MdnsService).txt : {}),
      }
      const json = JSON.stringify(service)
      if (json === inst.reported) continue
      inst.reported = json
      if (this.instances.get(key) === inst) this.events.up(service)
    }
  }

  private drop(key: string, inst: Instance): void {
    this.instances.delete(key)
    if (inst.reported) this.events.down(inst.type, inst.labels[0])
  }
}
