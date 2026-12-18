/**
 * Property lists as AirPlay uses them: binary (`bplist00`) both ways, XML and `text/parameters`
 * for reading. Decoding is bounded: receivers are untrusted.
 */

/** A floating point value that must be encoded as a plist real even when it is whole (1.0). */
export class Real {
  readonly value: number
  constructor(value: number) {
    this.value = value
  }
}

export const real = (value: number): Real => new Real(value)

export type PlistValue =
  | string
  | number
  | bigint
  | boolean
  | Real
  | Date
  | Buffer
  | PlistValue[]
  | { [key: string]: PlistValue }

export class PlistError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'PlistError'
  }
}

const MAX_OBJECTS = 100_000
/** Values produced while decoding one binary plist, counting each use of a shared object. */
const MAX_EXPANDED = MAX_OBJECTS * 4
const MAX_DEPTH = 64
const MAX_INPUT = 8 * 1024 * 1024
/** Apple epoch (2001-01-01) in Unix seconds. */
const APPLE_EPOCH = 978307200

// ---- binary encoding -----------------------------------------------------------------------------

function intBytes(n: number): number {
  return n < 0x100 ? 1 : n < 0x10000 ? 2 : n < 0x100000000 ? 4 : 8
}

function writeUInt(value: number, size: number): Buffer {
  const b = Buffer.alloc(size)
  if (size === 8) b.writeBigUInt64BE(BigInt(value))
  else b.writeUIntBE(value, 0, size)
  return b
}

function marker(type: number, length: number): Buffer {
  if (length < 15) return Buffer.from([(type << 4) | length])
  return Buffer.concat([Buffer.from([(type << 4) | 0xf]), encodeInt(BigInt(length))])
}

function encodeInt(v: bigint): Buffer {
  if (v >= 0n && v < 0x100n) return Buffer.from([0x10, Number(v)])
  if (v >= 0n && v < 0x10000n) {
    const b = Buffer.alloc(3)
    b[0] = 0x11
    b.writeUInt16BE(Number(v), 1)
    return b
  }
  if (v >= 0n && v < 0x100000000n) {
    const b = Buffer.alloc(5)
    b[0] = 0x12
    b.writeUInt32BE(Number(v), 1)
    return b
  }
  if (v >= -(2n ** 63n) && v < 2n ** 63n) {
    const b = Buffer.alloc(9)
    b[0] = 0x13
    b.writeBigInt64BE(v, 1)
    return b
  }
  if (v >= 0n && v < 2n ** 64n) {
    // Unsigned 64-bit values are written as 128-bit integers.
    const b = Buffer.alloc(17)
    b[0] = 0x14
    b.writeBigUInt64BE(v & (2n ** 64n - 1n), 9)
    return b
  }
  throw new PlistError('Integer out of range')
}

/** Encodes a value as a binary plist. */
export function encodeBplist(root: PlistValue): Buffer {
  const objects: Array<{ value: PlistValue; refs?: number[]; keys?: number[] }> = []
  const add = (value: PlistValue, depth: number): number => {
    if (depth > MAX_DEPTH) throw new PlistError('Too deeply nested')
    const index = objects.length
    const entry: { value: PlistValue; refs?: number[]; keys?: number[] } = { value }
    objects.push(entry)
    if (Array.isArray(value)) {
      entry.refs = value.map(v => add(v, depth + 1))
    } else if (isDict(value)) {
      const keys = Object.keys(value).filter(k => value[k] !== undefined)
      entry.keys = keys.map(k => add(k, depth + 1))
      entry.refs = keys.map(k => add(value[k]!, depth + 1))
    }
    return index
  }
  add(root, 0)
  const refSize = intBytes(objects.length)
  const ref = (i: number): Buffer => writeUInt(i, refSize)
  const parts: Buffer[] = [Buffer.from('bplist00', 'ascii')]
  let offset = 8
  const offsets: number[] = []
  for (const o of objects) {
    offsets.push(offset)
    const bytes = encodeObject(o, ref)
    parts.push(bytes)
    offset += bytes.length
  }
  const offsetSize = intBytes(offset)
  const table = Buffer.concat(offsets.map(o => writeUInt(o, offsetSize)))
  parts.push(table)
  const trailer = Buffer.alloc(32)
  trailer[6] = offsetSize
  trailer[7] = refSize
  trailer.writeBigUInt64BE(BigInt(objects.length), 8)
  trailer.writeBigUInt64BE(0n, 16)
  trailer.writeBigUInt64BE(BigInt(offset), 24)
  parts.push(trailer)
  return Buffer.concat(parts)
}

function isDict(v: PlistValue): v is { [key: string]: PlistValue } {
  return typeof v === 'object' && v !== null && !Array.isArray(v) && !(v instanceof Real) && !(v instanceof Date) && !Buffer.isBuffer(v)
}

