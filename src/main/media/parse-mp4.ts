/**
 * ISO base media (MP4, M4A, MOV, 3GP) header reader: walks box headers with small reads and only
 * loads the boxes it needs (mvhd, tkhd, mdhd, hdlr, stsd, ilst), never the sample tables.
 */
import type { AudioStream, Container, ProbeInfo, SubtitleStream, VideoStream } from './formats.ts'
import { emptyInfo, mimeFor, normalizeLanguage } from './formats.ts'
import type { ByteSource } from './source.ts'
import { ascii, positive, u16be, u32be, u64be, u8 } from './source.ts'

interface Box {
  type: string
  /** Start of the box header. */
  start: number
  /** Start of the payload. */
  body: number
  end: number
}

const MAX_TOP_LEVEL = 4096
const MAX_CHILDREN = 512
/** Biggest box payload loaded in one piece (stsd, hdlr, ilst entries). */
const MAX_BODY = 1024 * 1024

export const HEIF_BRANDS = new Set(['heic', 'heix', 'heim', 'heis', 'hevc', 'hevx', 'mif1', 'msf1', 'avif', 'avis'])

/** Children of the byte range [start, end), at most `limit`. Stops quietly at damaged headers. */
async function children(src: ByteSource, start: number, end: number, limit = MAX_CHILDREN): Promise<Box[]> {
  const out: Box[] = []
  let pos = start
  end = Math.min(end, src.size)
  while (pos + 8 <= end && out.length < limit) {
    const h = await src.read(pos, 16)
    if (h.length < 8) break
    let size = u32be(h, 0)
    const type = ascii(h, 4, 8)
    let header = 8
    if (size === 1) {
      if (h.length < 16) break
      size = u64be(h, 8)
      header = 16
    } else if (size === 0) {
      size = end - pos
    }
    if (size < header) break
    const boxEnd = Math.min(end, pos + size)
    out.push({ type, start: pos, body: pos + header, end: boxEnd })
    pos += size
  }
  return out
}

async function body(src: ByteSource, box: Box, max = MAX_BODY): Promise<Buffer> {
  return src.read(box.body, Math.min(box.end - box.body, max))
}

/** Sub-boxes inside an already loaded payload. */
function inner(b: Buffer, start: number, limit = 64): Array<{ type: string; body: Buffer }> {
  const out: Array<{ type: string; body: Buffer }> = []
  let pos = start
  while (pos + 8 <= b.length && out.length < limit) {
    let size = u32be(b, pos)
    let header = 8
    if (size === 1) {
      size = u64be(b, pos + 8)
      header = 16
    } else if (size === 0) size = b.length - pos
    if (size < header) break
    out.push({ type: ascii(b, pos + 4, pos + 8), body: b.subarray(pos + header, Math.min(b.length, pos + size)) })
    pos += size
  }
  return out
}

function find(boxes: Box[], type: string): Box | undefined {
  return boxes.find(b => b.type === type)
}

export interface Mp4Brand {
  major: string
  compatible: string[]
}

export async function readBrand(src: ByteSource): Promise<Mp4Brand | null> {
  const h = await src.read(0, 64)
  if (h.length < 12 || ascii(h, 4, 8) !== 'ftyp') return null
  const size = Math.min(u32be(h, 0), h.length)
  const compatible: string[] = []
  for (let o = 16; o + 4 <= size; o += 4) compatible.push(ascii(h, o, o + 4))
  return { major: ascii(h, 8, 12), compatible }
}

/** True when the first box looks like an ISO BMFF file (ftyp, or a QuickTime file starting with moov/mdat/wide/free). */
export function looksLikeIsoBmff(head: Buffer): boolean {
  const type = ascii(head, 4, 8)
  return ['ftyp', 'moov', 'mdat', 'wide', 'free', 'skip', 'pnot'].includes(type) && u32be(head, 0) >= 8
}

interface TrackInfo {
  handler: string
  language?: string
  sampleType?: string
  video?: VideoStream
  audio?: AudioStream
  name?: string
  tkhdWidth?: number
  tkhdHeight?: number
  durationSec?: number
}

