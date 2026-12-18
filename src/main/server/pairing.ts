/**
 * Pairing secrets of the phone remote: the long key in the QR code, the short code typed by hand,
 * and the keys issued to phones that paired.
 *
 * The long key and issued keys carry 144 bits, so guessing them is hopeless and they are never
 * throttled (a phone with an outdated key must not lock its owner out of typing the code). The
 * six-digit code is guessable, hence: lock-out per address, lock-out for everybody after too many
 * failures, and a fresh code after a few wrong attempts and after every use. On top of that, codes
 * are taken only while code entry is open: while the pairing card is shown on this computer and
 * for a while after (whoever can see the code is about to type it). The QR key always works.
 *
 * Nothing in the plain settings file grants access: issued keys are stored as hashes and the long
 * key (which must stay readable for the QR code) is sealed like receiver passwords.
 */
import { createHash } from 'node:crypto'
import { randomCode, randomId, safeEqual } from '../core/ids.ts'
import type { Store } from '../core/types.ts'

/** Where older versions kept the long key in plain text. */
const KEY_PAIRING_PLAIN = 'remote.pairingKey'
/** Sealed slot for the long key; no receiver id looks like this. */
export const PAIRING_CREDENTIAL = 'farscreen.remote.pairing'
const KEY_ISSUED = 'remote.issuedKeys'
const MAX_ISSUED = 20
const MAX_TRACKED_ADDRESSES = 500

/** Issued keys are stored as hashes: a copied settings file does not grant access. */
interface IssuedKey {
  hash: string
  name: string
  lastUsed: number
}

export interface PairingLimits {
  /** Wrong codes from one address before it is locked out. */
  perAddress: number
  addressLockMs: number
  /** Wrong codes from anybody before code entry is closed for everybody. */
  global: number
  globalLockMs: number
  maxLockMs: number
  /** Wrong codes before the code changes. */
  rotateAfter: number
  /** Failures are forgotten after this quiet time, counted from the end of the last lock-out. */
  forgetMs: number
  /** Code entry stays open this long after the pairing card was hidden. */
  codeEntryGraceMs: number
}

export const DEFAULT_PAIRING_LIMITS: PairingLimits = {
  perAddress: 5,
  addressLockMs: 60_000,
  global: 20,
  globalLockMs: 5 * 60_000,
  maxLockMs: 60 * 60_000,
  rotateAfter: 5,
  forgetMs: 24 * 60 * 60_000,
  codeEntryGraceMs: 10 * 60_000,
}

interface Attempts {
  failures: number
  lockedUntil: number
  /** Number of lock-outs so far; each one doubles the next. */
  locks: number
  lastFailure: number
}

export type CodeResult = { ok: true } | { ok: false; reason: 'wrong' | 'locked' | 'closed'; retryInMs: number }

const hashKey = (key: string): string => createHash('sha256').update(key).digest('base64url')
const fresh = (): Attempts => ({ failures: 0, lockedUntil: 0, locks: 0, lastFailure: 0 })

export class Pairing {
  private readonly store: Store
  private readonly limits: PairingLimits
  private readonly now: () => number
  private key: string
  private currentCode = randomCode(6)
  private issued: IssuedKey[]
  private readonly byAddress = new Map<string, Attempts>()
  private everybody = fresh()
  private sinceRotation = 0
  /** Code entry is open while this is true, and until `entryUntil` after it was closed. */
  private entryOpen = false
  private entryUntil = 0

  constructor(store: Store, limits: Partial<PairingLimits> = {}, now: () => number = Date.now) {
    this.store = store
    this.limits = { ...DEFAULT_PAIRING_LIMITS, ...limits }
    this.now = now
    const sealed = store.getCredential(PAIRING_CREDENTIAL)?.password
    const plain = store.getValue<unknown>(KEY_PAIRING_PLAIN, null)
    const key = sealed ?? plain
    this.key = typeof key === 'string' && key.length >= 20 ? key : this.newKey()
    if (plain !== null) {
      if (sealed === undefined && this.key === plain) this.store.setCredential(PAIRING_CREDENTIAL, { password: plain })
      this.store.setValue(KEY_PAIRING_PLAIN, undefined)
    }
    const issued = store.getValue<unknown>(KEY_ISSUED, [])
    this.issued = Array.isArray(issued)
      ? issued.filter((k): k is IssuedKey => typeof k?.hash === 'string' && typeof k?.lastUsed === 'number')
      : []
  }

