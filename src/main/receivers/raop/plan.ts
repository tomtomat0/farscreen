/**
 * What kind of RAOP session a receiver accepts, judged from its _raop._tcp TXT record.
 * Follows owntone's device table and pyatv's AirPlay 2 detection.
 */
import type { RaopClient } from '../../core/wiring.ts'

export interface RaopPlan {
  crypto: 'clear' | 'rsa'
  codec: 'alac' | 'l16'
  needsPassword: boolean
  /** Send POST /auth-setup before ANNOUNCE. */
  authSetup: boolean
  /** The receiver lists et=4 (MFi): a 403 on ANNOUNCE may be cured by auth-setup. */
  mfi: boolean
  /** First-generation AirPort Express wants upper-case hex in digest answers. */
  digestUppercase: boolean
}

export type PlanResult =
  | { ok: true; plan: RaopPlan }
  | { ok: false; reason: string; needs: 'pairing' | 'unsupported' }

/** `0xLOW[,0xHIGH]` feature bits -> 64-bit value (0 when malformed). */
export function parseFeatures(s: string | undefined): bigint {
  const m = /^\s*0x([0-9a-f]{1,8})(?:\s*,\s*0x([0-9a-f]{1,8}))?\s*$/i.exec(s ?? '')
  if (!m) return 0n
  const low = BigInt('0x' + m[1])
  const high = m[2] ? BigInt('0x' + m[2]) : 0n
  return (high << 32n) | low
}

const list = (v: string | undefined): string[] =>
  (v ?? '').split(',').map(x => x.trim()).filter(Boolean)

const numberOr = (v: string | undefined, fallback: number): number => {
  const n = Number((v ?? '').trim())
  return v === undefined || v.trim() === '' || !Number.isFinite(n) ? fallback : n
}

export function planFor(txtIn: Record<string, string>): PlanResult {
  const txt: Record<string, string> = {}
  for (const [k, v] of Object.entries(txtIn)) txt[k.toLowerCase()] = String(v)
  const et = list(txt.et)
  const cn = list(txt.cn)
  const sfRaw = (txt.sf ?? txt.flags ?? '0').trim()
  const sf = Number.parseInt(sfRaw.replace(/^0x/i, ''), 16) || 0
  const ft = parseFeatures(txt.ft ?? txt.features)
  const am = txt.am
  const model = am ?? ''
  const airplay2 = (ft & (1n << 38n)) !== 0n || (ft & (1n << 48n)) !== 0n

  const unsupported = (reason: string): PlanResult => ({ ok: false, reason, needs: 'unsupported' })

  if (txt.tp !== undefined && !txt.tp.toUpperCase().includes('UDP')) {
    return unsupported('This speaker only accepts an older AirPlay transport that Farscreen does not support.')
  }
  if (numberOr(txt.sr, 44100) !== 44100 || numberOr(txt.ss, 16) !== 16 || numberOr(txt.ch, 2) !== 2) {
    return unsupported('This speaker asks for an audio format Farscreen cannot send.')
  }
  if (cn.length > 0 && !cn.includes('0') && !cn.includes('1')) {
    return unsupported('This speaker only accepts compressed AAC audio, which Farscreen cannot send.')
  }
  if (et.length > 0 && !et.some(e => e === '0' || e === '1' || e === '4')) {
    return unsupported('This device only accepts FairPlay-protected audio, which Farscreen does not support.')
  }
  if (model.startsWith('AudioAccessory') || (model.startsWith('AppleTV') && airplay2)) {
    return {
      ok: false,
      needs: 'pairing',
      reason: 'This device only accepts AirPlay 2 with HomeKit pairing, which Farscreen does not support yet.',
    }
  }
  if (sf & 0x208) {
    return {
      ok: false,
      needs: 'pairing',
      reason: 'This device asks for on-screen code pairing, which Farscreen does not support for AirPlay audio yet.',
    }
  }

  const rsa = am === undefined || model.startsWith('AirPort4') || (et.includes('1') && (!et.includes('0') || txt.ek === '1'))
  const mfi = et.includes('4')
  return {
    ok: true,
    plan: {
      crypto: rsa ? 'rsa' : 'clear',
      codec: cn.length > 0 && !cn.includes('1') && cn.includes('0') ? 'l16' : 'alac',
      needsPassword: (txt.pw ?? 'false').trim().toLowerCase() === 'true' || (sf & 0x80) !== 0,
      authSetup: (mfi && model.startsWith('AirPort')) || (et.length === 1 && et[0] === '4'),
      mfi,
      digestUppercase: am === undefined,
    },
  }
}

export const canStream: RaopClient['canStream'] = txt => {
  const r = planFor(txt)
  if (!r.ok) return r
  if (r.plan.needsPassword) return { ok: false, needs: 'password', reason: 'This speaker is protected by a password.' }
  return { ok: true }
}
