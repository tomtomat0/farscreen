/**
 * Pairing procedures. Legacy device verification (AirPlay 1: SRP-2048/SHA-1, AES), HomeKit
 * pair-setup M1-M6 and pair-verify M1-M4, and transient pairing (fixed code 3939, nothing stored).
 * Every procedure checks the receiver's proofs and signatures; mismatches are 'auth-failed'.
 */
import { randomBytes, randomUUID } from 'node:crypto'
import { FarscreenError } from '../../../shared/model.ts'
import {
  HAP_GROUP, LEGACY_GROUP, edPublicKey, edSign, edVerify, hkdf, legacySetupSeal, legacyVerifySeal, namedNonce, open, sameBytes,
  seal, srpClient, x25519, xPublicKey,
} from './crypto.ts'
import { encodeBplist, parsePlist, dictOf } from './plist.ts'
import type { PlistValue } from './plist.ts'
import { TLV, TLV_ERROR, opackName, tlvDecode, tlvEncode } from './tlv8.ts'
import type { Wire, WireResponse } from './wire.ts'

export const TRANSIENT_PIN = '3939'
const PAIR_UA = 'AirPlay/320.20'
const PAIR_TIMEOUT_MS = 8000

export interface LegacyCredential {
  /** 16 upper-case hex characters. */
  clientId: string
  /** 32-byte seed, hex. */
  seed: string
}

export interface HapCredential {
  /** Our Ed25519 seed, hex. */
  ltsk: string
  /** Our pairing identifier (UUID text). */
  pairingId: string
  /** Receiver pairing identifier, hex of its bytes. */
  accessoryId: string
  /** Receiver Ed25519 public key, hex. */
  accessoryLtpk: string
}

/** Thrown when a receiver refuses a kind of pairing (HTTP/RTSP 470 or 403 on transient M1). */
export class PairingRefused extends FarscreenError {
  readonly status: number
  constructor(name: string, status: number) {
    super('auth-required', `${name} asks for a code shown on its screen.`)
    this.status = status
  }
}

function legacyHeaders(contentType: string): Record<string, string> {
  return { 'User-Agent': PAIR_UA, Connection: 'keep-alive', 'Content-Type': contentType }
}

function hapHeaders(hkp: 3 | 4): Record<string, string | number> {
  return { 'User-Agent': PAIR_UA, Connection: 'keep-alive', 'X-Apple-HKP': hkp, 'Content-Type': 'application/octet-stream' }
}

function bodyDict(res: WireResponse, name: string): { [key: string]: PlistValue } {
  try {
    const d = dictOf(parsePlist(res.body))
    if (d) return d
  } catch {
    // fall through
  }
  throw new FarscreenError('rejected', `${name} sent an answer Farscreen does not understand.`)
}

function bytes(v: PlistValue | undefined, len?: number): Buffer | null {
  if (!Buffer.isBuffer(v)) return null
  if (len !== undefined && v.length !== len) return null
  return v
}

// ---- legacy -------------------------------------------------------------------------------------

/** Asks the receiver to show its code. */
export async function pinStart(wire: Wire, hkp?: 3 | 4): Promise<WireResponse> {
  return wire.request('POST', '/pair-pin-start', {
    headers: hkp ? hapHeaders(hkp) : legacyHeaders('application/octet-stream'), timeoutMs: PAIR_TIMEOUT_MS, noDigest: true,
  })
}

