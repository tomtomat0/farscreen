/**
 * Best-effort firewall check: reads (never changes) the inbound rules Windows Firewall has for our
 * executable and the category of the networks in use. No elevation.
 */
import { psQuote } from './powershell.ts'

export type FirewallVerdict = 'blocked' | 'allowed' | 'undecided'

export interface FirewallFacts {
  /** Connection profiles: category Public | Private | DomainAuthenticated, connectivity of IPv4. */
  networks: Array<{ category: string; ipv4: string }>
  /** Windows Firewall profiles: Domain | Private | Public and whether they are on. */
  profiles: Array<{ name: string; enabled: boolean }>
  /** Enabled inbound rules for the program: action Allow | Block, profile list (Any, Domain, Private, Public). */
  rules: Array<{ action: string; profile: string }>
}

export function firewallScript(exePath: string): string {
  const exe = psQuote(exePath)
  return `
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$exe = ${exe}
$nets = @(Get-NetConnectionProfile | ForEach-Object { [pscustomobject]@{ category = "$($_.NetworkCategory)"; ipv4 = "$($_.IPv4Connectivity)" } })
$profiles = @(Get-NetFirewallProfile | ForEach-Object { [pscustomobject]@{ name = "$($_.Name)"; enabled = ("$($_.Enabled)" -eq 'True') } })
$filters = @(Get-NetFirewallApplicationFilter -Program $exe)
if ($filters.Count -eq 0) { $filters = @(Get-NetFirewallApplicationFilter | Where-Object { $_.Program -ieq $exe }) }
$rules = @($filters | Get-NetFirewallRule | Where-Object { "$($_.Direction)" -eq 'Inbound' -and "$($_.Enabled)" -eq 'True' } |
  ForEach-Object { [pscustomobject]@{ action = "$($_.Action)"; profile = "$($_.Profile)" } })
[pscustomobject]@{ networks = $nets; profiles = $profiles; rules = $rules } | ConvertTo-Json -Depth 3 -Compress
`
}

const asArray = (v: unknown): unknown[] => (Array.isArray(v) ? v : v == null ? [] : [v])
const field = (o: unknown, k: string): string => {
  const v = o && typeof o === 'object' ? (o as Record<string, unknown>)[k] : undefined
  return typeof v === 'string' ? v.slice(0, 128) : ''
}

export function parseFirewallFacts(raw: unknown): FirewallFacts | null {
  if (!raw || typeof raw !== 'object') return null
  const o = raw as Record<string, unknown>
  return {
    networks: asArray(o.networks).slice(0, 32).map(n => ({ category: field(n, 'category'), ipv4: field(n, 'ipv4') })),
    profiles: asArray(o.profiles)
      .slice(0, 8)
      .map(p => ({ name: field(p, 'name'), enabled: !!(p && typeof p === 'object' && (p as Record<string, unknown>).enabled === true) })),
    rules: asArray(o.rules).slice(0, 256).map(r => ({ action: field(r, 'action'), profile: field(r, 'profile') })),
  }
}

const profileOf = (category: string): string => (/^domain/i.test(category) ? 'Domain' : /^private/i.test(category) ? 'Private' : 'Public')

const covers = (ruleProfile: string, profile: string): boolean => {
  const parts = ruleProfile.split(/[,\s]+/).map(p => p.toLowerCase())
  return parts.includes('any') || parts.includes(profile.toLowerCase())
}

/**
 * Block beats allow (that is how Windows Firewall evaluates rules). Only networks with
 * connectivity count; virtual adapters without a network are ignored when a real one exists.
 */
export function firewallVerdict(facts: FirewallFacts): FirewallVerdict {
  const connected = facts.networks.filter(n => /internet|localnetwork/i.test(n.ipv4))
  const nets = connected.length > 0 ? connected : facts.networks
  if (nets.length === 0) return 'undecided'
  const used = [...new Set(nets.map(n => profileOf(n.category)))]
  const enabled = used.filter(p => facts.profiles.find(f => f.name.toLowerCase() === p.toLowerCase())?.enabled ?? true)
  if (enabled.length === 0) return 'allowed'
  const blocks = facts.rules.filter(r => /^block$/i.test(r.action))
  const allows = facts.rules.filter(r => /^allow$/i.test(r.action))
  if (enabled.some(p => blocks.some(r => covers(r.profile, p)))) return 'blocked'
  if (enabled.every(p => allows.some(r => covers(r.profile, p)))) return 'allowed'
  return 'undecided'
}
