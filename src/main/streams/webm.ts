/**
 * Incremental reader for live WebM/Matroska as written by MediaRecorder. Chunks are not cluster
 * aligned, so to let receivers join late (and to continue one HTTP response across a recorder
 * restart) the stream is taken apart into its header and single blocks, and put together again
 * with clusters that start at key frames.
 */

export interface WebmInit {
  /** EBML header + Segment (unknown size) + Info + Tracks. */
  data: Buffer
  /** Independent of track numbers, which follow the order in which tracks delivered data. */
  signature: string
  /** Track number -> type (1 video, 2 audio). */
  tracks: Map<number, number>
  videoTrack: number | null
  /** Nanoseconds per timecode tick. */
  timestampScale: number
}

export interface WebmBlock {
  track: number
  /** Absolute time in ticks. */
  time: number
  key: boolean
  /** Complete SimpleBlock or BlockGroup element. */
  data: Buffer
  /** Position of the int16 relative timecode inside `data`. */
  timePos: number
}

export type WebmItem = { type: 'init'; init: WebmInit } | { type: 'block'; block: WebmBlock }

export class WebmError extends Error {}

const ID = {
  ebml: 0x1a45dfa3, segment: 0x18538067, info: 0x1549a966, tracks: 0x1654ae6b, cluster: 0x1f43b675,
  timecode: 0xe7, simpleBlock: 0xa3, blockGroup: 0xa0, block: 0xa1, reference: 0xfb,
  timestampScale: 0x2ad7b1, trackEntry: 0xae, trackNumber: 0xd7, trackType: 0x83, trackUid: 0x73c5,
}
const MAX_ELEMENT = 64 * 1024 * 1024
/** Segment header with unknown size. */
const SEGMENT = Buffer.from([0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])

interface Head {
  id: number
  /** -1 = unknown. */
  size: number
  header: number
}

/** Reads an element header; null when more bytes are needed. */
function readHead(buf: Buffer, pos: number, end: number): Head | null {
  if (pos >= end) return null
  const idLen = Math.clz32(buf[pos]) - 23
  if (idLen > 4) throw new WebmError('invalid element id')
  if (pos + idLen >= end) return null
  const id = buf.readUIntBE(pos, idLen)
  const p = pos + idLen
  const sizeLen = Math.clz32(buf[p]) - 23
  if (sizeLen > 8) throw new WebmError('invalid element size')
  if (p + sizeLen > end) return null
  let size = buf[p] & (0xff >> sizeLen)
  let ones = size === 0xff >> sizeLen
  for (let i = 1; i < sizeLen; i++) {
    size = size * 256 + buf[p + i]
    if (buf[p + i] !== 0xff) ones = false
  }
  return { id, size: ones ? -1 : size, header: idLen + sizeLen }
}

function* children(buf: Buffer, from: number, to: number): Generator<{ id: number; start: number; body: number; end: number }> {
  let pos = from
  while (pos < to) {
    const h = readHead(buf, pos, to)
    if (!h || h.size < 0 || pos + h.header + h.size > to) throw new WebmError('truncated element')
    yield { id: h.id, start: pos, body: pos + h.header, end: pos + h.header + h.size }
    pos += h.header + h.size
  }
}

function uint(buf: Buffer, from: number, to: number): number {
  let v = 0
  for (let i = from; i < to; i++) v = v * 256 + buf[i]
  return v
}

export class WebmStreamParser {
  private pending: Buffer = Buffer.alloc(0)
  private ebml: Buffer | null = null
  private info: Buffer | null = null
  private init: WebmInit | null = null
  private clusterTime = 0

  push(chunk: Buffer): WebmItem[] {
    this.pending = this.pending.length ? Buffer.concat([this.pending, chunk]) : chunk
    const out: WebmItem[] = []
    let pos = 0
    for (;;) {
      const h = readHead(this.pending, pos, this.pending.length)
      if (!h) break
      if (h.id === ID.segment || h.id === ID.cluster) {
        // Containers are entered, not buffered: their children follow at this same level.
        pos += h.header
        continue
      }
      if (h.size < 0 || h.size > MAX_ELEMENT) throw new WebmError('unexpected element size')
      const end = pos + h.header + h.size
      if (end > this.pending.length) break
      this.element(h.id, this.pending.subarray(pos, end), h.header, out)
      pos = end
    }
    if (pos > 0) this.pending = this.pending.subarray(pos)
    return out
  }

