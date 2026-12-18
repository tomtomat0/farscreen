/**
 * Matroska / WebM header reader (EBML). Reads the Segment's Info and Tracks, following the
 * SeekHead when they sit behind the clusters. Never loads clusters.
 */
import type { AudioStream, ProbeInfo, SubtitleStream, VideoStream } from './formats.ts'
import { TEXT_SUBTITLE_CODECS, emptyInfo, mimeFor, normalizeLanguage } from './formats.ts'
import type { ByteSource } from './source.ts'
import { positive } from './source.ts'

const ID = {
  EBML: 0x1a45dfa3, DocType: 0x4282, Segment: 0x18538067, SeekHead: 0x114d9b74, Seek: 0x4dbb, SeekID: 0x53ab,
  SeekPosition: 0x53ac, Info: 0x1549a966, TimecodeScale: 0x2ad7b1, Duration: 0x4489, Title: 0x7ba9,
  Tracks: 0x1654ae6b, TrackEntry: 0xae, TrackNumber: 0xd7, TrackType: 0x83, CodecID: 0x86, CodecPrivate: 0x63a2,
  Name: 0x536e, Language: 0x22b59c, LanguageIETF: 0x22b59d, FlagDefault: 0x88, FlagForced: 0x55aa, Video: 0xe0,
  PixelWidth: 0xb0, PixelHeight: 0xba, Colour: 0x55b0, BitsPerChannel: 0x55b2, Audio: 0xe1, Channels: 0x9f, Cluster: 0x1f43b675,
}

const MAX_ELEMENT_BODY = 1024 * 1024
const MAX_SEGMENT_CHILDREN = 1024

interface Element {
  id: number
  /** -1 = unknown size. */
  size: number
  data: number
}

/** Variable-length integer at `o`: [value, length]. Value -1 when all data bits are set (unknown). */
function vint(b: Buffer, o: number, keepMarker: boolean): [number, number] | null {
  const first = b[o]
  if (first === undefined || first === 0) return null
  let len = 1
  while (len <= 8 && !(first & (0x80 >> (len - 1)))) len++
  if (len > 8 || o + len > b.length) return null
  let value = keepMarker ? first : first & (0xff >> len)
  let allOnes = value === (0xff >> len)
  for (let i = 1; i < len; i++) {
    const byte = b[o + i]!
    if (byte !== 0xff) allOnes = false
    value = value * 256 + byte
  }
  if (!keepMarker && allOnes) return [-1, len]
  return [value, len]
}

function header(b: Buffer, o: number): { id: number; size: number; headerLength: number } | null {
  const id = vint(b, o, true)
  if (!id || id[1] > 4) return null
  const size = vint(b, o + id[1], false)
  if (!size) return null
  return { id: id[0], size: size[0], headerLength: id[1] + size[1] }
}

async function readHeader(src: ByteSource, pos: number): Promise<Element | null> {
  const b = await src.read(pos, 12)
  const h = header(b, 0)
  return h ? { id: h.id, size: h.size, data: pos + h.headerLength } : null
}

/** Children of an in-memory master element body. */
function parseChildren(b: Buffer, start = 0, end = b.length, limit = 4096): Array<{ id: number; body: Buffer }> {
  const out: Array<{ id: number; body: Buffer }> = []
  let pos = start
  while (pos < end && out.length < limit) {
    const h = header(b, pos)
    if (!h) break
    const dataStart = pos + h.headerLength
    const dataEnd = h.size < 0 ? end : Math.min(end, dataStart + h.size)
    out.push({ id: h.id, body: b.subarray(dataStart, dataEnd) })
    if (h.size < 0) break
    pos = dataEnd
  }
  return out
}

function uint(b: Buffer): number {
  let v = 0
  for (let i = 0; i < Math.min(b.length, 7); i++) v = v * 256 + b[i]!
  return v
}

function float(b: Buffer): number | undefined {
  if (b.length === 4) return b.readFloatBE(0)
  if (b.length === 8) return b.readDoubleBE(0)
  return undefined
}

function str(b: Buffer): string {
  const zero = b.indexOf(0)
  return b.subarray(0, zero < 0 ? b.length : zero).toString('utf8').trim()
}