function encodeObject(o: { value: PlistValue; refs?: number[]; keys?: number[] }, ref: (i: number) => Buffer): Buffer {
  const v = o.value
  if (typeof v === 'boolean') return Buffer.from([v ? 0x09 : 0x08])
  if (typeof v === 'bigint') return encodeInt(v)
  if (typeof v === 'number') {
    if (Number.isInteger(v)) return encodeInt(BigInt(v))
    return encodeReal(v)
  }
  if (v instanceof Real) return encodeReal(v.value)
  if (v instanceof Date) {
    const b = Buffer.alloc(9)
    b[0] = 0x33
    b.writeDoubleBE(v.getTime() / 1000 - APPLE_EPOCH, 1)
    return b
  }
  if (Buffer.isBuffer(v)) return Buffer.concat([marker(0x4, v.length), v])
  if (typeof v === 'string') {
    // eslint-disable-next-line no-control-regex
    if (/^[\x00-\x7f]*$/.test(v)) return Buffer.concat([marker(0x5, v.length), Buffer.from(v, 'ascii')])
    const le = Buffer.from(v, 'utf16le')
    const be = Buffer.alloc(le.length)
    for (let i = 0; i < le.length; i += 2) {
      be[i] = le[i + 1]!
      be[i + 1] = le[i]!
    }
    return Buffer.concat([marker(0x6, le.length / 2), be])
  }
  if (Array.isArray(v)) return Buffer.concat([marker(0xa, o.refs!.length), ...o.refs!.map(ref)])
  return Buffer.concat([marker(0xd, o.keys!.length), ...o.keys!.map(ref), ...o.refs!.map(ref)])
}

function encodeReal(n: number): Buffer {
  const b = Buffer.alloc(9)
  b[0] = 0x23
  b.writeDoubleBE(n, 1)
  return b
}

// ---- binary decoding -----------------------------------------------------------------------------

export function isBplist(buf: Buffer): boolean {
  return buf.length >= 8 && buf.subarray(0, 8).toString('latin1') === 'bplist00'
}

