/**
 * CASTV2 wire format: a 4-byte big-endian length followed by a protobuf `CastMessage` (proto2).
 * Hand-rolled because only seven fields are needed (see openscreen cast_channel.proto).
 */

/** Largest body a Cast device accepts (Chromium's framer limit). */
export const MAX_BODY = 65536

export const NS = {
  connection: 'urn:x-cast:com.google.cast.tp.connection',
  heartbeat: 'urn:x-cast:com.google.cast.tp.heartbeat',
  receiver: 'urn:x-cast:com.google.cast.receiver',
  media: 'urn:x-cast:com.google.cast.media',
} as const

export interface CastMessage {
  protocolVersion: number
  sourceId: string
  destinationId: string
  namespace: string
  /** 0 = STRING, 1 = BINARY */
  payloadType: number
  payloadUtf8?: string
  payloadBinary?: Buffer
  /** Chunking (protocol 1.1+); never used by us, only decoded so it can be rejected. */
  continued?: boolean
  remainingLength?: number
}

export class CastProtocolError extends Error {}

function writeVarint(out: number[], n: number): void {
  while (n > 0x7f) {
    out.push((n % 128) | 0x80)
    n = Math.floor(n / 128)
  }
  out.push(n)
}

function writeVarintField(out: number[], field: number, value: number): void {
  writeVarint(out, field << 3)
  writeVarint(out, value)
}

function writeBytesField(out: number[], field: number, bytes: Uint8Array): void {
  writeVarint(out, (field << 3) | 2)
  writeVarint(out, bytes.length)
  for (const b of bytes) out.push(b)
}

/** Encodes a message body (without the length header). Required proto2 fields are always written. */
export function encodeMessage(m: {
  sourceId: string
  destinationId: string
  namespace: string
  payloadUtf8?: string
  payloadBinary?: Buffer
}): Buffer {
  const out: number[] = []
  writeVarintField(out, 1, 0) // protocol_version CASTV2_1_0, required although 0
  writeBytesField(out, 2, Buffer.from(m.sourceId, 'utf8'))
  writeBytesField(out, 3, Buffer.from(m.destinationId, 'utf8'))
  writeBytesField(out, 4, Buffer.from(m.namespace, 'utf8'))
  if (m.payloadBinary) {
    writeVarintField(out, 5, 1)
    writeBytesField(out, 7, m.payloadBinary)
  } else {
    writeVarintField(out, 5, 0)
    writeBytesField(out, 6, Buffer.from(m.payloadUtf8 ?? '', 'utf8'))
  }
  return Buffer.from(out)
}

/** Length header + body, ready for one socket.write(). */
export function frame(body: Buffer): Buffer {
  if (body.length === 0 || body.length > MAX_BODY) throw new CastProtocolError(`message of ${body.length} bytes cannot be sent`)
  const header = Buffer.alloc(4)
  header.writeUInt32BE(body.length, 0)
  return Buffer.concat([header, body])
}

export function decodeMessage(buf: Buffer): CastMessage {
  let p = 0
  const readVarint = (): number => {
    let result = 0
    let mul = 1
    for (let i = 0; i < 10; i++) {
      if (p >= buf.length) throw new CastProtocolError('truncated varint')
      const b = buf[p++]!
      result += (b & 0x7f) * mul
      if ((b & 0x80) === 0) {
        if (!Number.isSafeInteger(result)) throw new CastProtocolError('varint out of range')
        return result
      }
      mul *= 128
    }
    throw new CastProtocolError('varint too long')
  }
  const skip = (n: number): void => {
    if (p + n > buf.length) throw new CastProtocolError('truncated field')
    p += n
  }
  const m: CastMessage = { protocolVersion: 0, sourceId: '', destinationId: '', namespace: '', payloadType: 0 }
  const seen = new Set<number>()
  while (p < buf.length) {
    const tag = readVarint()
    const field = Math.floor(tag / 8)
    const wire = tag & 7
    if (field === 0) throw new CastProtocolError('field number 0')
    seen.add(field)
    if (wire === 0) {
      const v = readVarint()
      if (field === 1) m.protocolVersion = v
      else if (field === 5) m.payloadType = v
      else if (field === 8) m.continued = v !== 0
      else if (field === 9) m.remainingLength = v
    } else if (wire === 2) {
      const len = readVarint()
      if (p + len > buf.length) throw new CastProtocolError('truncated field')
      const s = buf.subarray(p, p + len)
      p += len
      if (field === 2) m.sourceId = s.toString('utf8')
      else if (field === 3) m.destinationId = s.toString('utf8')
      else if (field === 4) m.namespace = s.toString('utf8')
      else if (field === 6) m.payloadUtf8 = s.toString('utf8')
      else if (field === 7) m.payloadBinary = Buffer.from(s)
    } else if (wire === 1) skip(8)
    else if (wire === 5) skip(4)
    else throw new CastProtocolError(`unsupported wire type ${wire}`)
  }
  for (const required of [2, 3, 4]) if (!seen.has(required)) throw new CastProtocolError(`required field ${required} missing`)
  return m
}

/** Reassembles frames from arbitrary TCP slices. push() throws CastProtocolError on garbage. */
export class FrameReader {
  private buf: Buffer = Buffer.alloc(0)
  private readonly onMessage: (m: CastMessage) => void
  private readonly maxBody: number

  constructor(onMessage: (m: CastMessage) => void, maxBody = MAX_BODY) {
    this.onMessage = onMessage
    this.maxBody = maxBody
  }

  push(chunk: Buffer): void {
    this.buf = this.buf.length > 0 ? Buffer.concat([this.buf, chunk]) : chunk
    for (;;) {
      if (this.buf.length < 4) return
      const len = this.buf.readUInt32BE(0)
      if (len === 0 || len > this.maxBody) throw new CastProtocolError(`bad frame length ${len}`)
      if (this.buf.length < 4 + len) return
      const body = this.buf.subarray(4, 4 + len)
      this.buf = this.buf.subarray(4 + len)
      this.onMessage(decodeMessage(body))
    }
  }
}
