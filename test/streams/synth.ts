/** Builders for synthetic recorder output and readers for what the app makes of it. */
import type { RecorderChunkMeta } from '../../src/shared/engine.ts'

export const u32 = (v: number): Buffer => {
  const b = Buffer.alloc(4)
  b.writeUInt32BE(v >>> 0)
  return b
}
export const u16 = (v: number): Buffer => Buffer.from([v >> 8, v & 0xff])
export const u64 = (v: number): Buffer => {
  const b = Buffer.alloc(8)
  b.writeBigUInt64BE(BigInt(v))
  return b
}
export const box = (type: string, ...body: Buffer[]): Buffer => {
  const content = Buffer.concat(body)
  return Buffer.concat([u32(content.length + 8), Buffer.from(type, 'latin1'), content])
}

export const SPS = Buffer.from([0x67, 0x64, 0x00, 0x2a, 0xac, 0x11])
export const PPS = Buffer.from([0x68, 0xee, 0x3c, 0x80])
export const V = 1
export const A = 2
export const VSCALE = 30000
export const ASCALE = 48000

export function makeInit(o: { video?: boolean; audio?: boolean; width?: number; swapIds?: boolean } = {}): Buffer {
  const { video = true, audio = true, width = 1920, swapIds = false } = o
  const [videoId, audioId] = swapIds ? [A, V] : [V, A]
  const trak = (id: number, handler: string, scale: number, entry: Buffer): Buffer =>
    box('trak',
      box('tkhd', u32(0), u32(0), u32(0), u32(id), Buffer.alloc(68)),
      box('mdia',
        box('mdhd', u32(0), u32(0), u32(0), u32(scale), u32(0), u32(0)),
        box('hdlr', u32(0), u32(0), Buffer.from(handler), Buffer.alloc(13)),
        box('minf', box('stbl', box('stsd', u32(0), u32(1), entry)))))
  const avcC = box('avcC', Buffer.from([1, 0x64, 0x00, 0x2a, 0xff, 0xe1]), u16(SPS.length), SPS, Buffer.from([1]), u16(PPS.length), PPS)
  const avc1 = box('avc1', Buffer.alloc(24), u16(width), u16(1080), Buffer.alloc(50), avcC)
  const asc = Buffer.from([0x11, 0x90]) // AAC-LC, 48 kHz, stereo
  const esds = box('esds', u32(0), Buffer.from([3, 25, 0, 2, 0, 4, 17, 0x40, 0x15, ...new Array(11).fill(0), 5, asc.length, ...asc, 6, 1, 2]))
  const mp4a = box('mp4a', Buffer.alloc(28), esds)
  const trex = (id: number, duration: number, flags: number): Buffer => box('trex', u32(0), u32(id), u32(1), u32(duration), u32(0), u32(flags))
  return Buffer.concat([
    box('ftyp', Buffer.from('isom'), u32(0)),
    box('moov',
      box('mvhd', Buffer.alloc(100)),
      ...(video ? [trak(videoId, 'vide', VSCALE, avc1)] : []),
      ...(audio ? [trak(audioId, 'soun', ASCALE, mp4a)] : []),
      box('mvex', ...(video ? [trex(videoId, 1000, 0x10000)] : []), ...(audio ? [trex(audioId, 1024, 0)] : []))),
  ])
}

export interface SynthSample { data: Buffer; key?: boolean; cto?: number }

export const frame = (key: boolean, fill: number, size = 300): SynthSample => {
  const nal = Buffer.alloc(size, fill)
  nal[0] = key ? 0x65 : 0x41
  return { key, data: Buffer.concat([u32(nal.length), nal]) }
}
export const aac = (fill: number, size = 200): SynthSample => ({ key: true, data: Buffer.alloc(size, fill) })