export async function legacyPairSetup(wire: Wire, pin: string): Promise<LegacyCredential> {
  const name = wire.name
  const clientId = randomBytes(8).toString('hex').toUpperCase()
  const seed = randomBytes(32)
  const post = (dict: { [key: string]: PlistValue }) =>
    wire.request('POST', '/pair-setup-pin', {
      headers: legacyHeaders('application/x-apple-binary-plist'), body: encodeBplist(dict), timeoutMs: PAIR_TIMEOUT_MS, noDigest: true,
    })
  const r1 = await post({ method: 'pin', user: clientId })
  if (r1.status !== 200) throw new FarscreenError('rejected', `${name} refused to pair (status ${r1.status}).`)
  const d1 = bodyDict(r1, name)
  const B = bytes(d1.pk)
  const salt = bytes(d1.salt, 16)
  if (!B || !salt) throw new FarscreenError('rejected', `${name} sent an incomplete pairing answer.`)
  const srp = srpClient(LEGACY_GROUP, clientId, pin, { legacyK: true })
  let proof
  try {
    proof = srp.finish(salt, B)
  } catch {
    throw new FarscreenError('rejected', `${name} sent an invalid pairing answer.`)
  }
  const r2 = await post({ pk: srp.A, proof: proof.M1 })
  if (r2.status !== 200) throw new FarscreenError('auth-failed', 'The code was not accepted. Try again with the new code.')
  if (!sameBytes(bytes(bodyDict(r2, name).proof) ?? undefined, proof.M2)) {
    throw new FarscreenError('auth-failed', `${name} could not prove its identity.`)
  }
  const { epk, authTag } = legacySetupSeal(proof.K, edPublicKey(seed))
  const r3 = await post({ epk, authTag })
  if (r3.status !== 200) throw new FarscreenError('rejected', `${name} did not finish pairing (status ${r3.status}).`)
  return { clientId, seed: seed.toString('hex') }
}

/** Device verification at the start of a legacy control connection. */
export async function legacyPairVerify(wire: Wire, credential: LegacyCredential): Promise<void> {
  const seed = Buffer.from(credential.seed, 'hex')
  if (seed.length !== 32) throw new FarscreenError('auth-failed', 'The stored pairing is damaged. Pair again.')
  const verifyPub = xPublicKey(seed)
  const post = (body: Buffer) =>
    wire.request('POST', '/pair-verify', { headers: legacyHeaders('application/octet-stream'), body, timeoutMs: PAIR_TIMEOUT_MS, noDigest: true })
  const r1 = await post(Buffer.concat([Buffer.from([1, 0, 0, 0]), verifyPub, edPublicKey(seed)]))
  if (r1.status !== 200 || r1.body.length < 96) {
    throw new FarscreenError('auth-failed', `${wire.name} no longer accepts this computer. Pair again.`)
  }
  const encSig = legacyVerifySeal(seed, verifyPub, r1.body.subarray(0, 32), r1.body.subarray(32, 96))
  const r2 = await post(Buffer.concat([Buffer.from([0, 0, 0, 0]), encSig]))
  if (r2.status !== 200) throw new FarscreenError('auth-failed', `${wire.name} no longer accepts this computer. Pair again.`)
}

// ---- HomeKit ------------------------------------------------------------------------------------

function tlvError(map: Map<number, Buffer>, name: string): void {
  const e = map.get(TLV.error)
  if (!e || e.length === 0) return
  const code = e[0]
  if (code === TLV_ERROR.authentication) throw new FarscreenError('auth-failed', 'The code or password was not accepted.')
  if (code === TLV_ERROR.backoff) {
    const delay = map.get(TLV.retryDelay)
    const seconds = delay && delay.length <= 4 ? delay.readUIntLE(0, delay.length) : 0
    throw new FarscreenError('busy', `${name} asks to wait${seconds ? ` ${seconds} seconds` : ''} before the next try.`)
  }
  if (code === TLV_ERROR.maxTries) throw new FarscreenError('rejected', `${name} refuses more attempts. Restart it, then try again.`)
  if (code === TLV_ERROR.maxPeers) throw new FarscreenError('rejected', `${name} cannot pair with more devices. Remove a paired device on it first.`)
  if (code === TLV_ERROR.unavailable || code === TLV_ERROR.busy) {
    throw new FarscreenError('busy', `${name} is pairing with another device. Try again in a moment.`)
  }
  throw new FarscreenError('rejected', `${name} refused to pair.`)
}