/** Decodes a binary plist. Throws PlistError on anything malformed. */
export function decodeBplist(buf: Buffer): PlistValue {
  if (buf.length > MAX_INPUT) throw new PlistError('Property list too large')
  if (!isBplist(buf) || buf.length < 8 + 32 + 1) throw new PlistError('Not a binary property list')
  const t = buf.subarray(buf.length - 32)
  const offsetSize = t[6]!
  const refSize = t[7]!
  const count = t.readBigUInt64BE(8)
  const top = t.readBigUInt64BE(16)
  const tableAt = t.readBigUInt64BE(24)
  const end = BigInt(buf.length - 32)
  if (offsetSize < 1 || offsetSize > 8 || refSize < 1 || refSize > 8) throw new PlistError('Bad trailer')
  if (count < 1n || count > BigInt(MAX_OBJECTS) || top >= count) throw new PlistError('Bad object count')
  if (tableAt < 8n || tableAt + count * BigInt(offsetSize) > end) throw new PlistError('Bad offset table')
  const n = Number(count)
  const table = Number(tableAt)
  const limit = Number(tableAt)

  const readUInt = (at: number, size: number): number => {
    if (at < 0 || at + size > buf.length) throw new PlistError('Truncated')
    if (size <= 6) return buf.readUIntBE(at, size)
    const v = buf.readBigUInt64BE(at + size - 8)
    if (v > BigInt(Number.MAX_SAFE_INTEGER)) throw new PlistError('Value too large')
    return Number(v)
  }
  const offsetOf = (i: number): number => {
    if (i < 0 || i >= n) throw new PlistError('Bad object reference')
    const o = readUInt(table + i * offsetSize, offsetSize)
    if (o < 8 || o >= limit) throw new PlistError('Bad object offset')
    return o
  }
  const need = (at: number, len: number): void => {
    if (len < 0 || at + len > limit) throw new PlistError('Truncated object')
  }
  /** Reads the length nibble (with extended form) and returns [length, start of payload]. */
  const lengthAt = (at: number): [number, number] => {
    const low = buf[at]! & 0xf
    if (low !== 0xf) return [low, at + 1]
    need(at + 1, 1)
    const m = buf[at + 1]!
    if (m >> 4 !== 0x1) throw new PlistError('Bad length marker')
    const size = 1 << (m & 0xf)
    if (size > 8) throw new PlistError('Bad length size')
    need(at + 2, size)
    const len = readUInt(at + 2, size)
    if (len > limit) throw new PlistError('Length out of range')
    return [len, at + 2 + size]
  }

  const stack = new Set<number>()
  // Shared references expand into copies: bound the decoded tree, not only the object table, or a
  // tiny file whose arrays all point at the same child doubles the work with every level.
  let expanded = 0
  let payload = 0
  const charge = (bytes: number): void => {
    payload += bytes
    if (payload > MAX_INPUT) throw new PlistError('Property list too large')
  }
  const read = (index: number, depth: number): PlistValue => {
    if (depth > MAX_DEPTH) throw new PlistError('Too deeply nested')
    if (stack.has(index)) throw new PlistError('Reference cycle')
    if (++expanded > MAX_EXPANDED) throw new PlistError('Property list too large')
    const at = offsetOf(index)
    need(at, 1)
    const m = buf[at]!
    const type = m >> 4
    switch (type) {
      case 0x0:
        if (m === 0x08) return false
        if (m === 0x09) return true
        throw new PlistError('Unsupported null/fill object')
      case 0x1: {
        const size = 1 << (m & 0xf)
        need(at + 1, size)
        if (size === 1) return buf[at + 1]!
        if (size === 2) return buf.readUInt16BE(at + 1)
        if (size === 4) return buf.readUInt32BE(at + 1)
        if (size === 8) return small(buf.readBigInt64BE(at + 1))
        if (size === 16) return small(buf.readBigUInt64BE(at + 9))
        throw new PlistError('Bad integer size')
      }
      case 0x2: {
        const size = 1 << (m & 0xf)
        need(at + 1, size)
        if (size === 4) return buf.readFloatBE(at + 1)
        if (size === 8) return buf.readDoubleBE(at + 1)
        throw new PlistError('Bad real size')
      }
      case 0x3:
        need(at + 1, 8)
        return new Date((buf.readDoubleBE(at + 1) + APPLE_EPOCH) * 1000)
      case 0x4: {
        const [len, p] = lengthAt(at)
        need(p, len)
        charge(len)
        return Buffer.from(buf.subarray(p, p + len))
      }
      case 0x5: {
        const [len, p] = lengthAt(at)
        need(p, len)
        charge(len)
        return buf.toString('latin1', p, p + len)
      }
      case 0x6: {
        const [len, p] = lengthAt(at)
        need(p, len * 2)
        charge(len * 2)
        const le = Buffer.alloc(len * 2)
        for (let i = 0; i < len * 2; i += 2) {
          le[i] = buf[p + i + 1]!
          le[i + 1] = buf[p + i]!
        }
        return le.toString('utf16le')
      }
      case 0x8: {
        const size = (m & 0xf) + 1
        need(at + 1, size)
        return readUInt(at + 1, Math.min(size, 6))
      }
      case 0xa:
      case 0xc: {
        const [len, p] = lengthAt(at)
        need(p, len * refSize)
        stack.add(index)
        const out: PlistValue[] = []
        for (let i = 0; i < len; i++) out.push(read(readUInt(p + i * refSize, refSize), depth + 1))
        stack.delete(index)
        return out
      }
      case 0xd: {
        const [len, p] = lengthAt(at)
        need(p, len * 2 * refSize)
        stack.add(index)
        const out: { [key: string]: PlistValue } = Object.create(null)
        for (let i = 0; i < len; i++) {
          const key = read(readUInt(p + i * refSize, refSize), depth + 1)
          if (typeof key !== 'string') throw new PlistError('Dictionary key is not a string')
          out[key] = read(readUInt(p + (len + i) * refSize, refSize), depth + 1)
        }
        stack.delete(index)
        return { ...out }
      }
      default:
        throw new PlistError(`Unsupported object type ${type}`)
    }
  }
  return read(Number(top), 0)
}

function small(v: bigint): number | bigint {
  return v >= BigInt(Number.MIN_SAFE_INTEGER) && v <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(v) : v
}

// ---- XML ----------------------------------------------------------------------------------------

const ENTITIES: Record<string, string> = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'" }

function unescapeXml(s: string): string {
  return s.replace(/&(#x[0-9a-f]+|#[0-9]+|amp|lt|gt|quot|apos);/gi, (_, e: string) => {
    if (e[0] === '#') {
      const code = e[1] === 'x' || e[1] === 'X' ? parseInt(e.slice(2), 16) : parseInt(e.slice(1), 10)
      return code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : ''
    }
    return ENTITIES[e.toLowerCase()] ?? ''
  })
}