/** One moof+mdat with one traf per entry. */
export function makeFragment(runs: Array<{ track: number; time: number; samples: SynthSample[] }>, o: { tfdt64?: boolean } = {}): Buffer {
  const { tfdt64 = true } = o
  const build = (offsets: number[]): Buffer =>
    box('moof',
      box('mfhd', u32(0), u32(7)),
      ...runs.map((r, i) =>
        box('traf',
          box('tfhd', u32(0x020000), u32(r.track)),
          tfdt64 ? box('tfdt', u32(0x01000000), u64(r.time)) : box('tfdt', u32(0), u32(r.time)),
          box('trun', u32(0x01000000 | 0x1 | 0x200 | 0x400 | 0x800), u32(r.samples.length), u32(offsets[i]),
            ...r.samples.flatMap(s => [u32(s.data.length), u32(s.key ? 0x02000000 : 0x01010000), u32(s.cto ?? 0)])))))
  const size = build(runs.map(() => 0)).length
  let at = size + 8
  const offsets = runs.map(r => {
    const here = at
    at += r.samples.reduce((n, s) => n + s.data.length, 0)
    return here
  })
  return Buffer.concat([build(offsets), box('mdat', ...runs.flatMap(r => r.samples.map(s => s.data)))])
}

/** One second of 30 fps video (first frame key) and matching audio, in separate moofs. */
export function makeSecond(n: number, o: { video?: boolean; audio?: boolean } = {}): Buffer {
  const { video = true, audio = true } = o
  const parts: Buffer[] = []
  if (audio) {
    const from = Math.ceil((n * ASCALE) / 1024)
    const to = Math.ceil(((n + 1) * ASCALE) / 1024)
    parts.push(makeFragment([{ track: A, time: from * 1024, samples: Array.from({ length: to - from }, (_, i) => aac((from + i) & 0xff)) }]))
  }
  if (video) {
    parts.push(makeFragment([{ track: V, time: n * VSCALE, samples: Array.from({ length: 30 }, (_, i) => frame(i === 0, (n * 30 + i) & 0x7f)) }]))
  }
  return Buffer.concat(parts)
}

/** Produces chunk metadata like the engine does. */
export class MetaSource {
  private generation = 0
  private seq = 0
  restart(): void {
    this.generation++
    this.seq = 0
  }
  next(): RecorderChunkMeta {
    const seq = this.seq++
    return { seq, generation: this.generation, init: seq === 0, timecodeMs: seq * 1000 }
  }
}

// ---- transport stream reader --------------------------------------------------------------------

export interface TsPes { pid: number; pts: number; dts: number; data: Buffer; randomAccess: boolean }

/** Strict parser: throws on lost sync, continuity errors or malformed PES headers. */
export function readTs(ts: Buffer): { pes: TsPes[]; pcrs: number[]; pmt: Array<{ type: number; pid: number }>; firstPids: number[] } {
  if (ts.length % 188 !== 0) throw new Error('not a whole number of packets')
  const cc = new Map<number, number>()
  const open = new Map<number, { parts: Buffer[]; ra: boolean }>()
  const pes: TsPes[] = []
  const pcrs: number[] = []
  const firstPids: number[] = []
  let pmt: Array<{ type: number; pid: number }> = []
  const stamp = (b: Buffer, p: number): number =>
    ((b[p] >> 1) & 7) * 2 ** 30 + (b[p + 1] << 22) + ((b[p + 2] >> 1) << 15) + (b[p + 3] << 7) + (b[p + 4] >> 1)
  const finish = (pid: number): void => {
    const o = open.get(pid)
    if (!o) return
    open.delete(pid)
    const b = Buffer.concat(o.parts)
    if (b.readUIntBE(0, 3) !== 1) throw new Error('PES start code missing')
    const declared = b.readUInt16BE(4)
    if (declared && declared !== b.length - 6) throw new Error(`PES length ${declared} but ${b.length - 6} bytes`)
    const pts = stamp(b, 9)
    const dts = b[7] >> 6 === 3 ? stamp(b, 14) : pts
    pes.push({ pid, pts, dts, data: b.subarray(9 + b[8]), randomAccess: o.ra })
  }
  for (let at = 0; at < ts.length; at += 188) {
    const p = ts.subarray(at, at + 188)
    if (p[0] !== 0x47) throw new Error('sync byte missing')
    const pid = ((p[1] & 0x1f) << 8) | p[2]
    if (firstPids.length < 4) firstPids.push(pid)
    const hasPayload = (p[3] & 0x10) !== 0
    const prev = cc.get(pid)
    const now = p[3] & 15
    if (prev !== undefined && now !== (hasPayload ? (prev + 1) & 15 : prev)) throw new Error(`continuity error on pid ${pid}`)
    cc.set(pid, now)
    let body = 4
    let ra = false
    if (p[3] & 0x20) {
      body = 5 + p[4]
      if (p[4] > 0) {
        ra = (p[5] & 0x40) !== 0
        if (p[5] & 0x10) pcrs.push(p.readUInt32BE(6) * 2 + (p[10] >> 7))
      }
    }
    if (!hasPayload) continue
    const payload = p.subarray(body)
    if (pid === 0) continue
    if (pid === 0x1000) {
      const s = payload.subarray(1)
      const end = 3 + (((s[1] & 15) << 8) | s[2]) - 4
      pmt = []
      for (let q = 12; q < end; q += 5) pmt.push({ type: s[q], pid: ((s[q + 1] & 31) << 8) | s[q + 2] })
      continue
    }
    if (p[1] & 0x40) {
      finish(pid)
      open.set(pid, { parts: [], ra })
    }
    open.get(pid)?.parts.push(payload)
  }
  for (const pid of [...open.keys()]) finish(pid)
  return { pes, pcrs, pmt, firstPids }
}

