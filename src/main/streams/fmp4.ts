/**
 * Small fragmented-MP4 reader for what MediaRecorder produces: `ftyp`+`moov` followed by
 * `moof`+`mdat` pairs. Pure functions over Buffers, no I/O. Every read is bounds-checked because a
 * malformed stream must surface as an error, not as garbage sent to a TV.
 */

export interface AvcConfig {
  /** Bytes of the NAL length prefix inside samples (1, 2 or 4). */
  nalLengthSize: number
  sps: Buffer[]
  pps: Buffer[]
  width: number
  height: number
}

export interface AacConfig {
  objectType: number
  sampleRateIndex: number
  sampleRate: number
  channels: number
}

export interface Mp4Track {
  id: number
  kind: 'video' | 'audio' | 'other'
  timescale: number
  /** RFC 6381 string, e.g. `avc1.64002a`, `mp4a.40.2`, `opus`. */
  codec: string
  avc: AvcConfig | null
  aac: AacConfig | null
  defaultDuration: number
  defaultSize: number
  defaultFlags: number
}

export interface Mp4Init {
  /** `ftyp` + `moov` bytes as recorded. */
  data: Buffer
  tracks: Mp4Track[]
  /**
   * Equal signatures mean a decoder configured by one init segment can play the other's fragments
   * once their track ids are mapped: MediaRecorder numbers tracks by which one delivered first.
   */
  signature: string
}

export interface Mp4Sample {
  trackId: number
  /** Decode time in track timescale units. */
  dts: number
  /** Composition offset (pts - dts) in track timescale units. */
  cto: number
  duration: number
  key: boolean
  data: Buffer
}

export interface Mp4Run {
  trackId: number
  /** tfdt value. */
  baseTime: number
  /** Sum of the sample durations. */
  duration: number
  samples: Mp4Sample[]
  /** Where the track id sits inside Mp4Fragment.data. */
  trackIdPos: number
  /** Where the tfdt value sits inside Mp4Fragment.data (-1 when the box is missing). */
  tfdtPos: number
  tfdtVersion: number
}

export interface Mp4Fragment {
  /** `moof` + `mdat`. */
  data: Buffer
  runs: Mp4Run[]
  /** Position of the mfhd sequence number inside `data` (-1 when missing). */
  sequencePos: number
}

export type Mp4Item = { type: 'init'; init: Mp4Init } | { type: 'fragment'; fragment: Mp4Fragment }

export class Mp4Error extends Error {}

const MAX_BOX_BYTES = 64 * 1024 * 1024
const AAC_RATES = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350]

interface Box {
  type: string
  /** Offset of the box header / payload / end in the buffer it was read from. */
  start: number
  body: number
  end: number
}

function* boxes(buf: Buffer, from: number, to: number): Generator<Box> {
  let pos = from
  while (pos + 8 <= to) {
    let size = buf.readUInt32BE(pos)
    const type = buf.toString('latin1', pos + 4, pos + 8)
    let header = 8
    if (size === 1) {
      if (pos + 16 > to) throw new Mp4Error(`truncated ${type} box`)
      size = Number(buf.readBigUInt64BE(pos + 8))
      header = 16
    } else if (size === 0) {
      size = to - pos
    }
    if (size < header || pos + size > to) throw new Mp4Error(`bad size of ${type} box`)
    yield { type, start: pos, body: pos + header, end: pos + size }
    pos += size
  }
}

function child(buf: Buffer, parent: Box | null, type: string, skip = 0): Box | null {
  if (!parent || parent.body + skip > parent.end) return null
  for (const b of boxes(buf, parent.body + skip, parent.end)) if (b.type === type) return b
  return null
}

function need(box: Box, bytes: number): void {
  if (box.body + bytes > box.end) throw new Mp4Error(`truncated ${box.type} box`)
}

// ---- init segment -------------------------------------------------------------------------------

