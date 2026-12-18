/**
 * Pairing facts of the phone remote: the key from the QR code (URL fragment), the key the computer
 * issued to this phone (kept in localStorage), the six-digit code typed by hand, and the name this
 * phone introduces itself with. DOM-free apart from the optional storage passed in.
 */

export const KEY_STORAGE = 'farscreen.remote.key'

/** Keys are base64url tokens (144 bits from the computer); anything else is ignored. */
const KEY_PATTERN = /^[A-Za-z0-9_-]{8,200}$/

export interface KeyStore {
  get(): string | null
  set(key: string): void
  clear(): void
}

/** Minimal part of the Web Storage API we use; private modes may throw on every call. */
export interface StorageLike {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

/** Stores the key in `storage`; falls back to memory when storage is missing or refuses. */
export function keyStore(storage: StorageLike | null): KeyStore {
  let memory: string | null = null
  return {
    get() {
      try {
        const value = storage ? storage.getItem(KEY_STORAGE) : null
        if (value !== null) return isKey(value) ? value : null
      } catch {
        // storage switched off: use memory
      }
      return memory
    },
    set(key) {
      if (!isKey(key)) return
      memory = key
      try {
        storage?.setItem(KEY_STORAGE, key)
      } catch {
        // private mode: the key lasts until the page closes
      }
    },
    clear() {
      memory = null
      try {
        storage?.removeItem(KEY_STORAGE)
      } catch {
        // nothing stored
      }
    },
  }
}

export function isKey(value: string): boolean {
  return KEY_PATTERN.test(value)
}

/** Reads `k` from a URL fragment such as `#k=abc` or `#x=1&k=abc`. */
export function readHashKey(hash: string): string | null {
  const text = hash.charAt(0) === '#' ? hash.slice(1) : hash
  if (text.length === 0 || text.length > 1000) return null
  for (const part of text.split('&')) {
    const eq = part.indexOf('=')
    if (eq < 0 || part.slice(0, eq) !== 'k') continue
    let value = part.slice(eq + 1)
    try {
      value = decodeURIComponent(value)
    } catch {
      return null
    }
    return isKey(value) ? value : null
  }
  return null
}

/** Accepts "123456", "123 456" or "123-456"; returns the six digits or null. */
export function normalizeCode(text: string): string | null {
  const digits = text.replace(/[\s\- ]/g, '')
  return /^[0-9]{6}$/.test(digits) ? digits : null
}

/** Name this phone gives itself when it pairs (shown on the computer). */
export function phoneName(userAgent: string): string {
  const ua = userAgent || ''
  if (/iPad/.test(ua)) return 'iPad'
  if (/iPhone/.test(ua)) return 'iPhone'
  if (/Macintosh/.test(ua) && /Mobile\//.test(ua)) return 'iPad'
  const android = /Android[^;)]*;\s*([^;)]+?)(?:\s+Build\/[^;)]*)?[;)]/.exec(ua)
  if (android) {
    const model = android[1].trim()
    if (model && model !== 'K' && model.length <= 40 && !/^wv$/i.test(model)) return model
    return /Mobile/.test(ua) ? 'Android phone' : 'Android tablet'
  }
  if (/Windows/.test(ua)) return 'Windows computer'
  if (/Macintosh/.test(ua)) return 'Mac'
  if (/Linux/.test(ua)) return 'Linux computer'
  return 'Phone'
}