/** Splits Annex B data into NAL units. */
export function nals(b: Buffer): Buffer[] {
  const out: Buffer[] = []
  let at = b.indexOf(Buffer.from([0, 0, 0, 1]))
  while (at >= 0) {
    const next = b.indexOf(Buffer.from([0, 0, 0, 1]), at + 4)
    out.push(b.subarray(at + 4, next < 0 ? b.length : next))
    at = next
  }
  return out
}

// ---- WebM ---------------------------------------------------------------------------------------

const el = (id: number[], ...body: Buffer[]): Buffer => {
  const c = Buffer.concat(body)
  return Buffer.concat([Buffer.from(id), Buffer.from([0x10 | (c.length >>> 24), (c.length >> 16) & 255, (c.length >> 8) & 255, c.length & 255]), c])
}
const UNKNOWN = Buffer.from([0x01, 255, 255, 255, 255, 255, 255, 255])

export function webmHeader(width = 100, uid = 1, videoNumber = 1): Buffer {
  return Buffer.concat([
    el([0x1a, 0x45, 0xdf, 0xa3], Buffer.from([0x42, 0x82, 0x84, 0x77, 0x65, 0x62, 0x6d])),
    Buffer.from([0x18, 0x53, 0x80, 0x67]), UNKNOWN,
    el([0x15, 0x49, 0xa9, 0x66], el([0x2a, 0xd7, 0xb1], Buffer.from([0x0f, 0x42, 0x40]))),
    el([0x16, 0x54, 0xae, 0x6b],
      el([0xae], el([0xd7], Buffer.from([videoNumber])), el([0x73, 0xc5], Buffer.from([uid])), el([0x83], Buffer.from([1])), el([0xb0], Buffer.from([width]))),
      el([0xae], el([0xd7], Buffer.from([3 - videoNumber])), el([0x73, 0xc5], Buffer.from([uid + 1])), el([0x83], Buffer.from([2])))),
  ])
}
export const webmCluster = (time: number): Buffer =>
  Buffer.concat([Buffer.from([0x1f, 0x43, 0xb6, 0x75]), UNKNOWN, el([0xe7], u16(time))])
export const webmBlock = (track: number, rel: number, key: boolean, fill: number): Buffer =>
  el([0xa3], Buffer.from([0x80 | track, (rel >> 8) & 255, rel & 255, key ? 0x80 : 0]), Buffer.alloc(50, fill))
