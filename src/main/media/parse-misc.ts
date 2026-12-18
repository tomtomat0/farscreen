/** Header readers for MPEG transport streams, AVI and still pictures. */
import type { AudioStream, ProbeInfo, SubtitleStream } from './formats.ts'
import { emptyInfo, normalizeLanguage } from './formats.ts'
import type { ByteSource } from './source.ts'
import { ascii, positive, u16be, u16le, u32be, u32le, u8 } from './source.ts'

// ---- MPEG-TS ------------------------------------------------------------------------------------

const TS_READ = 2 * 1024 * 1024

/** Packet size and offset of the sync byte (188 for .ts, 192 for .m2ts), or null. */
function tsLayout(b: Buffer): { size: number; offset: number } | null {
  for (const [size, offset] of [[188, 0], [192, 4]] as const) {
    let ok = b.length >= offset + size * 3
    for (let i = 0; ok && i < 3; i++) if (b[offset + i * size] !== 0x47) ok = false
    if (ok) return { size, offset }
  }
  return null
}

export function looksLikeTs(head: Buffer): boolean {
  return tsLayout(head) !== null
}

interface Packet {
  pid: number
  start: boolean
  payload: Buffer
}

function* packets(b: Buffer, layout: { size: number; offset: number }): Generator<Packet> {
  for (let o = layout.offset; o + 188 <= b.length; o += layout.size) {
    if (b[o] !== 0x47) continue
    const pid = ((b[o + 1]! & 0x1f) << 8) | b[o + 2]!
    const afc = (b[o + 3]! >> 4) & 3
    let p = o + 4
    if (afc & 2) p += 1 + b[o + 4]!
    if (!(afc & 1) || p >= o + 188) continue
    yield { pid, start: (b[o + 1]! & 0x40) !== 0, payload: b.subarray(p, o + 188) }
  }
}

function section(p: Packet): Buffer | null {
  if (!p.start) return null
  const pointer = p.payload[0] ?? 0
  const s = p.payload.subarray(1 + pointer)
  const length = ((u8(s, 1) & 0x0f) << 8) | u8(s, 2)
  return s.length >= 3 ? s.subarray(0, Math.min(s.length, 3 + length)) : null
}

function pesPts(payload: Buffer): number | null {
  if (payload.length < 14 || payload[0] !== 0 || payload[1] !== 0 || payload[2] !== 1) return null
  if (!((payload[7]! >> 7) & 1)) return null
  const p = payload
  return ((p[9]! >> 1) & 7) * 2 ** 30 + (p[10]! << 22) + ((p[11]! >> 1) << 15) + (p[12]! << 7) + (p[13]! >> 1)
}

const TS_VIDEO: Record<number, string> = { 0x01: 'mpeg1video', 0x02: 'mpeg2video', 0x10: 'mpeg4', 0x1b: 'h264', 0x24: 'hevc', 0xea: 'vc1' }
const TS_AUDIO: Record<number, string> = { 0x03: 'mp2', 0x04: 'mp2', 0x0f: 'aac', 0x11: 'aac_latm', 0x81: 'ac3', 0x87: 'eac3', 0x80: 'pcm_bluray', 0x82: 'dts', 0x83: 'truehd', 0x84: 'eac3', 0x85: 'dts', 0x86: 'dts', 0xa1: 'eac3', 0xa2: 'dts' }

