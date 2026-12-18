/**
 * Persistent store: one JSON file in the user data folder, written atomically and debounced.
 * Credentials are encrypted through an Encryptor; without one they stay in memory for this run only.
 */
import { mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import type { SafeStorage } from 'electron'
import { DEFAULT_SETTINGS } from '../../shared/model.ts'
import type { Receiver, Settings } from '../../shared/model.ts'
import { Emitter } from '../core/emitter.ts'
import type { Logger, PinnedReceiver, Store, StoredCredential, StoreEvents } from '../core/types.ts'
import type { CreateStore } from '../core/wiring.ts'
import { applySettings, changedKeys, normaliseSettings } from './settings.ts'

export interface Encryptor {
  available(): boolean
  encrypt(plain: string): Buffer
  decrypt(data: Buffer): string
}

export interface JsonStoreOptions {
  file: string
  log: Logger
  defaultDeviceName: string
  encryptor: Encryptor
  /** Delay between a change and the write. */
  debounceMs?: number
}

const FILE_VERSION = 1
const RETRY_MS = 5000

/**
 * Settings a reset leaves alone: a new port stops all sending and moves the addresses other
 * devices use, switching the remote back on would let paired phones in again, and start at
 * sign-in is a Windows entry rather than a preference.
 */
export const KEPT_ON_RESET = ['serverPort', 'remoteEnabled', 'launchAtLogin'] as const satisfies ReadonlyArray<keyof Settings>

interface FileShape {
  version: number
  settings: Partial<Settings>
  /** receiver id -> base64 of the encrypted JSON credential */
  credentials: Record<string, string>
  pinned: PinnedReceiver[]
  values: Record<string, unknown>
}

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v)

const clone = <T>(value: T): T => (value === undefined ? value : (structuredClone(value) as T))

function isReceiver(v: unknown): v is Receiver {
  return (
    isObject(v) && typeof v.id === 'string' && typeof v.family === 'string' && typeof v.name === 'string' &&
    typeof v.host === 'string' && typeof v.port === 'number' && isObject(v.capabilities) && isObject(v.meta)
  )
}

function readPinned(raw: unknown): PinnedReceiver[] {
  if (!Array.isArray(raw)) return []
  return raw
    .filter((p): p is Record<string, unknown> => isObject(p) && typeof p.address === 'string' && p.address !== '')
    .map(p => ({ address: p.address as string, receivers: Array.isArray(p.receivers) ? p.receivers.filter(isReceiver) : [] }))
}

function readCredential(raw: unknown): StoredCredential | null {
  if (!isObject(raw)) return null
  const credential: StoredCredential = {}
  if (typeof raw.password === 'string') credential.password = raw.password
  if (isObject(raw.pairing)) {
    credential.pairing = Object.fromEntries(Object.entries(raw.pairing).filter((e): e is [string, string] => typeof e[1] === 'string'))
  }
  return credential
}

export class JsonStore extends Emitter<StoreEvents> implements Store {
  private readonly file: string
  private readonly log: Logger
  private readonly defaultDeviceName: string
  private readonly encryptor: Encryptor
  private readonly debounceMs: number
  private current: Settings = { ...DEFAULT_SETTINGS }
  /** Encrypted blobs as stored. Kept even when they cannot be decrypted right now. */
  private sealed = new Map<string, string>()
  private open = new Map<string, StoredCredential>()
  private pinned: PinnedReceiver[] = []
  private values: Record<string, unknown> = {}
  private timer: ReturnType<typeof setTimeout> | null = null
  private dirty = false
  private warnedPlain = false

  constructor(options: JsonStoreOptions) {
    super()
    this.file = options.file
    this.log = options.log.child('store')
    this.defaultDeviceName = options.defaultDeviceName.trim() || 'Computer'
    this.encryptor = options.encryptor
    this.debounceMs = options.debounceMs ?? 300
    this.load()
  }

  get settings(): Settings {
    return { ...this.current }
  }

  updateSettings(patch: Partial<Settings>): void {
    this.replaceSettings(applySettings(this.current, patch))
  }

  resetSettings(): void {
    const kept = Object.fromEntries(KEPT_ON_RESET.map(key => [key, this.current[key]]))
    this.replaceSettings({ ...DEFAULT_SETTINGS, ...kept })
  }

  getCredential(receiverId: string): StoredCredential | null {
    const known = this.open.get(receiverId)
    if (known) return clone(known)
    const sealed = this.sealed.get(receiverId)
    if (!sealed) return null
    try {
      if (!this.encryptor.available()) return null
      const credential = readCredential(JSON.parse(this.encryptor.decrypt(Buffer.from(sealed, 'base64'))))
      if (credential) this.open.set(receiverId, credential)
      return clone(credential)
    } catch (err) {
      this.log.warn(`stored credential for ${receiverId} cannot be read`, err)
      return null
    }
  }

  setCredential(receiverId: string, credential: StoredCredential | null): void {
    this.sealed.delete(receiverId)
    if (credential) {
      this.open.set(receiverId, clone(credential))
      this.seal(receiverId, credential)
    } else {
      this.open.delete(receiverId)
    }
    this.touch()
  }

  getPinned(): PinnedReceiver[] {
    return clone(this.pinned)
  }