function parseAvcC(buf: Buffer, box: Box, width: number, height: number): { avc: AvcConfig; codec: string } {
  need(box, 7)
  const profile = buf.subarray(box.body + 1, box.body + 4).toString('hex')
  const nalLengthSize = (buf[box.body + 4] & 3) + 1
  let pos = box.body + 5
  const read = (count: number): Buffer[] => {
    const out: Buffer[] = []
    for (let i = 0; i < count; i++) {
      if (pos + 2 > box.end) throw new Mp4Error('truncated avcC')
      const len = buf.readUInt16BE(pos)
      pos += 2
      if (pos + len > box.end) throw new Mp4Error('truncated avcC')
      out.push(Buffer.from(buf.subarray(pos, pos + len)))
      pos += len
    }
    return out
  }
  const sps = read(buf[pos++] & 0x1f)
  const pps = pos < box.end ? read(buf[pos++]) : []
  return { avc: { nalLengthSize, sps, pps, width, height }, codec: `avc1.${profile}` }
}

export function parseAudioSpecificConfig(asc: Buffer): AacConfig {
  let bit = 0
  const bits = (n: number): number => {
    let v = 0
    for (let i = 0; i < n; i++, bit++) {
      if (bit >> 3 >= asc.length) throw new Mp4Error('truncated AudioSpecificConfig')
      v = (v << 1) | ((asc[bit >> 3] >> (7 - (bit & 7))) & 1)
    }
    return v
  }
  const type = (): number => {
    const t = bits(5)
    return t === 31 ? 32 + bits(6) : t
  }
  let sampleRate = 0
  const rate = (): number => {
    const index = bits(4)
    sampleRate = index === 15 ? bits(24) : (AAC_RATES[index] ?? 0)
    return index
  }
  let objectType = type()
  let sampleRateIndex = rate()
  const channels = bits(4)
  if (objectType === 5 || objectType === 29) {
    // Explicit SBR/PS signalling: ADTS describes the AAC-LC core, whose rate came first.
    const coreRate = sampleRate
    const coreIndex = sampleRateIndex
    rate()
    objectType = type()
    sampleRate = coreRate
    sampleRateIndex = coreIndex
  }
  if (sampleRateIndex === 15) {
    sampleRateIndex = AAC_RATES.indexOf(sampleRate)
    if (sampleRateIndex < 0) throw new Mp4Error(`unsupported AAC sample rate ${sampleRate}`)
  }
  if (!sampleRate) throw new Mp4Error('invalid AAC sample rate')
  return { objectType, sampleRateIndex, sampleRate, channels }
}

function parseEsds(buf: Buffer, box: Box): { aac: AacConfig | null; codec: string } {
  let pos = box.body + 4
  const byte = (): number => {
    if (pos >= box.end) throw new Mp4Error('truncated esds')
    return buf[pos++]
  }
  const header = (): { tag: number; len: number } => {
    const tag = byte()
    let len = 0
    for (let i = 0; i < 4; i++) {
      const b = byte()
      len = (len << 7) | (b & 0x7f)
      if (!(b & 0x80)) break
    }
    return { tag, len }
  }
  if (header().tag !== 3) throw new Mp4Error('esds without ES descriptor')
  pos += 2
  const flags = byte()
  if (flags & 0x80) pos += 2
  if (flags & 0x40) pos += byte()
  if (flags & 0x20) pos += 2
  if (header().tag !== 4) throw new Mp4Error('esds without decoder config')
  const oti = byte()
  pos += 12
  if (oti !== 0x40 || pos >= box.end) return { aac: null, codec: `mp4a.${oti.toString(16)}` }
  const info = header()
  if (info.tag !== 5 || pos + info.len > box.end) throw new Mp4Error('esds without decoder specific info')
  const aac = parseAudioSpecificConfig(buf.subarray(pos, pos + info.len))
  return { aac, codec: `mp4a.40.${aac.objectType}` }
}