function mdhdInfo(b: Buffer): { language?: string; durationSec?: number } {
  const version = u8(b, 0)
  const timescale = version === 1 ? u32be(b, 20) : u32be(b, 12)
  const duration = version === 1 ? u64be(b, 24) : u32be(b, 16)
  const packed = version === 1 ? u16be(b, 32) : u16be(b, 20)
  let language: string | undefined
  if (packed !== 0 && packed !== 0x7fff) {
    const code = String.fromCharCode(((packed >> 10) & 31) + 0x60, ((packed >> 5) & 31) + 0x60, (packed & 31) + 0x60)
    if (/^[a-z]{3}$/.test(code)) language = normalizeLanguage(code)
  }
  return { language, durationSec: timescale > 0 ? positive(duration / timescale) : undefined }
}

const AC3_CHANNELS = [2, 1, 2, 3, 3, 4, 4, 5]

/** Reads bits MSB first from a buffer. */
class Bits {
  private pos = 0
  private readonly b: Buffer
  constructor(b: Buffer) {
    this.b = b
  }
  read(n: number): number {
    let v = 0
    for (let i = 0; i < n; i++) {
      const byte = this.b[this.pos >> 3] ?? 0
      v = v * 2 + ((byte >> (7 - (this.pos & 7))) & 1)
      this.pos++
    }
    return v
  }
}

/** MPEG-4 descriptor walk inside esds: object type and AudioSpecificConfig channels. */
function parseEsds(b: Buffer): { objectType?: number; channels?: number } {
  let pos = 4 // version + flags
  const out: { objectType?: number; channels?: number } = {}
  const readLen = (): number => {
    let len = 0
    for (let i = 0; i < 4 && pos < b.length; i++) {
      const c = b[pos++]!
      len = (len << 7) | (c & 0x7f)
      if (!(c & 0x80)) break
    }
    return len
  }
  for (let guard = 0; guard < 8 && pos < b.length; guard++) {
    const tag = b[pos++]!
    const len = readLen()
    if (tag === 0x03) {
      const flags = u8(b, pos + 2)
      pos += 3
      if (flags & 0x80) pos += 2
      if (flags & 0x40) pos += 1 + u8(b, pos)
      if (flags & 0x20) pos += 2
    } else if (tag === 0x04) {
      out.objectType = u8(b, pos)
      pos += 13
    } else if (tag === 0x05) {
      const bits = new Bits(b.subarray(pos, pos + len))
      let aot = bits.read(5)
      if (aot === 31) aot = 32 + bits.read(6)
      const freqIndex = bits.read(4)
      if (freqIndex === 15) bits.read(24)
      const config = bits.read(4)
      if (config >= 1 && config <= 6) out.channels = config
      else if (config === 7) out.channels = 8
      return out
    } else {
      pos += len
    }
  }
  return out
}

function parseDac3(b: Buffer): number | undefined {
  if (b.length < 3) return undefined
  const bits = new Bits(b)
  bits.read(2 + 5 + 3)
  const acmod = bits.read(3)
  const lfe = bits.read(1)
  return AC3_CHANNELS[acmod]! + lfe
}

function parseDec3(b: Buffer): number | undefined {
  if (b.length < 5) return undefined
  const bits = new Bits(b)
  bits.read(13)
  bits.read(3) // num_ind_sub - 1
  bits.read(2 + 5 + 1 + 1 + 3)
  const acmod = bits.read(3)
  const lfe = bits.read(1)
  bits.read(3)
  const deps = bits.read(4)
  let extra = 0
  if (deps > 0) {
    const loc = bits.read(9)
    const weights = [2, 2, 1, 1, 2, 2, 2, 1, 1]
    for (let i = 0; i < 9; i++) if (loc & (1 << (8 - i))) extra += weights[i]!
  }
  return AC3_CHANNELS[acmod]! + lfe + extra
}

const VIDEO_CODECS: Record<string, string> = {
  avc1: 'h264', avc3: 'h264', hvc1: 'hevc', hev1: 'hevc', av01: 'av1', vp09: 'vp9', vp08: 'vp8', mp4v: 'mpeg4',
  jpeg: 'mjpeg', mjpa: 'mjpeg', 'dvh1': 'hevc', 'dvhe': 'hevc', 'apcn': 'prores', 'apch': 'prores', 'apcs': 'prores',
  'apco': 'prores', 'ap4h': 'prores', s263: 'h263', h263: 'h263',
}
const AUDIO_CODECS: Record<string, string> = {
  mp4a: 'aac', 'ac-3': 'ac3', 'ec-3': 'eac3', Opus: 'opus', fLaC: 'flac', alac: 'alac', '.mp3': 'mp3',
  sowt: 'pcm_s16le', twos: 'pcm_s16be', lpcm: 'pcm_s16le', ulaw: 'pcm_mulaw', alaw: 'pcm_alaw', 'samr': 'amr_nb',
}
const SUBTITLE_CODECS: Record<string, string> = { tx3g: 'mov_text', text: 'mov_text', wvtt: 'webvtt', c608: 'eia_608', stpp: 'ttml' }