  get pairingKey(): string {
    return this.key
  }

  get code(): string {
    return this.currentCode
  }

  isPairingKey(key: string): boolean {
    return safeEqual(key, this.key)
  }

  isIssuedKey(key: string): boolean {
    return this.findIssued(key) !== undefined
  }

  /** New key for a phone that just paired. The least recently used one makes room. */
  issue(name: string): string {
    const key = randomId(18)
    this.issued.push({ hash: hashKey(key), name, lastUsed: this.now() })
    this.issued.sort((a, b) => b.lastUsed - a.lastUsed)
    this.issued.length = Math.min(this.issued.length, MAX_ISSUED)
    this.store.setValue(KEY_ISSUED, this.issued)
    return key
  }

  touch(key: string): void {
    const entry = this.findIssued(key)
    if (!entry) return
    entry.lastUsed = this.now()
    this.store.setValue(KEY_ISSUED, this.issued)
  }

  /** The pairing card is shown (true) or was hidden (false: entry stays open for the grace time). */
  setCodeEntryOpen(open: boolean): void {
    if (open === this.entryOpen) return
    this.entryOpen = open
    this.entryUntil = open ? 0 : this.now() + this.limits.codeEntryGraceMs
  }

  get codeEntryOpen(): boolean {
    return this.entryOpen || this.now() < this.entryUntil
  }

  tryCode(code: string, address: string): CodeResult {
    const now = this.now()
    // Nobody was shown a code: refused before it counts as a guess (and cannot lock anyone out).
    if (!this.codeEntryOpen) return { ok: false, reason: 'closed', retryInMs: 0 }
    const mine = this.attempts(address, now)
    if (this.forgotten(this.everybody, now)) this.everybody = fresh()
    const lockedUntil = Math.max(mine.lockedUntil, this.everybody.lockedUntil)
    if (lockedUntil > now) return { ok: false, reason: 'locked', retryInMs: lockedUntil - now }

    if (safeEqual(code, this.currentCode)) {
      this.byAddress.delete(address)
      this.rotateCode()
      return { ok: true }
    }
    this.fail(mine, now, this.limits.perAddress, this.limits.addressLockMs)
    this.fail(this.everybody, now, this.limits.global, this.limits.globalLockMs)
    if (++this.sinceRotation >= this.limits.rotateAfter) this.rotateCode()
    const wait = Math.max(mine.lockedUntil, this.everybody.lockedUntil) - now
    return { ok: false, reason: wait > 0 ? 'locked' : 'wrong', retryInMs: Math.max(0, wait) }
  }

  /** New key and code, every issued key revoked. Lock-outs stay in force. */
  reset(): void {
    this.key = this.newKey()
    this.issued = []
    this.store.setValue(KEY_ISSUED, this.issued)
    this.rotateCode()
  }

  private rotateCode(): void {
    const previous = this.currentCode
    while (this.currentCode === previous) this.currentCode = randomCode(6)
    this.sinceRotation = 0
  }

  private newKey(): string {
    const key = randomId(18)
    this.store.setCredential(PAIRING_CREDENTIAL, { password: key })
    return key
  }

  /** Quiet for long enough since the last failure and since the end of the last lock-out. */
  private forgotten(a: Attempts, now: number): boolean {
    return now - Math.max(a.lastFailure, a.lockedUntil) > this.limits.forgetMs
  }

  private findIssued(key: string): IssuedKey | undefined {
    const hash = hashKey(key)
    return this.issued.find(k => safeEqual(k.hash, hash))
  }

  private attempts(address: string, now: number): Attempts {
    for (const [a, entry] of this.byAddress) {
      if (this.forgotten(entry, now)) this.byAddress.delete(a)
    }
    let entry = this.byAddress.get(address)
    if (!entry) {
      if (this.byAddress.size >= MAX_TRACKED_ADDRESSES) {
        // Dropping the oldest is safe: the lock for everybody has tripped long before.
        const oldest = this.byAddress.keys().next().value
        if (oldest !== undefined) this.byAddress.delete(oldest)
      }
      entry = fresh()
      this.byAddress.set(address, entry)
    }
    return entry
  }

  private fail(a: Attempts, now: number, limit: number, lockMs: number): void {
    a.lastFailure = now
    if (++a.failures < limit) return
    a.failures = 0
    a.lockedUntil = now + Math.min(this.limits.maxLockMs, lockMs * 2 ** a.locks)
    a.locks = Math.min(a.locks + 1, 20)
  }
}