export async function parseTs(src: ByteSource): Promise<ProbeInfo | null> {
  const b = await src.read(0, TS_READ)
  const layout = tsLayout(b)
  if (!layout) return null
  let pmtPid = -1
  const info = emptyInfo('mpegts', 'audio', 'video/mp2t')
  let pmtDone = false
  let timedPid = -1
  let firstPts: number | null = null
  for (const p of packets(b, layout)) {
    if (p.pid === 0 && pmtPid < 0) {
      const s = section(p)
      if (!s || s[0] !== 0) continue
      for (let o = 8; o + 4 <= s.length - 4; o += 4) {
        const program = u16be(s, o)
        if (program !== 0) {
          pmtPid = u16be(s, o + 2) & 0x1fff
          break
        }
      }
    } else if (p.pid === pmtPid && !pmtDone) {
      const s = section(p)
      if (!s || s[0] !== 2) continue
      pmtDone = true
      const infoLength = u16be(s, 10) & 0x0fff
      for (let o = 12 + infoLength; o + 5 <= s.length - 4; ) {
        const type = s[o]!
        const pid = u16be(s, o + 1) & 0x1fff
        const esLength = u16be(s, o + 3) & 0x0fff
        const descriptors = s.subarray(o + 5, o + 5 + esLength)
        o += 5 + esLength
        let language: string | undefined
        let tagCodec: string | undefined
        for (let d = 0; d + 2 <= descriptors.length; d += 2 + descriptors[d + 1]!) {
          const tag = descriptors[d]!
          if (tag === 0x0a) language = normalizeLanguage(ascii(descriptors, d + 2, d + 5))
          else if (tag === 0x6a) tagCodec = 'ac3'
          else if (tag === 0x7a) tagCodec = 'eac3'
          else if (tag === 0x7b) tagCodec = 'dts'
          else if (tag === 0x59) tagCodec = 'dvb_subtitle'
          else if (tag === 0x56) tagCodec = 'dvb_teletext'
          else if (tag === 0x05) {
            const reg = ascii(descriptors, d + 2, d + 6)
            if (reg === 'AC-3') tagCodec = 'ac3'
            else if (reg === 'EAC3') tagCodec = 'eac3'
            else if (reg === 'HEVC') tagCodec = 'hevc'
          }
        }
        const video = TS_VIDEO[type] ?? (tagCodec === 'hevc' ? 'hevc' : undefined)
        const audio = type === 0x06 && (tagCodec === 'ac3' || tagCodec === 'eac3' || tagCodec === 'dts') ? tagCodec : TS_AUDIO[type]
        if (video && !info.video) {
          info.video = { codec: video }
          timedPid = pid
        } else if (audio) {
          const a: AudioStream = { codec: audio, language }
          info.audio.push(a)
          if (timedPid < 0) timedPid = pid
        } else if (type === 0x90 || tagCodec === 'dvb_subtitle' || tagCodec === 'dvb_teletext') {
          const sub: SubtitleStream = { codec: type === 0x90 ? 'hdmv_pgs_subtitle' : tagCodec, language, text: false }
          info.subtitles.push(sub)
        }
      }
    } else if (pmtDone && p.pid === timedPid && p.start && firstPts === null) {
      firstPts = pesPts(p.payload)
    }
    if (pmtDone && firstPts !== null) break
  }
  if (!pmtDone || (!info.video && info.audio.length === 0)) return null
  if (firstPts !== null) {
    const tail = src.size > b.length ? await src.read(Math.max(0, src.size - TS_READ), TS_READ) : b
    // Re-align: find three sync bytes one packet apart.
    let align = -1
    for (let i = 0; i < Math.min(tail.length, layout.size * 2); i++) {
      if (tail[i] === 0x47 && tail[i + layout.size] === 0x47 && tail[i + layout.size * 2] === 0x47) {
        align = i
        break
      }
    }
    let lastPts: number | null = null
    if (align >= 0) {
      for (const p of packets(tail.subarray(align), { size: layout.size, offset: 0 })) {
        if (p.pid === timedPid && p.start) lastPts = pesPts(p.payload) ?? lastPts
      }
    }
    if (lastPts !== null) {
      let diff = lastPts - firstPts
      if (diff < 0) diff += 2 ** 33
      info.durationSec = positive(diff / 90000)
    }
  }
  info.kind = info.video ? 'video' : 'audio'
  return info
}

// ---- AVI ----------------------------------------------------------------------------------------

const AVI_VIDEO: Record<string, string> = {
  H264: 'h264', X264: 'h264', AVC1: 'h264', DAVC: 'h264', HEVC: 'hevc', H265: 'hevc', HVC1: 'hevc', XVID: 'mpeg4',
  DIVX: 'mpeg4', DX50: 'mpeg4', FMP4: 'mpeg4', MP4V: 'mpeg4', '3IV2': 'mpeg4', DIV3: 'msmpeg4v3', MP43: 'msmpeg4v3',
  MJPG: 'mjpeg', MPG2: 'mpeg2video', WMV3: 'wmv3', VP80: 'vp8',
}
const AVI_AUDIO: Record<number, string> = { 0x50: 'mp2', 0x55: 'mp3', 0x2000: 'ac3', 0x2001: 'dts', 0xff: 'aac', 0x1610: 'aac', 0x161: 'wmav2', 1: 'pcm_s16le' }

