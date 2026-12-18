/** HTTP range and validator arithmetic (RFC 9110) and URL-safe file names, free of I/O. */

export interface ByteRange {
  start: number
  /** Inclusive. */
  end: number
}

/**
 * Parses a Range header for a body of `size` bytes.
 *  - a range:         answer 206
 *  - 'unsatisfiable': answer 416
 *  - null:            no, malformed or multi-part range; answer 200 with the whole body
 */
export function parseRange(header: string | undefined, size: number): ByteRange | 'unsatisfiable' | null {
  if (!header) return null
  const m = /^\s*bytes\s*=\s*(\d*)\s*-\s*(\d*)\s*$/i.exec(header)
  if (!m) return null
  const first = m[1]!
  const last = m[2]!
  if (first === '' && last === '') return null
  if (first === '') {
    const suffix = Number(last)
    if (suffix === 0 || size === 0) return 'unsatisfiable'
    return { start: Math.max(0, size - suffix), end: size - 1 }
  }
  const start = Number(first)
  if (last !== '' && Number(last) < start) return null
  if (start >= size) return 'unsatisfiable'
  return { start, end: last === '' ? size - 1 : Math.min(Number(last), size - 1) }
}

/** Whether a Range may be honoured given If-Range: the validator must match exactly. */
export function ifRangeMatches(header: string | undefined, etag: string, mtimeMs: number): boolean {
  if (header === undefined) return true
  const value = header.trim()
  if (value.startsWith('W/')) return false
  if (value.startsWith('"')) return value === etag
  const date = Date.parse(value)
  return Number.isFinite(date) && Math.floor(mtimeMs / 1000) === Math.floor(date / 1000)
}

/** If-None-Match: weak comparison over a list. */
export function noneMatchHits(header: string | undefined, etag: string): boolean {
  if (header === undefined) return false
  return header.split(',').some(part => {
    const v = part.trim()
    return v === '*' || v.replace(/^W\//, '') === etag
  })
}

/**
 * Turns any file name into one ASCII URL segment that picky TV players accept: no separators,
 * no percent-escapes, extension kept.
 */
export function safeUrlName(name: string, fallback = 'file'): string {
  const ascii = (name.split(/[\\/]/).pop() ?? '')
    .normalize('NFKD')
    .replace(/[\u0300-\u036f]/g, '')
    .replace(/[^A-Za-z0-9._-]+/g, '-')
    .replace(/\.{2,}/g, '.')
  const dot = ascii.lastIndexOf('.')
  const ext = dot >= 0 ? ascii.slice(dot + 1).replace(/[^A-Za-z0-9]/g, '').slice(0, 8) : ''
  const stem = (dot >= 0 ? ascii.slice(0, dot) : ascii).slice(0, 80).replace(/^[-.]+|[-.]+$/g, '') || fallback
  return ext ? `${stem}.${ext}` : stem
}