function parseTrack(buf: Buffer, trak: Box): { track: Mp4Track; stsd: string } | null {
  const mdia = child(buf, trak, 'mdia')
  const tkhd = child(buf, trak, 'tkhd')
  const mdhd = child(buf, mdia, 'mdhd')
  const hdlr = child(buf, mdia, 'hdlr')
  const stsd = child(buf, child(buf, child(buf, mdia, 'minf'), 'stbl'), 'stsd')
  if (!tkhd || !mdhd || !hdlr || !stsd) return null
  need(tkhd, 24)
  need(mdhd, 24)
  need(hdlr, 12)
  const id = buf.readUInt32BE(tkhd.body + (buf[tkhd.body] === 1 ? 20 : 12))
  const timescale = buf.readUInt32BE(mdhd.body + (buf[mdhd.body] === 1 ? 20 : 12))
  if (!timescale) throw new Mp4Error('track without timescale')
  const handler = buf.toString('latin1', hdlr.body + 8, hdlr.body + 12)
  const track: Mp4Track = {
    id, timescale, kind: handler === 'vide' ? 'video' : handler === 'soun' ? 'audio' : 'other',
    codec: '', avc: null, aac: null, defaultDuration: 0, defaultSize: 0, defaultFlags: 0,
  }
  need(stsd, 8)
  const entry = boxes(buf, stsd.body + 8, stsd.end).next().value as Box | undefined
  if (!entry) return null
  track.codec = entry.type.toLowerCase()
  if (track.kind === 'video') {
    need(entry, 78)
    const avcC = child(buf, entry, 'avcC', 78)
    if (avcC) {
      const parsed = parseAvcC(buf, avcC, buf.readUInt16BE(entry.body + 24), buf.readUInt16BE(entry.body + 26))
      track.avc = parsed.avc
      track.codec = parsed.codec
    }
  } else if (track.kind === 'audio') {
    need(entry, 28)
    const esds = child(buf, entry, 'esds', 28)
    if (esds) Object.assign(track, parseEsds(buf, esds))
  }
  return { track, stsd: buf.toString('base64', stsd.body, stsd.end) }
}

export function parseInit(data: Buffer): Mp4Init {
  const moov = child(data, { type: 'file', start: 0, body: 0, end: data.length }, 'moov')
  if (!moov) throw new Mp4Error('init segment without moov')
  const tracks: Mp4Track[] = []
  const stsd = new Map<Mp4Track, string>()
  for (const box of boxes(data, moov.body, moov.end)) {
    if (box.type !== 'trak') continue
    const parsed = parseTrack(data, box)
    if (!parsed) continue
    tracks.push(parsed.track)
    stsd.set(parsed.track, parsed.stsd)
  }
  if (tracks.length === 0) throw new Mp4Error('init segment without tracks')
  const mvex = child(data, moov, 'mvex')
  if (mvex) {
    for (const box of boxes(data, mvex.body, mvex.end)) {
      if (box.type !== 'trex') continue
      need(box, 24)
      const track = tracks.find(t => t.id === data.readUInt32BE(box.body + 4))
      if (!track) continue
      track.defaultDuration = data.readUInt32BE(box.body + 12)
      track.defaultSize = data.readUInt32BE(box.body + 16)
      track.defaultFlags = data.readUInt32BE(box.body + 20)
    }
  }
  const signature = tracks
    .map(t => [t.kind, t.timescale, t.defaultDuration, t.defaultSize, t.defaultFlags, stsd.get(t)].join('/'))
    .sort()
    .join('|')
  return { data, tracks, signature }
}

// ---- fragments ----------------------------------------------------------------------------------

function isSync(flags: number): boolean {
  // sample_depends_on == 2 ("does not depend on others") also marks an I frame.
  return (flags & 0x10000) === 0 || ((flags >>> 24) & 3) === 2
}

function readTfdt(buf: Buffer, pos: number, version: number): number {
  return version === 1 ? Number(buf.readBigUInt64BE(pos)) : buf.readUInt32BE(pos)
}