function parseStsd(b: Buffer, handler: string): Pick<TrackInfo, 'sampleType' | 'video' | 'audio'> {
  // version/flags, entry_count, then the first sample entry box.
  const entry = inner(b, 8, 1)[0]
  if (!entry) return {}
  const e = entry.body
  const type = entry.type
  if (handler === 'vide') {
    const video: VideoStream = { codec: VIDEO_CODECS[type], width: positive(u16be(e, 24)), height: positive(u16be(e, 26)) }
    for (const child of inner(e, 78)) {
      if (child.type === 'avcC') {
        const profile = u8(child.body, 1)
        if (profile === 110 || profile === 122 || profile === 244) video.highBitDepth = true
      } else if (child.type === 'hvcC') {
        const profile = u8(child.body, 1) & 0x1f
        if (profile === 2) video.highBitDepth = true
      } else if (child.type === 'vpcC') {
        // version/flags(4) profile(1) level(1) bitDepth(4 bits)
        if ((u8(child.body, 6) >> 4) > 8) video.highBitDepth = true
      }
    }
    return { sampleType: type, video }
  }
  if (handler === 'soun') {
    const version = u16be(e, 8)
    let channels = u16be(e, 16)
    let childStart = 28
    if (version === 1) childStart = 44
    else if (version === 2) {
      channels = u32be(e, 40)
      childStart = 64
    }
    const audio: AudioStream = { codec: AUDIO_CODECS[type], channels: positive(channels) }
    for (const child of inner(e, childStart)) {
      if (child.type === 'esds') {
        const esds = parseEsds(child.body)
        if (esds.objectType === 0x69 || esds.objectType === 0x6b) audio.codec = 'mp3'
        else if (esds.objectType === 0xa5) audio.codec = 'ac3'
        else if (esds.objectType === 0xa6) audio.codec = 'eac3'
        if (esds.channels) audio.channels = esds.channels
      } else if (child.type === 'dac3') {
        audio.channels = parseDac3(child.body) ?? audio.channels
      } else if (child.type === 'dec3') {
        audio.channels = parseDec3(child.body) ?? audio.channels
      } else if (child.type === 'dOps') {
        audio.channels = positive(u8(child.body, 1)) ?? audio.channels
      } else if (child.type === 'wave') {
        // QuickTime wraps esds in a 'wave' atom.
        for (const w of inner(child.body, 0)) {
          if (w.type === 'esds') {
            const esds = parseEsds(w.body)
            if (esds.channels) audio.channels = esds.channels
          }
        }
      }
    }
    return { sampleType: type, audio }
  }
  return { sampleType: type }
}

async function parseTrack(src: ByteSource, trak: Box): Promise<TrackInfo | null> {
  const parts = await children(src, trak.body, trak.end)
  const info: TrackInfo = { handler: '' }
  const tkhd = find(parts, 'tkhd')
  if (tkhd) {
    const b = await body(src, tkhd, 128)
    const v1 = u8(b, 0) === 1
    info.tkhdWidth = positive(Math.round(u32be(b, v1 ? 88 : 76) / 65536))
    info.tkhdHeight = positive(Math.round(u32be(b, v1 ? 92 : 80) / 65536))
  }
  const mdia = find(parts, 'mdia')
  if (!mdia) return null
  const m = await children(src, mdia.body, mdia.end)
  const hdlr = find(m, 'hdlr')
  if (hdlr) info.handler = ascii(await body(src, hdlr, 64), 8, 12)
  const mdhd = find(m, 'mdhd')
  if (mdhd) Object.assign(info, mdhdInfo(await body(src, mdhd, 64)))
  const minf = find(m, 'minf')
  if (!minf) return info
  const stbl = find(await children(src, minf.body, minf.end), 'stbl')
  if (!stbl) return info
  const stsd = find(await children(src, stbl.body, stbl.end), 'stsd')
  if (stsd) Object.assign(info, parseStsd(await body(src, stsd, 256 * 1024), info.handler))
  return info
}