/** Parses an XML plist (the subset receivers send). Throws PlistError when malformed. */
export function parseXmlPlist(text: string): PlistValue {
  if (text.length > MAX_INPUT) throw new PlistError('Property list too large')
  type Tok = { close: boolean; name: string; empty: boolean } | { text: string }
  const list: Tok[] = []
  const push = (t: Tok): void => {
    list.push(t)
    if (list.length > MAX_OBJECTS * 4) throw new PlistError('Property list too large')
  }
  const addText = (s: string): void => {
    if (s.trim()) push({ text: s })
  }
  // One forward scan with indexOf (linear even for hostile input); an unterminated construct ends it.
  for (let at = 0; at < text.length;) {
    const lt = text.indexOf('<', at)
    if (lt < 0) {
      addText(text.slice(at))
      break
    }
    if (lt > at) addText(text.slice(at, lt))
    const head = text.slice(lt, lt + 9)
    const skip = head.startsWith('<?') || head.startsWith('<!--') || /^<!doctype/i.test(head)
    if (!skip && !/^<\/?[a-zA-Z]/.test(head)) {
      // Not markup ('a < b'): the '<' is dropped and reading goes on right after it.
      at = lt + 1
      continue
    }
    const close = head.startsWith('<?') ? '?>' : head.startsWith('<!--') ? '-->' : '>'
    const end = text.indexOf(close, lt + (close === '-->' ? 4 : close === '?>' ? 2 : 1))
    if (end < 0) break
    at = end + close.length
    if (skip) continue
    const body = text.slice(lt + 1, end)
    const m = /^(\/?)([a-zA-Z]+)([\s/][\s\S]*)?$/.exec(body)
    if (m) push({ close: m[1] === '/', name: m[2]!, empty: /\/\s*$/.test(m[3] ?? '') })
    else addText(body + '>')
  }
  let i = 0
  const next = (): Tok => {
    const t = list[i++]
    if (!t) throw new PlistError('Unexpected end of plist')
    return t
  }
  const textUntil = (name: string): string => {
    let out = ''
    for (;;) {
      const t = next()
      if ('text' in t) out += t.text
      else if (t.close && t.name === name) return unescapeXml(out)
      else throw new PlistError(`Unexpected <${t.name}>`)
    }
  }
  const value = (depth: number): PlistValue => {
    if (depth > MAX_DEPTH) throw new PlistError('Too deeply nested')
    const t = next()
    if ('text' in t || t.close) throw new PlistError('Expected a value')
    const { name, empty } = t
    switch (name) {
      case 'dict': {
        const out: { [key: string]: PlistValue } = {}
        if (empty) return out
        for (;;) {
          const k = next()
          if ('text' in k) throw new PlistError('Text in dict')
          if (k.close && k.name === 'dict') return out
          if (k.name !== 'key' || k.close) throw new PlistError('Expected <key>')
          const key = k.empty ? '' : textUntil('key')
          Object.defineProperty(out, key, { value: value(depth + 1), enumerable: true, writable: true, configurable: true })
        }
      }
      case 'array': {
        const out: PlistValue[] = []
        if (empty) return out
        for (;;) {
          const peek = list[i]
          if (peek && !('text' in peek) && peek.close && peek.name === 'array') {
            i++
            return out
          }
          out.push(value(depth + 1))
        }
      }
      case 'true':
      case 'false':
        if (!empty) textUntil(name)
        return name === 'true'
      case 'string':
        return empty ? '' : textUntil('string')
      case 'integer': {
        const s = empty ? '0' : textUntil('integer').trim()
        if (s.length > 40 || !/^-?\d+$/.test(s)) throw new PlistError('Bad integer')
        return small(BigInt(s))
      }
      case 'real': {
        const n = Number(empty ? '0' : textUntil('real').trim())
        return n
      }
      case 'data':
        return Buffer.from(empty ? '' : textUntil('data').replace(/\s+/g, ''), 'base64')
      case 'date':
        return new Date(empty ? 0 : textUntil('date').trim())
      case 'plist': {
        const v = value(depth + 1)
        return v
      }
      default:
        throw new PlistError(`Unsupported element <${name}>`)
    }
  }
  return value(0)
}

/** Binary or XML plist, sniffed from the content. Empty input gives an empty dict. */
export function parsePlist(body: Buffer): PlistValue {
  if (body.length === 0) return {}
  if (isBplist(body)) return decodeBplist(body)
  const text = body.toString('utf8').trim()
  if (text.startsWith('<')) return parseXmlPlist(text)
  throw new PlistError('Not a property list')
}

/** `key: value` lines (`text/parameters`). */
export function parseTextParameters(text: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const line of text.split('\n').slice(0, 200)) {
    const at = line.indexOf(':')
    if (at <= 0) continue
    out[line.slice(0, at).trim().toLowerCase()] = line.slice(at + 1).trim()
  }
  return out
}

/** Reads a dict member of a plist value, or undefined. */
export function dictOf(v: PlistValue | undefined): { [key: string]: PlistValue } | undefined {
  return v !== undefined && isDict(v) ? v : undefined
}

export function num(v: PlistValue | undefined): number | undefined {
  if (typeof v === 'number') return Number.isFinite(v) ? v : undefined
  if (typeof v === 'bigint') return Number(v)
  if (v instanceof Real) return v.value
  return undefined
}