/** Parses one `moof`+`mdat` pair. `streamOffset` is the absolute position of the moof in the stream. */
export function parseFragment(data: Buffer, init: Mp4Init, streamOffset = 0): Mp4Fragment {
  const moof = boxes(data, 0, data.length).next().value as Box | undefined
  if (!moof || moof.type !== 'moof') throw new Mp4Error('fragment does not start with moof')
  const mfhd = child(data, moof, 'mfhd')
  const runs: Mp4Run[] = []
  let implicitBase = 0 // end of the previous traf's data when no base is given
  for (const traf of boxes(data, moof.body, moof.end)) {
    if (traf.type !== 'traf') continue
    const tfhd = child(data, traf, 'tfhd')
    if (!tfhd) throw new Mp4Error('traf without tfhd')
    need(tfhd, 8)
    const flags = data.readUInt32BE(tfhd.body) & 0xffffff
    const trackId = data.readUInt32BE(tfhd.body + 4)
    const track = init.tracks.find(t => t.id === trackId)
    if (!track) continue
    let pos = tfhd.body + 8
    const optional = (flag: number): number | null => {
      if (!(flags & flag)) return null
      if (pos + 4 > tfhd.end) throw new Mp4Error('truncated tfhd')
      const v = data.readUInt32BE(pos)
      pos += 4
      return v
    }
    let base = flags & 0x20000 ? 0 : implicitBase
    if (flags & 0x1) {
      if (pos + 8 > tfhd.end) throw new Mp4Error('truncated tfhd')
      base = Number(data.readBigUInt64BE(pos)) - streamOffset
      pos += 8
    }
    optional(0x2)
    const defDuration = optional(0x8) ?? track.defaultDuration
    const defSize = optional(0x10) ?? track.defaultSize
    const defFlags = optional(0x20) ?? track.defaultFlags

    const tfdt = child(data, traf, 'tfdt')
    let tfdtVersion = 0
    let baseTime = 0
    if (tfdt) {
      tfdtVersion = data[tfdt.body]
      need(tfdt, tfdtVersion === 1 ? 12 : 8)
      baseTime = readTfdt(data, tfdt.body + 4, tfdtVersion)
    }
    const run: Mp4Run = {
      trackId, baseTime, duration: 0, samples: [], tfdtPos: tfdt ? tfdt.body + 4 : -1, tfdtVersion,
      trackIdPos: tfhd.body + 4,
    }
    let dataPos = base
    for (const trun of boxes(data, traf.body, traf.end)) {
      if (trun.type !== 'trun') continue
      need(trun, 8)
      const version = data[trun.body]
      const tf = data.readUInt32BE(trun.body) & 0xffffff
      const count = data.readUInt32BE(trun.body + 4)
      let p = trun.body + 8
      if (tf & 0x1) {
        need(trun, 12)
        dataPos = base + data.readInt32BE(p)
        p += 4
      }
      let firstFlags: number | null = null
      if (tf & 0x4) {
        if (p + 4 > trun.end) throw new Mp4Error('truncated trun')
        firstFlags = data.readUInt32BE(p)
        p += 4
      }
      const perSample = 4 * [0x100, 0x200, 0x400, 0x800].filter(f => tf & f).length
      if (p + count * perSample > trun.end || (perSample === 0 && count > data.length)) throw new Mp4Error('truncated trun')
      for (let i = 0; i < count; i++) {
        let duration = defDuration
        let size = defSize
        let sampleFlags = i === 0 && firstFlags !== null ? firstFlags : defFlags
        let cto = 0
        if (tf & 0x100) { duration = data.readUInt32BE(p); p += 4 }
        if (tf & 0x200) { size = data.readUInt32BE(p); p += 4 }
        if (tf & 0x400) { sampleFlags = data.readUInt32BE(p); p += 4 }
        if (tf & 0x800) { cto = version === 0 ? data.readUInt32BE(p) : data.readInt32BE(p); p += 4 }
        if (dataPos < 0 || dataPos + size > data.length) throw new Mp4Error('sample outside of mdat')
        run.samples.push({
          trackId, dts: baseTime + run.duration, cto, duration,
          key: track.kind !== 'video' || isSync(sampleFlags),
          data: data.subarray(dataPos, dataPos + size),
        })
        run.duration += duration
        dataPos += size
      }
    }
    implicitBase = dataPos
    runs.push(run)
  }
  return { data, runs, sequencePos: mfhd ? mfhd.body + 4 : -1 }
}