/** Title and cover from moov/udta/meta/ilst. */
async function parseMetadata(src: ByteSource, udta: Box, info: ProbeInfo): Promise<void> {
  const meta = find(await children(src, udta.body, udta.end), 'meta')
  if (!meta) return
  // ISO meta is a full box (4 bytes version/flags); QuickTime's is not.
  const probe = await src.read(meta.body, 12)
  const offset = ascii(probe, 4, 8) === 'hdlr' ? 0 : 4
  const ilst = find(await children(src, meta.body + offset, meta.end), 'ilst')
  if (!ilst) return
  for (const entry of await children(src, ilst.body, ilst.end, 256)) {
    if (entry.type !== '\xa9nam' && entry.type !== 'covr') continue
    const data = find(await children(src, entry.body, entry.end, 4), 'data')
    if (!data) continue
    const head = await src.read(data.body, 8)
    const type = u32be(head, 0) & 0xffffff
    const valueStart = data.body + 8
    const length = data.end - valueStart
    if (entry.type === '\xa9nam' && length > 0 && length < 4096) {
      const text = (await src.read(valueStart, length)).toString('utf8').trim()
      if (text) info.title = text
    } else if (entry.type === 'covr' && length > 0 && !info.cover) {
      info.cover = { offset: valueStart, length, mime: type === 14 ? 'image/png' : 'image/jpeg' }
    }
  }
}

/** Parses an ISO BMFF file. Returns null when the file has no usable movie header. */
export async function parseMp4(src: ByteSource, fallbackMime: string): Promise<ProbeInfo | null> {
  const top = await children(src, 0, src.size, MAX_TOP_LEVEL)
  const moov = find(top, 'moov')
  if (!moov) return null
  const brand = await readBrand(src)
  const container: Container = brand?.major === 'qt  ' ? 'mov' : 'mp4'
  const parts = await children(src, moov.body, moov.end)
  const info = emptyInfo(container, 'audio', fallbackMime)
  const mvhd = find(parts, 'mvhd')
  if (mvhd) {
    const b = await body(src, mvhd, 64)
    const v1 = u8(b, 0) === 1
    const timescale = v1 ? u32be(b, 20) : u32be(b, 12)
    const duration = v1 ? u64be(b, 24) : u32be(b, 16)
    if (timescale > 0) info.durationSec = positive(duration / timescale)
  }
  if (!info.durationSec) {
    const mvex = find(parts, 'mvex')
    const mehd = mvex && find(await children(src, mvex.body, mvex.end), 'mehd')
    if (mehd && mvhd) {
      const b = await body(src, mehd, 16)
      const m = await body(src, mvhd, 64)
      const timescale = u8(m, 0) === 1 ? u32be(m, 20) : u32be(m, 12)
      const duration = u8(b, 0) === 1 ? u64be(b, 4) : u32be(b, 4)
      if (timescale > 0) info.durationSec = positive(duration / timescale)
    }
  }
  let index = 0
  let trackDuration = 0
  for (const trak of parts.filter(p => p.type === 'trak').slice(0, 64)) {
    const t = await parseTrack(src, trak)
    const streamIndex = index++
    if (!t) continue
    trackDuration = Math.max(trackDuration, t.durationSec ?? 0)
    if (t.handler === 'vide' && t.video) {
      if (!info.video) {
        info.video = { ...t.video, index: streamIndex }
        info.video.width ??= t.tkhdWidth
        info.video.height ??= t.tkhdHeight
      }
    } else if (t.handler === 'soun' && t.audio) {
      info.audio.push({ ...t.audio, index: streamIndex, language: t.language })
    } else if (['text', 'sbtl', 'subt', 'clcp'].includes(t.handler)) {
      const codec = t.sampleType ? SUBTITLE_CODECS[t.sampleType] : undefined
      const sub: SubtitleStream = { index: streamIndex, codec, language: t.language, text: codec === 'mov_text' || codec === 'webvtt' }
      info.subtitles.push(sub)
    }
  }
  if (!info.durationSec && trackDuration > 0) info.durationSec = trackDuration
  const udta = find(parts, 'udta')
  if (udta) await parseMetadata(src, udta, info)
  if (!info.video && info.audio.length === 0) return null
  info.kind = info.video ? 'video' : 'audio'
  info.mime = mimeFor(container, info.kind, fallbackMime)
  return info
}