const VIDEO: Record<string, string> = {
  'V_MPEG4/ISO/AVC': 'h264', 'V_MPEGH/ISO/HEVC': 'hevc', V_VP8: 'vp8', V_VP9: 'vp9', V_AV1: 'av1', V_MPEG2: 'mpeg2video',
  V_MPEG1: 'mpeg1video', 'V_MPEG4/ISO/ASP': 'mpeg4', 'V_MPEG4/ISO/SP': 'mpeg4', 'V_MPEG4/ISO/AP': 'mpeg4',
  'V_MPEG4/MS/V3': 'msmpeg4v3', V_THEORA: 'theora', 'V_MJPEG': 'mjpeg', 'V_PRORES': 'prores',
}

function audioCodec(id: string, bitDepth?: number): string | undefined {
  if (id.startsWith('A_AAC')) return 'aac'
  const map: Record<string, string> = {
    A_AC3: 'ac3', A_EAC3: 'eac3', A_DTS: 'dts', A_OPUS: 'opus', A_VORBIS: 'vorbis', A_FLAC: 'flac', 'A_MPEG/L3': 'mp3',
    'A_MPEG/L2': 'mp2', A_TRUEHD: 'truehd', A_ALAC: 'alac', 'A_PCM/FLOAT/IEEE': 'pcm_f32le',
  }
  if (id === 'A_PCM/INT/LIT') return bitDepth === 24 ? 'pcm_s24le' : bitDepth === 32 ? 'pcm_s32le' : 'pcm_s16le'
  if (id.startsWith('A_DTS')) return 'dts'
  return map[id]
}

function subtitleCodec(id: string): string | undefined {
  const map: Record<string, string> = {
    'S_TEXT/UTF8': 'subrip', 'S_TEXT/ASCII': 'subrip', 'S_TEXT/ASS': 'ass', S_ASS: 'ass', 'S_TEXT/SSA': 'ssa', S_SSA: 'ssa',
    'S_TEXT/WEBVTT': 'webvtt', 'D_WEBVTT/SUBTITLES': 'webvtt', 'S_HDMV/PGS': 'hdmv_pgs_subtitle', S_VOBSUB: 'dvd_subtitle',
    S_DVBSUB: 'dvb_subtitle',
  }
  return map[id]
}

function parseTracks(b: Buffer, info: ProbeInfo): void {
  let index = 0
  for (const entry of parseChildren(b).filter(e => e.id === ID.TrackEntry).slice(0, 128)) {
    const streamIndex = index++
    const fields = parseChildren(entry.body)
    const get = (id: number): Buffer | undefined => fields.find(f => f.id === id)?.body
    const type = uint(get(ID.TrackType) ?? Buffer.alloc(0))
    const codecId = str(get(ID.CodecID) ?? Buffer.alloc(0))
    const ietf = get(ID.LanguageIETF)
    const lang = get(ID.Language)
    const language = normalizeLanguage(ietf ? str(ietf) : lang ? str(lang) : undefined)
    const name = get(ID.Name) ? str(get(ID.Name)!) || undefined : undefined
    const flagDefault = get(ID.FlagDefault)
    const isDefault = flagDefault ? uint(flagDefault) === 1 : true
    if (type === 1 && !info.video) {
      const v = parseChildren(get(ID.Video) ?? Buffer.alloc(0))
      const vget = (id: number): Buffer | undefined => v.find(f => f.id === id)?.body
      const video: VideoStream = {
        index: streamIndex,
        codec: VIDEO[codecId] ?? (codecId.startsWith('V_MPEG4/ISO/') ? 'mpeg4' : undefined),
        width: positive(uint(vget(ID.PixelWidth) ?? Buffer.alloc(0))),
        height: positive(uint(vget(ID.PixelHeight) ?? Buffer.alloc(0))),
      }
      const colour = vget(ID.Colour)
      const bits = colour && parseChildren(colour).find(f => f.id === ID.BitsPerChannel)
      if (bits && uint(bits.body) > 8) video.highBitDepth = true
      const priv = get(ID.CodecPrivate)
      if (priv && video.codec === 'h264' && [110, 122, 244].includes(priv[1] ?? 0)) video.highBitDepth = true
      if (priv && video.codec === 'hevc' && ((priv[1] ?? 0) & 0x1f) === 2) video.highBitDepth = true
      info.video = video
    } else if (type === 2) {
      const a = parseChildren(get(ID.Audio) ?? Buffer.alloc(0))
      const channels = a.find(f => f.id === ID.Channels)
      const depth = a.find(f => f.id === 0x6264)
      const audio: AudioStream = {
        index: streamIndex,
        codec: audioCodec(codecId, depth ? uint(depth.body) : undefined),
        channels: channels ? positive(uint(channels.body)) : 1,
        language,
        title: name,
        default: isDefault,
      }
      info.audio.push(audio)
    } else if (type === 17) {
      const codec = subtitleCodec(codecId)
      const forced = get(ID.FlagForced)
      const sub: SubtitleStream = {
        index: streamIndex, codec, language, title: name, text: !!codec && TEXT_SUBTITLE_CODECS.has(codec),
        forced: forced ? uint(forced) === 1 : undefined,
      }
      info.subtitles.push(sub)
    }
  }
}

