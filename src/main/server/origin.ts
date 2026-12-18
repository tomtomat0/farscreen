/**
 * Address and header checks that keep other web sites from talking to the local server.
 *
 * A browser on this network could be lured to a page whose host name resolves to our address
 * ("DNS rebinding"). Such requests carry that name in the Host header, so control endpoints only
 * accept IP literals and localhost there, and WebSocket upgrades must come from our own pages.
 */
import { isIPv4, isIPv6 } from 'node:net'

/** Strips the IPv4-mapped prefix, brackets and zone of an address as Node reports it. */
export function normalizeAddress(address: string | undefined | null): string {
  let a = (address ?? '').trim()
  if (a.startsWith('[') && a.endsWith(']')) a = a.slice(1, -1)
  const zone = a.indexOf('%')
  if (zone >= 0) a = a.slice(0, zone)
  const mapped = /^::ffff:(\d+\.\d+\.\d+\.\d+)$/i.exec(a)
  return mapped ? mapped[1]! : a
}

export function isLoopbackAddress(address: string | undefined | null): boolean {
  const a = normalizeAddress(address)
  return a === '::1' || (isIPv4(a) && a.startsWith('127.')) || a === 'localhost'
}

/** Splits `host[:port]`; null when it is not a plain authority. */
export function parseHost(header: string | undefined): { host: string; port: string } | null {
  if (!header || header.length > 255) return null
  const m = /^(\[[0-9a-f:.]+\]|[a-z0-9._-]+)(?::(\d{1,5}))?$/i.exec(header.trim())
  return m ? { host: m[1]!.toLowerCase(), port: m[2] ?? '80' } : null
}

/** True when the Host header names an IP literal or localhost. */
export function isTrustedHost(header: string | undefined): boolean {
  const parsed = parseHost(header)
  if (!parsed) return false
  if (parsed.host === 'localhost') return true
  return parsed.host.startsWith('[') ? isIPv6(parsed.host.slice(1, -1)) : isIPv4(parsed.host)
}

/**
 * True when a WebSocket upgrade comes from a page this server delivered: same scheme, host and
 * port as the Host header. Clients that are not browsers send no Origin and are accepted.
 */
export function isAllowedOrigin(origin: string | undefined, hostHeader: string | undefined): boolean {
  if (!isTrustedHost(hostHeader)) return false
  if (origin === undefined) return true
  const m = /^http:\/\/([^/]+)$/i.exec(origin.trim())
  if (!m) return false // 'null', https, extensions, …
  const a = parseHost(m[1])
  const b = parseHost(hostHeader)
  return !!a && !!b && a.host === b.host && a.port === b.port
}
