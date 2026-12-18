/**
 * MPEG transport stream muxer for one H.264 and/or one AAC track (program 1). Pure: callers pass
 * access units with 90 kHz timestamps and get 188-byte packets back.
 */
import type { AacConfig, AvcConfig } from './fmp4.ts'

export const TS_PACKET = 188
export const PID_PMT = 0x1000
export const PID_VIDEO = 0x100
export const PID_AUDIO = 0x101

const CLOCK = 90000
const WRAP = 2 ** 33
/** Presentation runs this far behind the PCR so that receivers can buffer a little. */
const PCR_LEAD = Math.round(0.4 * CLOCK)
const PCR_INTERVAL = Math.round(0.08 * CLOCK)
/** Shift applied to every timestamp so that the PCR never starts negative. */
export const TS_BASE = CLOCK

const START_CODE = Buffer.from([0, 0, 0, 1])
const AUD = Buffer.from([0, 0, 0, 1, 0x09, 0xf0])

const CRC_TABLE = ((): Uint32Array => {
  const t = new Uint32Array(256)
  for (let i = 0; i < 256; i++) {
    let c = i << 24
    for (let k = 0; k < 8; k++) c = c & 0x80000000 ? (c << 1) ^ 0x04c11db7 : c << 1
    t[i] = c >>> 0
  }
  return t
})()

export function crc32mpeg(data: Uint8Array): number {
  let crc = 0xffffffff
  for (const b of data) crc = ((crc << 8) ^ CRC_TABLE[((crc >>> 24) ^ b) & 0xff]) >>> 0
  return crc
}

/** Length-prefixed NAL units -> Annex B with AUD first and parameter sets before key frames. */
export function toAnnexB(sample: Buffer, avc: AvcConfig, key: boolean): Buffer {
  const nals: Buffer[] = []
  let pos = 0
  const n = avc.nalLengthSize
  while (pos + n <= sample.length) {
    const len = sample.readUIntBE(pos, n)
    pos += n
    if (len === 0) continue
    if (pos + len > sample.length) break // damaged tail: keep what is intact
    nals.push(sample.subarray(pos, pos + len))
    pos += len
  }
  const type = (b: Buffer): number => b[0] & 0x1f
  const out: Buffer[] = [AUD]
  if (key && !nals.some(b => type(b) === 7)) for (const ps of [...avc.sps, ...avc.pps]) out.push(START_CODE, ps)
  for (const nal of nals) if (type(nal) !== 9) out.push(START_CODE, nal)
  return Buffer.concat(out)
}

export function adtsHeader(aac: AacConfig, payload: number): Buffer {
  const len = payload + 7
  const profile = Math.max(0, Math.min(3, aac.objectType - 1))
  const h = Buffer.alloc(7)
  h[0] = 0xff
  h[1] = 0xf1
  h[2] = (profile << 6) | (aac.sampleRateIndex << 2) | ((aac.channels >> 2) & 1)
  h[3] = ((aac.channels & 3) << 6) | ((len >> 11) & 3)
  h[4] = (len >> 3) & 0xff
  h[5] = ((len & 7) << 5) | 0x1f
  h[6] = 0xfc
  return h
}

function putTimestamp(buf: Buffer, pos: number, prefix: number, value: number): void {
  const v = ((value % WRAP) + WRAP) % WRAP
  const high = Math.floor(v / 2 ** 30) & 7
  const low = v % 2 ** 30
  buf[pos] = (prefix << 4) | (high << 1) | 1
  buf[pos + 1] = (low >> 22) & 0xff
  buf[pos + 2] = ((low >> 14) & 0xfe) | 1
  buf[pos + 3] = (low >> 7) & 0xff
  buf[pos + 4] = ((low << 1) & 0xfe) | 1
}

function pcrField(value: number): Buffer {
  const v = ((value % WRAP) + WRAP) % WRAP
  const b = Buffer.alloc(6)
  b.writeUInt32BE(Math.floor(v / 2), 0)
  b[4] = ((v % 2) << 7) | 0x7e
  return b
}

export class TsMuxer {
  private cc = new Map<number, number>()
  private lastPcr = -Infinity
  private readonly hasVideo: boolean
  private readonly hasAudio: boolean
  private readonly psi: Buffer[]

  constructor(tracks: { video: boolean; audio: boolean }) {
    this.hasVideo = tracks.video
    this.hasAudio = tracks.audio
    this.psi = [this.section(0x00, 1, [0, 1, 0xe0 | (PID_PMT >> 8), PID_PMT & 0xff]), this.pmt()]
  }

  private get pcrPid(): number {
    return this.hasVideo ? PID_VIDEO : PID_AUDIO
  }

  private pmt(): Buffer {
    const body = [0xe0 | (this.pcrPid >> 8), this.pcrPid & 0xff, 0xf0, 0]
    const stream = (type: number, pid: number): void => {
      body.push(type, 0xe0 | (pid >> 8), pid & 0xff, 0xf0, 0)
    }
    if (this.hasVideo) stream(0x1b, PID_VIDEO)
    if (this.hasAudio) stream(0x0f, PID_AUDIO)
    return this.section(0x02, 1, body)
  }

