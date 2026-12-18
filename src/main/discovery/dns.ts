/**
 * DNS message codec for mDNS (RFC 1035 wire format, RFC 6762 semantics). Packets come from anyone
 * on the network: every read is bounds-checked and malformed input throws DnsError.
 */

export const TYPE = { A: 1, PTR: 12, TXT: 16, AAAA: 28, SRV: 33, ANY: 255 } as const

export interface DnsQuestion {
  name: string[]
  type: number
  /** Ask for a unicast answer. */
  unicast: boolean
}

export type DnsData =
  | { type: 'A' | 'AAAA'; address: string }
  | { type: 'PTR'; target: string[] }
  | { type: 'SRV'; port: number; target: string[] }
  | { type: 'TXT'; txt: Record<string, string> }
  | { type: 'other' }

export interface DnsRecord {
  name: string[]
  ttl: number
  /** The cache-flush bit: this record replaces older ones of the same name and type. */
  flush: boolean
  data: DnsData
}

export interface DnsMessage {
  id: number
  response: boolean
  questions: DnsQuestion[]
  /** Answer, authority and additional sections together. */
  records: DnsRecord[]
}

export class DnsError extends Error {}

const MAX_NAME = 255
const MAX_JUMPS = 32
const MAX_RECORDS = 1000

/** Case-insensitive map key for a name; labels may contain dots, hence the separator. */
export function nameKey(labels: string[]): string {
  return labels.map(l => l.toLowerCase()).join('\u0000')
}

export function splitName(dotted: string): string[] {
  return dotted.split('.').filter(Boolean)
}

function readName(buf: Buffer, start: number): { labels: string[]; next: number } {
  const labels: string[] = []
  let pos = start
  let next = -1
  let total = 0
  let jumps = 0
  let limit = start // pointers must go strictly backwards, which rules out loops
  for (;;) {
    if (pos >= buf.length) throw new DnsError('name runs past the packet')
    const len = buf[pos]
    if (len === 0) {
      if (next < 0) next = pos + 1
      return { labels, next }
    }
    if ((len & 0xc0) === 0xc0) {
      if (pos + 1 >= buf.length) throw new DnsError('truncated pointer')
      const target = ((len & 0x3f) << 8) | buf[pos + 1]
      if (next < 0) next = pos + 2
      if (target >= limit || ++jumps > MAX_JUMPS) throw new DnsError('invalid compression pointer')
      limit = target
      pos = target
      continue
    }
    if (len & 0xc0) throw new DnsError('unknown label type')
    if (pos + 1 + len > buf.length) throw new DnsError('label runs past the packet')
    total += len + 1
    if (total > MAX_NAME) throw new DnsError('name too long')
    labels.push(buf.toString('utf8', pos + 1, pos + 1 + len))
    pos += 1 + len
  }
}

function parseTxt(buf: Buffer, from: number, to: number): Record<string, string> {
  const txt: Record<string, string> = Object.create(null) as Record<string, string>
  let pos = from
  while (pos < to) {
    const len = buf[pos++]
    const end = Math.min(pos + len, to)
    const eq = buf.subarray(pos, end).indexOf(0x3d)
    const key = buf.toString('utf8', pos, eq < 0 ? end : pos + eq).toLowerCase()
    // The first occurrence of a key counts (RFC 6763 section 6.4).
    if (key && !(key in txt)) txt[key] = eq < 0 ? '' : buf.toString('utf8', pos + eq + 1, end)
    pos = end
  }
  return { ...txt }
}

function formatIpv6(buf: Buffer, at: number): string {
  const groups: number[] = []
  for (let i = 0; i < 16; i += 2) groups.push(buf.readUInt16BE(at + i))
  let best = { from: -1, len: 1 }
  for (let i = 0; i < 8; i++) {
    let n = 0
    while (i + n < 8 && groups[i + n] === 0) n++
    if (n > best.len) best = { from: i, len: n }
  }
  const hex = groups.map(g => g.toString(16))
  if (best.from < 0) return hex.join(':')
  return `${hex.slice(0, best.from).join(':')}::${hex.slice(best.from + best.len).join(':')}`
}

