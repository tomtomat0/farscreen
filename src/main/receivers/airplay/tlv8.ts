/** TLV8 as used by HomeKit pairing: type, length, value; long values split into 255-byte items. */

export const TLV = {
  method: 0x00,
  identifier: 0x01,
  salt: 0x02,
  publicKey: 0x03,
  proof: 0x04,
  encryptedData: 0x05,
  state: 0x06,
  error: 0x07,
  retryDelay: 0x08,
  certificate: 0x09,
  signature: 0x0a,
  permissions: 0x0b,
  name: 0x11,
  flags: 0x13,
  separator: 0xff,
} as const

/** Pairing errors (TLV type 0x07). */
export const TLV_ERROR = { unknown: 1, authentication: 2, backoff: 3, maxPeers: 4, maxTries: 5, unavailable: 6, busy: 7 } as const

export class TlvError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'TlvError'
  }
}

export function tlvEncode(items: Array<[number, Buffer]>): Buffer {
  const out: Buffer[] = []
  for (const [type, value] of items) {
    if (value.length === 0) {
      out.push(Buffer.from([type, 0]))
      continue
    }
    for (let o = 0; o < value.length; o += 255) {
      const chunk = value.subarray(o, o + 255)
      out.push(Buffer.from([type, chunk.length]), chunk)
    }
  }
  return Buffer.concat(out)
}

/** Decodes TLV8; repeated consecutive items of one type are joined. Throws on truncation. */
export function tlvDecode(buf: Buffer): Map<number, Buffer> {
  if (buf.length > 64 * 1024) throw new TlvError('TLV too large')
  const map = new Map<number, Buffer>()
  let p = 0
  while (p < buf.length) {
    if (p + 2 > buf.length) throw new TlvError('Truncated TLV header')
    const type = buf[p]!
    const len = buf[p + 1]!
    if (p + 2 + len > buf.length) throw new TlvError('Truncated TLV value')
    const value = buf.subarray(p + 2, p + 2 + len)
    const prev = map.get(type)
    map.set(type, prev ? Buffer.concat([prev, value]) : Buffer.from(value))
    p += 2 + len
  }
  return map
}

/** OPACK encoding of `{ name: <text> }` (TLV item 0x11 in pair-setup M5). */
export function opackName(name: string): Buffer {
  let bytes = Buffer.from(name, 'utf8')
  if (bytes.length > 32) bytes = Buffer.from(Buffer.from(name, 'utf8').subarray(0, 32).toString('utf8').replace(/�+$/, ''), 'utf8')
  return Buffer.concat([Buffer.from([0xe1, 0x44]), Buffer.from('name', 'ascii'), Buffer.from([0x40 + bytes.length]), bytes])
}