async function hapPost(wire: Wire, path: string, hkp: 3 | 4, items: Array<[number, Buffer]>, state: number): Promise<Map<number, Buffer>> {
  const res = await wire.request('POST', path, { headers: hapHeaders(hkp), body: tlvEncode(items), timeoutMs: PAIR_TIMEOUT_MS, noDigest: true })
  if (res.status === 470 || (res.status === 403 && hkp === 4)) throw new PairingRefused(wire.name, res.status)
  if (res.status !== 200) {
    if (path === '/pair-verify') throw new FarscreenError('auth-failed', `${wire.name} no longer accepts this computer. Pair again.`)
    throw new FarscreenError('rejected', `${wire.name} refused to pair (status ${res.status}).`)
  }
  let map: Map<number, Buffer>
  try {
    map = tlvDecode(res.body)
  } catch {
    throw new FarscreenError('rejected', `${wire.name} sent an answer Farscreen does not understand.`)
  }
  tlvError(map, wire.name)
  const got = map.get(TLV.state)
  if (!got || got.length !== 1 || got[0] !== state) throw new FarscreenError('rejected', `${wire.name} answered out of order while pairing.`)
  return map
}

export interface SetupStart {
  salt: Buffer
  B: Buffer
}

/** M1/M2. `transient` adds the transient flag (HKP 4). */
export async function hapSetupStart(wire: Wire, transient: boolean): Promise<SetupStart> {
  const items: Array<[number, Buffer]> = [[TLV.method, Buffer.from([0])], [TLV.state, Buffer.from([1])]]
  if (transient) items.push([TLV.flags, Buffer.from([0x10])])
  const m2 = await hapPost(wire, '/pair-setup', transient ? 4 : 3, items, 2)
  const salt = m2.get(TLV.salt)
  const B = m2.get(TLV.publicKey)
  if (!salt || salt.length !== 16 || !B || B.length === 0 || B.length > 384) {
    throw new FarscreenError('rejected', `${wire.name} sent an incomplete pairing answer.`)
  }
  return { salt, B }
}

/** M3/M4: proves the code; returns the SRP session key K. */
async function hapSetupProve(wire: Wire, start: SetupStart, code: string, hkp: 3 | 4): Promise<Buffer> {
  const srp = srpClient(HAP_GROUP, 'Pair-Setup', code)
  let proof
  try {
    proof = srp.finish(start.salt, start.B)
  } catch {
    throw new FarscreenError('rejected', `${wire.name} sent an invalid pairing answer.`)
  }
  const m4 = await hapPost(wire, '/pair-setup', hkp, [[TLV.state, Buffer.from([3])], [TLV.publicKey, srp.A], [TLV.proof, proof.M1]], 4)
  if (!sameBytes(m4.get(TLV.proof), proof.M2)) throw new FarscreenError('auth-failed', `${wire.name} could not prove its identity.`)
  return proof.K
}

/** M3-M6 with a code (PIN or password); returns the long-term credential. */
export async function hapSetupFinish(wire: Wire, start: SetupStart, code: string, displayName: string): Promise<HapCredential> {
  const K = await hapSetupProve(wire, start, code, 3)
  const ltsk = randomBytes(32)
  const ltpk = edPublicKey(ltsk)
  const pairingId = Buffer.from(randomUUID(), 'ascii')
  const key = hkdf(K, 'Pair-Setup-Encrypt-Salt', 'Pair-Setup-Encrypt-Info')
  const deviceX = hkdf(K, 'Pair-Setup-Controller-Sign-Salt', 'Pair-Setup-Controller-Sign-Info')
  const signature = edSign(ltsk, Buffer.concat([deviceX, pairingId, ltpk]))
  const sub = tlvEncode([
    [TLV.identifier, pairingId], [TLV.publicKey, ltpk], [TLV.signature, signature], [TLV.name, opackName(displayName)],
  ])
  const m6 = await hapPost(wire, '/pair-setup', 3, [[TLV.state, Buffer.from([5])], [TLV.encryptedData, seal(key, namedNonce('PS-Msg05'), sub)]], 6)
  const enc = m6.get(TLV.encryptedData)
  if (!enc) throw new FarscreenError('rejected', `${wire.name} sent an incomplete pairing answer.`)
  let inner: Map<number, Buffer>
  try {
    inner = tlvDecode(open(key, namedNonce('PS-Msg06'), enc))
  } catch {
    throw new FarscreenError('auth-failed', `${wire.name} could not prove its identity.`)
  }
  const accessoryId = inner.get(TLV.identifier)
  const accessoryLtpk = inner.get(TLV.publicKey)
  const accessorySig = inner.get(TLV.signature)
  const accessoryX = hkdf(K, 'Pair-Setup-Accessory-Sign-Salt', 'Pair-Setup-Accessory-Sign-Info')
  if (!accessoryId || !accessoryLtpk || !accessorySig ||
      !edVerify(accessoryLtpk, Buffer.concat([accessoryX, accessoryId, accessoryLtpk]), accessorySig)) {
    throw new FarscreenError('auth-failed', `${wire.name} could not prove its identity.`)
  }
  return {
    ltsk: ltsk.toString('hex'),
    pairingId: pairingId.toString('ascii'),
    accessoryId: accessoryId.toString('hex'),
    accessoryLtpk: accessoryLtpk.toString('hex'),
  }
}