export async function parseAvi(src: ByteSource): Promise<ProbeInfo | null> {
  const head = await src.read(0, 12)
  if (ascii(head, 0, 4) !== 'RIFF' || ascii(head, 8, 12) !== 'AVI ') return null
  const listHead = await src.read(12, 12)
  if (ascii(listHead, 0, 4) !== 'LIST' || ascii(listHead, 8, 12) !== 'hdrl') return null
  const hdrl = await src.read(24, Math.min(u32le(listHead, 4) - 4, 1024 * 1024))
  const info = emptyInfo('avi', 'video', 'video/x-msvideo')
  let microPerFrame = 0
  let totalFrames = 0
  let width = 0
  let height = 0
  let videoDuration = 0
  let index = 0
  const walk = (b: Buffer, depth: number): void => {
    let pos = 0
    let streamType = ''
    for (let n = 0; n < 256 && pos + 8 <= b.length; n++) {
      const id = ascii(b, pos, pos + 4)
      const size = u32le(b, pos + 4)
      const body = b.subarray(pos + 8, Math.min(b.length, pos + 8 + size))
      if (id === 'LIST' && depth < 3) {
        const listType = ascii(body, 0, 4)
        if (listType === 'strl' || listType === 'odml') walk(body.subarray(4), depth + 1)
      } else if (id === 'avih') {
        microPerFrame = u32le(body, 0)
        totalFrames = u32le(body, 16)
        width = u32le(body, 32)
        height = u32le(body, 36)
      } else if (id === 'dmlh') {
        totalFrames = Math.max(totalFrames, u32le(body, 0))
      } else if (id === 'strh') {
        streamType = ascii(body, 0, 4)
        const scale = u32le(body, 20)
        const rate = u32le(body, 24)
        const length = u32le(body, 32)
        if (streamType === 'vids' && rate > 0) videoDuration = (length * scale) / rate
      } else if (id === 'strf') {
        const streamIndex = index++
        if (streamType === 'vids' && !info.video) {
          const fourcc = ascii(body, 16, 20).toUpperCase()
          info.video = { index: streamIndex, codec: AVI_VIDEO[fourcc], width: positive(u32le(body, 4)), height: positive(Math.abs(body.length >= 12 ? body.readInt32LE(8) : 0)) }
        } else if (streamType === 'auds') {
          const tag = u16le(body, 0)
          const bits = u16le(body, 14)
          const codec = tag === 1 ? (bits === 8 ? 'pcm_u8' : bits === 24 ? 'pcm_s24le' : 'pcm_s16le') : AVI_AUDIO[tag]
          info.audio.push({ index: streamIndex, codec, channels: positive(u16le(body, 2)) })
        }
      }
      pos += 8 + size + (size & 1)
    }
  }
  walk(hdrl, 0)
  if (!info.video && info.audio.length === 0) return null
  if (info.video) {
    info.video.width ??= positive(width)
    info.video.height ??= positive(height)
  } else {
    info.kind = 'audio'
  }
  info.durationSec = positive(videoDuration) ?? positive((microPerFrame * totalFrames) / 1e6)
  return info
}

// ---- pictures -----------------------------------------------------------------------------------

export interface PictureInfo {
  mime: string
  width?: number
  height?: number
}

/** Identifies a still picture from its first bytes (and finds its size for JPEG). */
export async function parseImage(src: ByteSource): Promise<PictureInfo | null> {
  const b = await src.read(0, 64)
  if (b.length >= 24 && b.readUInt32BE(0) === 0x89504e47 && ascii(b, 12, 16) === 'IHDR') {
    return { mime: 'image/png', width: positive(u32be(b, 16)), height: positive(u32be(b, 20)) }
  }
  if (ascii(b, 0, 4) === 'GIF8') return { mime: 'image/gif', width: positive(u16le(b, 6)), height: positive(u16le(b, 8)) }
  if (ascii(b, 0, 4) === 'RIFF' && ascii(b, 8, 12) === 'WEBP') {
    const chunk = ascii(b, 12, 16)
    if (chunk === 'VP8 ') return { mime: 'image/webp', width: positive(u16le(b, 26) & 0x3fff), height: positive(u16le(b, 28) & 0x3fff) }
    if (chunk === 'VP8L') {
      const w = 1 + (((u8(b, 22) & 0x3f) << 8) | u8(b, 21))
      const h = 1 + (((u8(b, 24) & 0x0f) << 10) | (u8(b, 23) << 2) | ((u8(b, 22) & 0xc0) >> 6))
      return { mime: 'image/webp', width: w, height: h }
    }
    if (chunk === 'VP8X') {
      const w = 1 + (u8(b, 24) | (u8(b, 25) << 8) | (u8(b, 26) << 16))
      const h = 1 + (u8(b, 27) | (u8(b, 28) << 8) | (u8(b, 29) << 16))
      return { mime: 'image/webp', width: w, height: h }
    }
    return { mime: 'image/webp' }
  }
  if (ascii(b, 0, 2) === 'BM') return { mime: 'image/bmp', width: positive(u32le(b, 18)), height: positive(Math.abs(b.length >= 26 ? b.readInt32LE(22) : 0)) }
  if (u8(b, 0) === 0xff && u8(b, 1) === 0xd8 && u8(b, 2) === 0xff) {
    const j = await src.read(0, 2 * 1024 * 1024)
    let pos = 2
    for (let n = 0; n < 1000 && pos + 9 < j.length; n++) {
      if (j[pos] !== 0xff) {
        pos++
        continue
      }
      const marker = j[pos + 1]!
      if (marker === 0xff) {
        pos++
        continue
      }
      if (marker === 0xd8 || marker === 0x01 || (marker >= 0xd0 && marker <= 0xd7)) {
        pos += 2
        continue
      }
      const len = u16be(j, pos + 2)
      if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
        return { mime: 'image/jpeg', height: positive(u16be(j, pos + 5)), width: positive(u16be(j, pos + 7)) }
      }
      if (len < 2) break
      pos += 2 + len
    }
    return { mime: 'image/jpeg' }
  }
  return null
}