  private element(id: number, data: Buffer, header: number, out: WebmItem[]): void {
    switch (id) {
      case ID.ebml:
        this.ebml = data
        break
      case ID.info:
        this.info = data
        break
      case ID.tracks:
        this.init = this.makeInit(data, header)
        out.push({ type: 'init', init: this.init })
        break
      case ID.timecode:
        this.clusterTime = uint(data, header, data.length)
        break
      case ID.simpleBlock:
        out.push({ type: 'block', block: this.makeBlock(data, data, header, null) })
        break
      case ID.blockGroup: {
        let block: { body: number } | null = null
        let key = true
        for (const c of children(data, header, data.length)) {
          if (c.id === ID.block) block = c
          if (c.id === ID.reference) key = false
        }
        if (block) out.push({ type: 'block', block: this.makeBlock(data, data, block.body, key) })
        break
      }
    }
  }

  private makeBlock(data: Buffer, buf: Buffer, body: number, key: boolean | null): WebmBlock {
    if (!this.init) throw new WebmError('block before tracks')
    const trackLen = body < buf.length ? Math.clz32(buf[body]) - 23 : 9
    if (trackLen > 4 || body + trackLen + 3 > buf.length) throw new WebmError('truncated block')
    const track = uint(buf, body, body + trackLen) - 2 ** (7 * trackLen)
    const timePos = body + trackLen
    return {
      track, time: this.clusterTime + buf.readInt16BE(timePos),
      key: key ?? (buf[timePos + 2] & 0x80) !== 0, data, timePos,
    }
  }

  private makeInit(tracks: Buffer, header: number): WebmInit {
    let videoTrack: number | null = null
    let timestampScale = 1_000_000
    const signature: string[] = []
    const numbers = new Map<number, number>()
    for (const entry of children(tracks, header, tracks.length)) {
      if (entry.id !== ID.trackEntry) continue
      let number = 0
      let type = 0
      const parts: string[] = []
      for (const c of children(tracks, entry.body, entry.end)) {
        if (c.id === ID.trackNumber) number = uint(tracks, c.body, c.end)
        if (c.id === ID.trackType) type = uint(tracks, c.body, c.end)
        // The UID is random for every recording and irrelevant for decoding.
        if (c.id !== ID.trackUid && c.id !== ID.trackNumber) parts.push(tracks.toString('base64', c.start, c.end))
      }
      numbers.set(number, type)
      signature.push(`${type}:${parts.join(',')}`)
      if (type === 1 && videoTrack === null) videoTrack = number
    }
    if (this.info) {
      const h = readHead(this.info, 0, this.info.length)
      if (h) {
        for (const c of children(this.info, h.header, this.info.length)) {
          if (c.id === ID.timestampScale) timestampScale = uint(this.info, c.body, c.end) || timestampScale
        }
      }
    }
    signature.sort()
    signature.push(String(timestampScale))
    return {
      data: Buffer.concat([this.ebml ?? Buffer.alloc(0), SEGMENT, this.info ?? Buffer.alloc(0), tracks]),
      signature: signature.join('|'), tracks: numbers, videoTrack, timestampScale,
    }
  }
}

/** Cluster header (unknown size) at `time` ticks. */
export function clusterHeader(time: number): Buffer {
  const b = Buffer.alloc(22)
  b.set([0x1f, 0x43, 0xb6, 0x75, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xe7, 0x88], 0)
  b.writeBigUInt64BE(BigInt(Math.max(0, Math.round(time))), 14)
  return b
}

/** Copy of a block placed `relative` ticks after its cluster, on track `number`. */
export function retimeBlock(block: WebmBlock, relative: number, number = block.track): Buffer {
  const out = Buffer.from(block.data)
  // MediaRecorder's one or two tracks always have single-byte numbers.
  if (number !== block.track && number < 127 && block.track < 127) out[block.timePos - 1] = 0x80 | number
  out.writeInt16BE(Math.max(-32768, Math.min(32767, Math.round(relative))), block.timePos)
  return out
}
