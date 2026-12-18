/** SSDP control point: M-SEARCH on every interface plus a listener for NOTIFY announcements. */
import { createSocket } from 'node:dgram'
import type { Socket } from 'node:dgram'
import { isIP } from 'node:net'
import type { Logger, SsdpDevice } from '../core/types.ts'

const GROUP = '239.255.255.250'
const PORT = 1900
const MAX_HEADERS = 64

export interface SsdpMessage {
  kind: 'alive' | 'byebye'
  /** True for an answer to our search, false for an announcement. */
  searched: boolean
  device: SsdpDevice
  /** CACHE-CONTROL max-age in seconds. */
  maxAgeSec: number
}

/** Parses a search answer or NOTIFY datagram; null for anything else (requests, garbage). */
export function parseSsdp(data: Buffer, address: string): SsdpMessage | null {
  const lines = data.toString('utf8').split(/\r?\n/)
  const first = lines[0].trim()
  const answer = /^HTTP\/1\.[01] 200\b/i.test(first)
  if (!answer && !/^NOTIFY \* HTTP\/1\.[01]$/i.test(first)) return null
  const headers: Record<string, string> = {}
  for (const line of lines.slice(1, MAX_HEADERS + 1)) {
    if (line === '') break
    const colon = line.indexOf(':')
    if (colon <= 0) continue
    const key = line.slice(0, colon).trim().toLowerCase()
    if (key !== '__proto__' && !Object.hasOwn(headers, key)) headers[key] = line.slice(colon + 1).trim()
  }
  const usn = headers.usn ?? ''
  const target = headers[answer ? 'st' : 'nt'] ?? ''
  const nts = (headers.nts ?? '').toLowerCase()
  if (!usn || !target) return null
  const byebye = !answer && nts === 'ssdp:byebye'
  if (!answer && !byebye && nts !== 'ssdp:alive') return null
  const location = headers.location ?? ''
  if (!byebye && !validLocation(location)) return null
  const age = Number(/max-age\s*=\s*"?(\d+)/i.exec(headers['cache-control'] ?? '')?.[1] ?? 1800)
  return {
    kind: byebye ? 'byebye' : 'alive',
    searched: answer,
    device: { address, location, target, usn, server: headers.server ?? '', headers },
    maxAgeSec: Math.min(Math.max(age, 60), 86400),
  }
}

/** Only literal, non-loopback http addresses: an announcement must not make us call anything else. */
function validLocation(location: string): boolean {
  let url: URL
  try {
    url = new URL(location)
  } catch {
    return false
  }
  const host = url.hostname.replace(/^\[|\]$/g, '')
  return url.protocol === 'http:' && isIP(host) !== 0 && !host.startsWith('127.') && host !== '::1' && host !== '0.0.0.0'
}

/** Part of the USN that identifies the device (`uuid:…`). */
export function usnDevice(usn: string): string {
  return usn.split('::')[0].toLowerCase()
}

export class SsdpClient {
  private readonly log: Logger
  private readonly onMessage: (message: SsdpMessage) => void
  private searchers: Socket[] = []
  private listener: Socket | null = null
  private targets: string[] = []
  private timers = new Set<ReturnType<typeof setTimeout>>()

  constructor(log: Logger, onMessage: (message: SsdpMessage) => void) {
    this.log = log.child('ssdp')
    this.onMessage = onMessage
  }

  setTargets(targets: string[]): void {
    this.targets = targets
  }

  start(interfaces: string[]): void {
    this.stop()
    for (const iface of interfaces) {
      const socket = this.open(iface, false, () => {
        socket.setMulticastTTL(4)
        socket.setMulticastInterface(iface)
      }, () => {
        this.searchers = this.searchers.filter(s => s !== socket)
      })
      this.searchers.push(socket)
      socket.bind({ port: 0, address: iface })
      socket.unref()
    }
    if (interfaces.length === 0) return
    const listener = this.open('port 1900', true, () => {
      for (const iface of interfaces) {
        try {
          listener.addMembership(GROUP, iface)
        } catch (err) {
          this.log.debug(`no SSDP announcements on ${iface}`, err)
        }
      }
    }, () => {
      // Port taken: devices are still found by searching.
      if (this.listener === listener) this.listener = null
    })
    this.listener = listener
    listener.bind({ port: PORT, address: '0.0.0.0', exclusive: false })
    listener.unref()
  }

  stop(): void {
    for (const t of this.timers) clearTimeout(t)
    this.timers.clear()
    for (const s of this.searchers) close(s)
    this.searchers = []
    if (this.listener) close(this.listener)
    this.listener = null
  }

  /** Sends every search twice, because UDP gets lost. Answers arrive within about two seconds. */
  search(): void {
    for (const wait of [0, 700]) {
      const timer = setTimeout(() => {
        this.timers.delete(timer)
        for (const socket of this.searchers) {
          for (const target of this.targets) {
            const request =
              `M-SEARCH * HTTP/1.1\r\nHOST: ${GROUP}:${PORT}\r\nMAN: "ssdp:discover"\r\nMX: 2\r\nST: ${target}\r\n` +
              'USER-AGENT: Windows/10 UPnP/1.1 Farscreen/1\r\n\r\n'
            try {
              socket.send(request, PORT, GROUP, () => undefined)
            } catch {
              // closed meanwhile
            }
          }
        }
      }, wait)
      timer.unref()
      this.timers.add(timer)
    }
  }

  private open(label: string, shared: boolean, onListening: () => void, onError: () => void): Socket {
    const socket = createSocket({ type: 'udp4', reuseAddr: shared })
    socket.on('error', err => {
      this.log.debug(`${label}: ${err.message}`)
      close(socket)
      onError()
    })
    socket.on('listening', () => {
      try {
        onListening()
      } catch (err) {
        this.log.debug(`${label}: multicast is not available`, err)
      }
    })
    socket.on('message', (data, from) => {
      const message = parseSsdp(data, from.address)
      if (message) this.onMessage(message)
    })
    return socket
  }
}

function close(socket: Socket): void {
  try {
    socket.close()
  } catch {
    // already closed
  }
}