/** Transient pairing (M1-M4 with code 3939). Returns the 64-byte SRP key used for the channel keys. */
export async function transientPair(wire: Wire): Promise<Buffer> {
  await pinStart(wire, 4).catch(() => undefined)
  const start = await hapSetupStart(wire, true)
  return hapSetupProve(wire, start, TRANSIENT_PIN, 4)
}

/** Pair-verify with stored credentials. Returns the X25519 shared secret for the channel keys. */
export async function hapPairVerify(wire: Wire, credential: HapCredential): Promise<Buffer> {
  const name = wire.name
  const ltsk = Buffer.from(credential.ltsk, 'hex')
  const accessoryLtpk = Buffer.from(credential.accessoryLtpk, 'hex')
  if (ltsk.length !== 32 || accessoryLtpk.length !== 32) throw new FarscreenError('auth-failed', 'The stored pairing is damaged. Pair again.')
  const ePriv = randomBytes(32)
  const ePub = xPublicKey(ePriv)
  const m2 = await hapPost(wire, '/pair-verify', 3, [[TLV.state, Buffer.from([1])], [TLV.publicKey, ePub]], 2)
  const accEPub = m2.get(TLV.publicKey)
  const enc = m2.get(TLV.encryptedData)
  if (!accEPub || accEPub.length !== 32 || !enc) throw new FarscreenError('rejected', `${name} sent an incomplete answer.`)
  const shared = x25519(ePriv, accEPub)
  const key = hkdf(shared, 'Pair-Verify-Encrypt-Salt', 'Pair-Verify-Encrypt-Info')
  let inner: Map<number, Buffer>
  try {
    inner = tlvDecode(open(key, namedNonce('PV-Msg02'), enc))
  } catch {
    throw new FarscreenError('auth-failed', `${name} could not prove its identity. Pair again.`)
  }
  const id = inner.get(TLV.identifier)
  const sig = inner.get(TLV.signature)
  if (!id || !sig || id.toString('hex') !== credential.accessoryId.toLowerCase() ||
      !edVerify(accessoryLtpk, Buffer.concat([accEPub, id, ePub]), sig)) {
    throw new FarscreenError('auth-failed', `${name} could not prove its identity. Pair again.`)
  }
  const pairingId = Buffer.from(credential.pairingId, 'ascii')
  const sub = tlvEncode([[TLV.identifier, pairingId], [TLV.signature, edSign(ltsk, Buffer.concat([ePub, pairingId, accEPub]))]])
  await hapPost(wire, '/pair-verify', 3, [[TLV.state, Buffer.from([3])], [TLV.encryptedData, seal(key, namedNonce('PV-Msg03'), sub)]], 4)
  return shared
}

/** Switches the control connection to the encrypted framing. */
export function encryptControl(wire: Wire, secret: Buffer): void {
  wire.enableEncryption(hkdf(secret, 'Control-Salt', 'Control-Write-Encryption-Key'), hkdf(secret, 'Control-Salt', 'Control-Read-Encryption-Key'))
}

/** Keys of the event channel: opened by us, owned by the receiver, hence read/write swapped. */
export function eventKeys(secret: Buffer): { out: Buffer; in: Buffer } {
  return { out: hkdf(secret, 'Events-Salt', 'Events-Read-Encryption-Key'), in: hkdf(secret, 'Events-Salt', 'Events-Write-Encryption-Key') }
}