  private section(tableId: number, id: number, body: number[]): Buffer {
    const len = 5 + body.length + 4
    const s = Buffer.from([tableId, 0xb0 | (len >> 8), len & 0xff, id >> 8, id & 0xff, 0xc1, 0, 0, ...body, 0, 0, 0, 0])
    s.writeUInt32BE(crc32mpeg(s.subarray(0, s.length - 4)), s.length - 4)
    return s
  }

  private nextCc(pid: number): number {
    const v = ((this.cc.get(pid) ?? -1) + 1) & 15
    this.cc.set(pid, v)
    return v
  }

  /** PAT + PMT. Receivers can start decoding right after these. */
  tables(): Buffer {
    return Buffer.concat(
      this.psi.map((section, i) => {
        const pid = i === 0 ? 0 : PID_PMT
        const p = Buffer.alloc(TS_PACKET, 0xff)
        p[0] = 0x47
        p[1] = 0x40 | (pid >> 8)
        p[2] = pid & 0xff
        p[3] = 0x10 | this.nextCc(pid)
        p[4] = 0
        section.copy(p, 5)
        return p
      }),
    )
  }

  video(unit: { pts: number; dts: number; key: boolean; annexB: Buffer }): Buffer {
    const head = Buffer.alloc(unit.pts === unit.dts ? 14 : 19)
    this.pesHead(head, 0xe0, 0, unit.pts, unit.dts)
    return this.packetize(PID_VIDEO, [head, unit.annexB], unit.dts, unit.key)
  }

  audio(unit: { pts: number; aac: AacConfig; frame: Buffer }): Buffer {
    const head = Buffer.alloc(14)
    const adts = adtsHeader(unit.aac, unit.frame.length)
    this.pesHead(head, 0xc0, 8 + adts.length + unit.frame.length, unit.pts, unit.pts)
    return this.packetize(PID_AUDIO, [head, adts, unit.frame], unit.pts, true)
  }

  /** `length` 0 = unbounded (allowed for video only). */
  private pesHead(head: Buffer, streamId: number, length: number, pts: number, dts: number): void {
    head.writeUInt32BE(0x100 | streamId, 0)
    head.writeUInt16BE(length <= 0xffff ? length : 0, 4)
    head[6] = 0x84 // data_alignment_indicator
    if (head.length === 19) {
      head[7] = 0xc0
      head[8] = 10
      putTimestamp(head, 9, 3, pts + TS_BASE)
      putTimestamp(head, 14, 1, dts + TS_BASE)
    } else {
      head[7] = 0x80
      head[8] = 5
      putTimestamp(head, 9, 2, pts + TS_BASE)
    }
  }

  private packetize(pid: number, parts: Buffer[], dts: number, randomAccess: boolean): Buffer {
    const payload = Buffer.concat(parts)
    const out: Buffer[] = []
    const pcrBase = dts + TS_BASE - PCR_LEAD
    const pcrDue = pcrBase - this.lastPcr >= PCR_INTERVAL || pcrBase < this.lastPcr
    const ownPcr = pid === this.pcrPid && (pcrDue || pid === PID_VIDEO)
    if (ownPcr) this.lastPcr = pcrBase
    else if (pcrDue && pid !== this.pcrPid) {
      // Video frames can be far apart (still picture): keep the clock running while audio flows.
      out.push(this.pcrOnly(pcrBase))
      this.lastPcr = pcrBase
    }
    let pos = 0
    let first = true
    while (pos < payload.length) {
      const p = Buffer.alloc(TS_PACKET, 0xff)
      p[0] = 0x47
      p[1] = (first ? 0x40 : 0) | (pid >> 8)
      p[2] = pid & 0xff
      const pcr = first && ownPcr
      let af = first && (pcr || randomAccess) ? (pcr ? 8 : 2) : 0 // adaptation field bytes incl. length byte
      const left = payload.length - pos
      if (left < TS_PACKET - 4 - af) af = TS_PACKET - 4 - left
      p[3] = (af > 0 ? 0x30 : 0x10) | this.nextCc(pid)
      if (af > 0) {
        p[4] = af - 1
        if (af > 1) {
          p[5] = (first && randomAccess ? 0x40 : 0) | (pcr ? 0x10 : 0)
          if (pcr) pcrField(pcrBase).copy(p, 6)
        }
      }
      const take = TS_PACKET - 4 - af
      payload.copy(p, 4 + af, pos, pos + take)
      pos += take
      first = false
      out.push(p)
    }
    return Buffer.concat(out)
  }

  private pcrOnly(value: number): Buffer {
    const p = Buffer.alloc(TS_PACKET, 0xff)
    p[0] = 0x47
    p[1] = this.pcrPid >> 8
    p[2] = this.pcrPid & 0xff
    p[3] = 0x20 | (this.cc.get(this.pcrPid) ?? 0) // no payload: the counter does not advance
    p[4] = 183
    p[5] = 0x10
    pcrField(value).copy(p, 6)
    return p
  }
}