/**
 * Copy of a fragment whose decode times are shifted by `offsetSec`, whose sequence number is
 * `sequence` and whose tracks carry the ids of `target` (the init segment the receivers have).
 * Returns null when the shifted time does not fit the box (32-bit tfdt).
 */
export function rebaseFragment(
  fragment: Mp4Fragment, init: Mp4Init, offsetSec: number, sequence: number, target: Mp4Init = init,
): Buffer | null {
  const out = Buffer.from(fragment.data)
  if (fragment.sequencePos >= 0) out.writeUInt32BE(sequence >>> 0, fragment.sequencePos)
  for (const run of fragment.runs) {
    const track = init.tracks.find(t => t.id === run.trackId)
    const id = target.tracks.find(t => t.kind === track?.kind)?.id
    if (id !== undefined) out.writeUInt32BE(id, run.trackIdPos)
    if (!track || run.tfdtPos < 0) return offsetSec === 0 ? out : null
    const value = run.baseTime + Math.round(offsetSec * track.timescale)
    if (value < 0) return null
    if (run.tfdtVersion === 1) out.writeBigUInt64BE(BigInt(value), run.tfdtPos)
    else if (value <= 0xffffffff) out.writeUInt32BE(value, run.tfdtPos)
    else return null
  }
  return out
}

/** Incremental parser: feed recorder chunks in order, get whole init segments and fragments. */
export class Mp4StreamParser {
  private pending: Buffer = Buffer.alloc(0)
  /** Absolute stream position of pending[0]. */
  private position = 0
  private ftyp: Buffer | null = null
  private moof: { data: Buffer; at: number } | null = null
  private init: Mp4Init | null = null

  push(chunk: Buffer): Mp4Item[] {
    this.pending = this.pending.length ? Buffer.concat([this.pending, chunk]) : chunk
    const out: Mp4Item[] = []
    let pos = 0
    while (pos + 8 <= this.pending.length) {
      let size = this.pending.readUInt32BE(pos)
      const type = this.pending.toString('latin1', pos + 4, pos + 8)
      if (size === 1) {
        if (pos + 16 > this.pending.length) break
        size = Number(this.pending.readBigUInt64BE(pos + 8))
        if (size < 16) throw new Mp4Error(`bad size of ${type} box`)
      }
      // Size 0 ("until the end of the file") can never complete in a live stream.
      if (size < 8 || size > MAX_BOX_BYTES) throw new Mp4Error(`bad size of ${type} box`)
      if (pos + size > this.pending.length) break
      this.box(type, this.pending.subarray(pos, pos + size), this.position + pos, out)
      pos += size
    }
    if (pos > 0) {
      this.position += pos
      this.pending = this.pending.subarray(pos)
    }
    return out
  }

  private box(type: string, data: Buffer, at: number, out: Mp4Item[]): void {
    if (type === 'ftyp') this.ftyp = data
    else if (type === 'moov') {
      this.init = parseInit(Buffer.concat(this.ftyp ? [this.ftyp, data] : [data]))
      out.push({ type: 'init', init: this.init })
    } else if (type === 'moof') this.moof = { data, at }
    else if (type === 'mdat' && this.moof) {
      if (!this.init) throw new Mp4Error('fragment before init segment')
      const { data: moof, at: moofAt } = this.moof
      this.moof = null
      out.push({ type: 'fragment', fragment: parseFragment(Buffer.concat([moof, data]), this.init, moofAt) })
    }
  }
}