  setPinned(pinned: PinnedReceiver[]): void {
    this.pinned = clone(pinned)
    this.touch()
  }

  getValue<T>(key: string, fallback: T): T {
    return Object.hasOwn(this.values, key) ? clone(this.values[key] as T) : fallback
  }

  setValue<T>(key: string, value: T): void {
    if (value === undefined) delete this.values[key]
    else Object.defineProperty(this.values, key, { value: clone(value), enumerable: true, configurable: true, writable: true })
    this.touch()
  }

  flush(): void {
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    if (!this.dirty) return
    const temp = `${this.file}.tmp`
    try {
      mkdirSync(dirname(this.file), { recursive: true })
      writeFileSync(temp, JSON.stringify(this.serialise(), null, 2), { encoding: 'utf8', flush: true })
      this.replaceFile(temp)
      this.dirty = false
    } catch (err) {
      this.log.error('could not save settings', err)
      rmSync(temp, { force: true })
      this.schedule(RETRY_MS)
    }
  }

  private replaceFile(temp: string): void {
    for (let attempt = 1; ; attempt++) {
      try {
        renameSync(temp, this.file)
        return
      } catch (err) {
        // Virus scanners briefly hold freshly written files open on Windows.
        const code = (err as NodeJS.ErrnoException).code
        if (attempt >= 4 || (code !== 'EPERM' && code !== 'EACCES' && code !== 'EBUSY')) throw err
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20 * attempt)
      }
    }
  }

  private load(): void {
    let text: string
    try {
      text = readFileSync(this.file, 'utf8')
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== 'ENOENT') this.log.error('could not read settings; using defaults', err)
      this.current = this.withName(normaliseSettings(null))
      return
    }
    let raw: unknown
    try {
      raw = JSON.parse(text)
      if (!isObject(raw)) throw new Error('not an object')
    } catch (err) {
      this.log.error('settings file is damaged; a copy was kept and defaults are used', err)
      try {
        renameSync(this.file, `${this.file}.bad`)
      } catch (renameError) {
        this.log.warn('could not keep a copy of the damaged file', renameError)
      }
      raw = {}
    }
    const data = raw as Record<string, unknown>
    this.current = this.withName(normaliseSettings(data.settings))
    if (isObject(data.credentials)) {
      for (const [id, blob] of Object.entries(data.credentials)) if (typeof blob === 'string') this.sealed.set(id, blob)
    }
    this.pinned = readPinned(data.pinned)
    if (isObject(data.values)) this.values = data.values
  }

  private serialise(): FileShape {
    // Retry credentials that could not be encrypted when they were set.
    for (const [id, credential] of this.open) if (!this.sealed.has(id)) this.seal(id, credential)
    const settings: Partial<Settings> = { ...this.current }
    // Keep following the computer's own name until the user picks another one.
    if (settings.deviceName === this.defaultDeviceName) settings.deviceName = ''
    return { version: FILE_VERSION, settings, credentials: Object.fromEntries(this.sealed), pinned: this.pinned, values: this.values }
  }

  private seal(receiverId: string, credential: StoredCredential): void {
    try {
      if (this.encryptor.available()) {
        this.sealed.set(receiverId, this.encryptor.encrypt(JSON.stringify(credential)).toString('base64'))
        return
      }
    } catch (err) {
      this.log.warn('could not encrypt a credential', err)
    }
    if (!this.warnedPlain) this.log.warn('encryption is unavailable; passwords are kept until Farscreen quits')
    this.warnedPlain = true
  }

  private withName(settings: Settings): Settings {
    return settings.deviceName ? settings : { ...settings, deviceName: this.defaultDeviceName }
  }

  private replaceSettings(next: Settings): void {
    const named = this.withName(next)
    const changed = changedKeys(this.current, named)
    if (changed.length === 0) return
    this.current = named
    this.touch()
    this.emit('settings', this.settings, changed)
  }

  private touch(): void {
    this.dirty = true
    this.schedule(this.debounceMs)
  }

  private schedule(ms: number): void {
    if (this.timer) return
    this.timer = setTimeout(() => {
      this.timer = null
      this.flush()
    }, ms)
    this.timer.unref?.()
  }
}

/** Electron's safeStorage, loaded on first use so this file also runs under plain Node. */
export function lazySafeStorage(): Encryptor {
  let storage: SafeStorage | null | undefined
  const get = (): SafeStorage | null => {
    if (storage === undefined) {
      const loaded: unknown = typeof require === 'function' && process.versions.electron ? require('electron') : null
      storage = (loaded as { safeStorage?: SafeStorage } | null)?.safeStorage ?? null
    }
    return storage
  }
  const need = (): SafeStorage => {
    const s = get()
    if (!s) throw new Error('safeStorage is not available')
    return s
  }
  return {
    available: () => get()?.isEncryptionAvailable() ?? false,
    encrypt: plain => need().encryptString(plain),
    decrypt: data => need().decryptString(data),
  }
}

export const createStore: CreateStore = ({ userDataDir, log, defaultDeviceName }) =>
  new JsonStore({ file: join(userDataDir, 'farscreen.json'), log, defaultDeviceName, encryptor: lazySafeStorage() })