export function decodeMessage(buf: Buffer): DnsMessage {
  if (buf.length < 12) throw new DnsError('packet too short')
  const questionCount = buf.readUInt16BE(4)
  const recordCount = buf.readUInt16BE(6) + buf.readUInt16BE(8) + buf.readUInt16BE(10)
  if (questionCount + recordCount > MAX_RECORDS) throw new DnsError('too many records')
  const message: DnsMessage = {
    id: buf.readUInt16BE(0), response: (buf[2] & 0x80) !== 0, questions: [], records: [],
  }
  let pos = 12
  for (let i = 0; i < questionCount; i++) {
    const { labels, next } = readName(buf, pos)
    if (next + 4 > buf.length) throw new DnsError('truncated question')
    message.questions.push({ name: labels, type: buf.readUInt16BE(next), unicast: (buf[next + 2] & 0x80) !== 0 })
    pos = next + 4
  }
  for (let i = 0; i < recordCount; i++) {
    const { labels, next } = readName(buf, pos)
    if (next + 10 > buf.length) throw new DnsError('truncated record')
    const type = buf.readUInt16BE(next)
    const flush = (buf[next + 2] & 0x80) !== 0
    const ttl = buf.readUInt32BE(next + 4)
    const from = next + 10
    const to = from + buf.readUInt16BE(next + 8)
    if (to > buf.length) throw new DnsError('record runs past the packet')
    let data: DnsData = { type: 'other' }
    if (type === TYPE.A) {
      if (to - from !== 4) throw new DnsError('bad A record')
      data = { type: 'A', address: [...buf.subarray(from, to)].join('.') }
    } else if (type === TYPE.AAAA) {
      if (to - from !== 16) throw new DnsError('bad AAAA record')
      data = { type: 'AAAA', address: formatIpv6(buf, from) }
    } else if (type === TYPE.PTR) {
      data = { type: 'PTR', target: readName(buf, from).labels }
    } else if (type === TYPE.SRV) {
      if (to - from < 7) throw new DnsError('bad SRV record')
      data = { type: 'SRV', port: buf.readUInt16BE(from + 4), target: readName(buf, from + 6).labels }
    } else if (type === TYPE.TXT) data = { type: 'TXT', txt: parseTxt(buf, from, to) }
    message.records.push({ name: labels, ttl, flush, data })
    pos = to
  }
  return message
}

// ---- encoding -----------------------------------------------------------------------------------

function encodeName(labels: string[]): Buffer {
  const parts: Buffer[] = []
  for (const label of labels) {
    const b = Buffer.from(label, 'utf8')
    if (b.length === 0 || b.length > 63) throw new DnsError('invalid label')
    parts.push(Buffer.from([b.length]), b)
  }
  parts.push(Buffer.from([0]))
  const out = Buffer.concat(parts)
  if (out.length > MAX_NAME) throw new DnsError('name too long')
  return out
}

function encodeData(data: DnsData): { type: number; body: Buffer } {
  switch (data.type) {
    case 'A':
      return { type: TYPE.A, body: Buffer.from(data.address.split('.').map(Number)) }
    case 'PTR':
      return { type: TYPE.PTR, body: encodeName(data.target) }
    case 'SRV': {
      const head = Buffer.alloc(6)
      head.writeUInt16BE(data.port, 4)
      return { type: TYPE.SRV, body: Buffer.concat([head, encodeName(data.target)]) }
    }
    case 'TXT': {
      const entries = Object.entries(data.txt).map(([k, v]) => Buffer.from(v === '' ? k : `${k}=${v}`).subarray(0, 255))
      return { type: TYPE.TXT, body: Buffer.concat(entries.length ? entries.flatMap(e => [Buffer.from([e.length]), e]) : [Buffer.from([0])]) }
    }
    default:
      throw new DnsError(`cannot encode ${data.type}`)
  }
}

/** Encodes a query or (used by tests and probes) a response. No name compression. */
export function encodeMessage(message: Partial<DnsMessage>): Buffer {
  const { questions = [], records = [], response = false, id = 0 } = message
  const head = Buffer.alloc(12)
  head.writeUInt16BE(id, 0)
  head.writeUInt16BE(response ? 0x8400 : 0, 2)
  head.writeUInt16BE(questions.length, 4)
  head.writeUInt16BE(records.length, 6)
  const parts: Buffer[] = [head]
  for (const q of questions) {
    const tail = Buffer.alloc(4)
    tail.writeUInt16BE(q.type, 0)
    tail.writeUInt16BE(q.unicast ? 0x8001 : 1, 2)
    parts.push(encodeName(q.name), tail)
  }
  for (const r of records) {
    const { type, body } = encodeData(r.data)
    const mid = Buffer.alloc(10)
    mid.writeUInt16BE(type, 0)
    mid.writeUInt16BE(r.flush ? 0x8001 : 1, 2)
    mid.writeUInt32BE(r.ttl, 4)
    mid.writeUInt16BE(body.length, 8)
    parts.push(encodeName(r.name), mid, body)
  }
  return Buffer.concat(parts)
}