function parseInfo(b: Buffer, info: ProbeInfo): void {
  const fields = parseChildren(b)
  const scaleField = fields.find(f => f.id === ID.TimecodeScale)
  const scale = scaleField ? uint(scaleField.body) || 1_000_000 : 1_000_000
  const duration = fields.find(f => f.id === ID.Duration)
  const value = duration ? float(duration.body) : undefined
  if (value !== undefined) info.durationSec = positive((value * scale) / 1e9)
  const title = fields.find(f => f.id === ID.Title)
  if (title) info.title = str(title.body) || undefined
}

function parseSeekHead(b: Buffer, segmentData: number): Map<number, number> {
  const out = new Map<number, number>()
  for (const seek of parseChildren(b).filter(e => e.id === ID.Seek)) {
    const f = parseChildren(seek.body)
    const id = f.find(x => x.id === ID.SeekID)
    const pos = f.find(x => x.id === ID.SeekPosition)
    if (id && pos && !out.has(uint(id.body))) out.set(uint(id.body), segmentData + uint(pos.body))
  }
  return out
}

export function looksLikeEbml(head: Buffer): boolean {
  return head.length >= 4 && head.readUInt32BE(0) === ID.EBML
}

export async function parseMkv(src: ByteSource): Promise<ProbeInfo | null> {
  const ebml = await readHeader(src, 0)
  if (!ebml || ebml.id !== ID.EBML || ebml.size < 0) return null
  const ebmlBody = await src.read(ebml.data, Math.min(ebml.size, 4096))
  const docType = str(parseChildren(ebmlBody).find(e => e.id === ID.DocType)?.body ?? Buffer.alloc(0))
  const segment = await readHeader(src, ebml.data + ebml.size)
  if (!segment || segment.id !== ID.Segment) return null
  const segmentEnd = segment.size < 0 ? src.size : Math.min(src.size, segment.data + segment.size)
  const container = docType === 'webm' ? 'webm' : 'matroska'
  const info = emptyInfo(container, 'audio', '')
  let gotInfo = false
  let gotTracks = false
  let seeks = new Map<number, number>()
  const load = async (el: Element): Promise<Buffer | null> => {
    if (el.size < 0 || el.size > MAX_ELEMENT_BODY) return null
    return src.read(el.data, el.size)
  }
  let pos = segment.data
  for (let n = 0; n < MAX_SEGMENT_CHILDREN && pos < segmentEnd; n++) {
    const el = await readHeader(src, pos)
    if (!el) break
    if (el.id === ID.Cluster) break
    const b = el.id === ID.Info || el.id === ID.Tracks || el.id === ID.SeekHead ? await load(el) : null
    if (b && el.id === ID.Info) {
      parseInfo(b, info)
      gotInfo = true
    } else if (b && el.id === ID.Tracks) {
      parseTracks(b, info)
      gotTracks = true
    } else if (b && el.id === ID.SeekHead && seeks.size === 0) {
      seeks = parseSeekHead(b, segment.data)
    }
    if (el.size < 0 || (gotInfo && gotTracks)) break
    pos = el.data + el.size
  }
  for (const [id, done, apply] of [
    [ID.Info, gotInfo, (b: Buffer) => parseInfo(b, info)],
    [ID.Tracks, gotTracks, (b: Buffer) => parseTracks(b, info)],
  ] as const) {
    const at = seeks.get(id)
    if (done || at === undefined || at >= segmentEnd) continue
    const el = await readHeader(src, at)
    if (!el || el.id !== id) continue
    const b = await load(el)
    if (b) apply(b)
  }
  if (!info.video && info.audio.length === 0) return null
  info.kind = info.video ? 'video' : 'audio'
  info.mime = mimeFor(container, info.kind, '')
  return info
}
