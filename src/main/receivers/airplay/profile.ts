/**
 * What an AirPlay device can do and what it needs, judged from its advertisements
 * (_airplay._tcp and _raop._tcp TXT records, merged per device).
 *
 * Receiver.meta of AirPlay receivers:
 *   deviceId     12 upper-case hex digits (MAC-like device id)
 *   airplayPort  port of _airplay._tcp (absent for audio-only devices)
 *   airplayTxt   JSON of its TXT record
 *   raopPort     port of _raop._tcp (absent when there is none)
 *   raopTxt      JSON of its TXT record
 */
import type { ReceiverAuth } from '../../../shared/model.ts'

export function parseFeatures(text: string | undefined): bigint {
  const m = /^0x([0-9a-f]{1,8})(?:,0x([0-9a-f]{1,8}))?$/i.exec((text ?? '').trim())
  if (!m) {
    // Some devices write a plain decimal number.
    return /^\d{1,20}$/.test((text ?? '').trim()) ? BigInt(text!.trim()) & (2n ** 64n - 1n) : 0n
  }
  return (BigInt('0x' + (m[2] ?? '0')) << 32n) | BigInt('0x' + m[1])
}

export const hasBit = (f: bigint, bit: number): boolean => ((f >> BigInt(bit)) & 1n) === 1n

export function parseFlags(text: string | undefined): number {
  const t = (text ?? '').trim()
  if (/^0x[0-9a-f]{1,8}$/i.test(t)) return parseInt(t.slice(2), 16)
  if (/^\d{1,10}$/.test(t)) return Number(t) >>> 0
  return 0
}

const truthy = (v: string | undefined): boolean => v !== undefined && /^(1|true|yes)$/i.test(v.trim())

/** Device id as 12 upper-case hex digits, or null. */
export function normalizeDeviceId(text: string | undefined): string | null {
  const hex = (text ?? '').replace(/[^0-9a-f]/gi, '').toUpperCase()
  return hex.length >= 12 && hex.length <= 16 ? hex : null
}

export const FLAG = {
  pinRequired: 0x8,
  passwordRequired: 0x80,
  oneTimePairing: 0x200,
  sessionActive: 0x20000,
} as const

export type AuthMode =
  | 'none'
  | 'digest'
  | 'legacy-pin'
  | 'hap-pin'
  | 'hap-password'
  | 'unsupported'

export interface Profile {
  features: bigint
  flags: number
  model: string
  isAirPlay2: boolean
  /** The _airplay._tcp service exists (URL playback, photos). */
  hasAirplay: boolean
  videoV1: boolean
  videoV2: boolean
  photo: boolean
  hls: boolean
  transientOk: boolean
  /**
   * Try transient pairing (no code) before asking for a PIN. Such devices still report auth 'pin'
   * so that a refusal (470) can be answered with PIN pairing by the session.
   */
  transientFirst: boolean
  /** Fresh on-screen code for every session: stored pairing is not honoured. */
  pinEveryTime: boolean
  auth: AuthMode
  /** Reason the device cannot be used at all. */
  excluded: string | null
  /** RAOP endpoint for live audio, if any. */
  raop: { port: number; txt: Record<string, string> } | null
}

function json(text: string | undefined): Record<string, string> {
  if (!text) return {}
  try {
    const v = JSON.parse(text) as unknown
    if (v && typeof v === 'object' && !Array.isArray(v)) {
      return Object.fromEntries(Object.entries(v as Record<string, unknown>).filter(([, x]) => typeof x === 'string')) as Record<string, string>
    }
  } catch {
    // ignore
  }
  return {}
}

export function profileOf(meta: Record<string, string>): Profile {
  const ap = json(meta.airplayTxt)
  const ra = json(meta.raopTxt)
  const hasAirplay = Number(meta.airplayPort) > 0
  const features = parseFeatures(ap.features ?? ap.ft ?? ra.ft ?? ra.features)
  const flags = parseFlags(ap.flags ?? ap.sf ?? ra.sf ?? ra.flags)
  const model = ap.model ?? ra.am ?? ''
  const isAirPlay2 = hasBit(features, 38) || hasBit(features, 48)
  const videoV1 = hasAirplay && hasBit(features, 0)
  const videoV2 = hasAirplay && hasBit(features, 49)
  const transientOk = hasBit(features, 43) || hasBit(features, 48)
  const password = truthy(ap.pw) || truthy(ra.pw) || (flags & FLAG.passwordRequired) !== 0
  const pinFlags = (flags & (FLAG.pinRequired | FLAG.oneTimePairing)) !== 0
  const raopPort = Number(meta.raopPort) || (hasAirplay && hasBit(features, 30) ? Number(meta.airplayPort) : 0)
  // Without a _raop._tcp record the _airplay._tcp one stands in. The RAOP planner recognises Apple's
  // AirPlay 2-only devices by 'am', which that record calls 'model': carry it over for them (only:
  // for other devices a known 'am' would also change the encryption the planner picks).
  const appleAp2 = /^(AudioAccessory|AppleTV)/.test(ap.model ?? '') && ap.am === undefined
  const raopTxt = Object.keys(ra).length ? ra : appleAp2 ? { ...ap, am: ap.model! } : ap
  const raop = raopPort > 0 ? { port: raopPort, txt: raopTxt } : null

  let excluded: string | null = null
  if (ap.acl === '1') excluded = 'Its owner allows only members of their Home to use it.'
  else if (ap.act === '2') excluded = 'It accepts only its owner\'s own devices.'
  else if (/^Mac\d+,\d+$/.test(model)) excluded = 'Macs used as AirPlay receivers are not supported.'
  else if (!videoV1 && !videoV2 && !(hasAirplay && hasBit(features, 1)) && !raop) excluded = 'It offers nothing Farscreen can send.'

  let auth: AuthMode
  if (excluded) auth = 'unsupported'
  else if (!hasAirplay) auth = 'none' // audio only: the RAOP client decides
  else if (!isAirPlay2) auth = password ? 'digest' : pinFlags ? 'legacy-pin' : 'none'
  else if (password) auth = 'hap-password'
  else auth = 'hap-pin'

  return {
    features, flags, model, isAirPlay2, hasAirplay, videoV1, videoV2,
    photo: hasAirplay && hasBit(features, 1),
    hls: hasAirplay && (isAirPlay2 || hasBit(features, 4)),
    transientOk,
    transientFirst: isAirPlay2 && transientOk && !pinFlags && !password,
    pinEveryTime: (flags & FLAG.pinRequired) !== 0,
    auth, excluded, raop,
  }
}

export function receiverAuth(mode: AuthMode): ReceiverAuth {
  switch (mode) {
    case 'digest':
    case 'hap-password':
      return 'password'
    case 'legacy-pin':
    case 'hap-pin':
      return 'pin'
    case 'unsupported':
      return 'unsupported'
    default:
      return 'none'
  }
}
