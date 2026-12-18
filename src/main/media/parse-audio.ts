/** Header readers for audio files: ID3v2, MP3 (Xing/VBRI/CBR), FLAC, WAV, Ogg and ADTS AAC. */
import type { CoverRef, ProbeInfo } from './formats.ts'
import { emptyInfo } from './formats.ts'
import type { ByteSource } from './source.ts'
import { ascii, positive, u16le, u32be, u32le, u64le, u8 } from './source.ts'

// ---- ID3v2 --------------------------------------------------------------------------------------

export interface Id3 {
  /** Bytes taken by the tag (0 when there is none). */
  size: number
  title?: string
  cover?: CoverRef
}

const MAX_ID3_READ = 8 * 1024 * 1024

function syncsafe(b: Buffer, o: number): number {
  return ((u8(b, o) & 0x7f) << 21) | ((u8(b, o + 1) & 0x7f) << 14) | ((u8(b, o + 2) & 0x7f) << 7) | (u8(b, o + 3) & 0x7f)
}

function decodeText(b: Buffer, encoding: number): string {
  let text: string
  if (encoding === 1 || encoding === 2) {
    let data = b
    let le = encoding === 1
    if (encoding === 1 && data.length >= 2) {
      if (data[0] === 0xfe && data[1] === 0xff) le = false
      if ((data[0] === 0xff && data[1] === 0xfe) || (data[0] === 0xfe && data[1] === 0xff)) data = data.subarray(2)
    }
    const even = Buffer.from(data.subarray(0, data.length - (data.length % 2)))
    if (!le) even.swap16()
    text = even.toString('utf16le')
  } else {
    text = b.toString(encoding === 3 ? 'utf8' : 'latin1')
  }
  const zero = text.indexOf('\0')
  return (zero < 0 ? text : text.slice(0, zero)).trim()
}

/** Index just past the terminator of a string in `encoding`, starting at `o`. */
function skipString(b: Buffer, o: number, encoding: number): number {
  if (encoding === 1 || encoding === 2) {
    for (let i = o; i + 1 < b.length; i += 2) if (b[i] === 0 && b[i + 1] === 0) return i + 2
    return b.length
  }
  const zero = b.indexOf(0, o)
  return zero < 0 ? b.length : zero + 1
}

export async function readId3(src: ByteSource, at = 0): Promise<Id3> {
  const h = await src.read(at, 10)
  if (h.length < 10 || ascii(h, 0, 3) !== 'ID3' || u8(h, 3) < 2 || u8(h, 3) > 4) return { size: 0 }
  const version = u8(h, 3)
  const flags = u8(h, 5)
  const bodySize = syncsafe(h, 6)
  const size = 10 + bodySize + (flags & 0x10 ? 10 : 0)
  const out: Id3 = { size }
  // Unsynchronised tags would need un-escaping first; they are rare, so only their size is used.
  if (flags & 0x80) return out
  const b = await src.read(at + 10, Math.min(bodySize, MAX_ID3_READ))
  let pos = 0
  if (flags & 0x40) pos = version === 4 ? syncsafe(b, 0) : u32be(b, 0) + 4
  const idLen = version === 2 ? 3 : 4
  const headLen = version === 2 ? 6 : 10
  for (let n = 0; n < 512 && pos + headLen <= b.length; n++) {
    const id = ascii(b, pos, pos + idLen)
    if (!/^[A-Z0-9]{3,4}$/.test(id)) break
    const len = version === 2 ? (u8(b, pos + 3) << 16) | (u8(b, pos + 4) << 8) | u8(b, pos + 5) : version === 4 ? syncsafe(b, pos + 4) : u32be(b, pos + 4)
    const start = pos + headLen
    const end = Math.min(b.length, start + len)
    const frame = b.subarray(start, end)
    if ((id === 'TIT2' || id === 'TT2') && frame.length > 1 && !out.title) {
      out.title = decodeText(frame.subarray(1), frame[0]!) || undefined
    } else if ((id === 'APIC' || id === 'PIC') && frame.length > 4 && !out.cover) {
      const encoding = frame[0]!
      let o = 1
      let mime: string
      if (id === 'PIC') {
        mime = ascii(frame, 1, 4).toUpperCase() === 'PNG' ? 'image/png' : 'image/jpeg'
        o = 4
      } else {
        const zero = frame.indexOf(0, 1)
        mime = zero < 0 ? '' : ascii(frame, 1, zero).toLowerCase()
        o = zero < 0 ? frame.length : zero + 1
      }
      o += 1 // picture type
      o = skipString(frame, o, encoding)
      const length = frame.length - o
      // Only usable when the whole picture lies inside what was read.
      if (length > 0 && start + len <= b.length) {
        out.cover = { offset: at + 10 + start + o, length, mime: mime.includes('png') ? 'image/png' : 'image/jpeg' }
      }
    }
    if (len <= 0) break
    pos = start + len
  }
  return out
}

// ---- MP3 ----------------------------------------------------------------------------------------

const BITRATES: Record<string, number[]> = {
  '1-1': [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
  '1-2': [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
  '1-3': [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
  '2-1': [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
  '2-2': [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
  '2-3': [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
}
const SAMPLE_RATES = [[11025, 12000, 8000], [], [22050, 24000, 16000], [44100, 48000, 32000]]

interface MpegFrame {
  /** 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5 */
  version: number
  layer: number
  bitrate: number
  sampleRate: number
  channels: number
  length: number
  samples: number
  mono: boolean
}

export function mpegFrame(b: Buffer, o: number): MpegFrame | null {
  if (o + 4 > b.length || b[o] !== 0xff || (b[o + 1]! & 0xe0) !== 0xe0) return null
  const version = (b[o + 1]! >> 3) & 3
  const layerBits = (b[o + 1]! >> 1) & 3
  const bitrateIndex = b[o + 2]! >> 4
  const rateIndex = (b[o + 2]! >> 2) & 3
  if (version === 1 || layerBits === 0 || bitrateIndex === 0 || bitrateIndex === 15 || rateIndex === 3) return null
  const layer = 4 - layerBits
  const bitrate = BITRATES[`${version === 3 ? 1 : 2}-${layer}`]![bitrateIndex]!
  const sampleRate = SAMPLE_RATES[version]![rateIndex]!
  const padding = (b[o + 2]! >> 1) & 1
  const mono = b[o + 3]! >> 6 === 3
  let length: number
  let samples: number
  if (layer === 1) {
    length = (Math.floor((12 * bitrate * 1000) / sampleRate) + padding) * 4
    samples = 384
  } else {
    const factor = layer === 3 && version !== 3 ? 72 : 144
    length = Math.floor((factor * bitrate * 1000) / sampleRate) + padding
    samples = layer === 3 && version !== 3 ? 576 : 1152
  }
  if (length < 4) return null
  return { version, layer, bitrate, sampleRate, channels: mono ? 1 : 2, length, samples, mono }
}

export async function parseMp3(src: ByteSource): Promise<ProbeInfo | null> {
  const id3 = await readId3(src)
  const b = await src.read(id3.size, 128 * 1024)
  let frame: MpegFrame | null = null
  let at = -1
  for (let i = 0; i + 4 <= b.length; i++) {
    const f = mpegFrame(b, i)
    if (!f) continue
    const next = i + f.length
    // A second header right behind the first makes a false sync very unlikely.
    if (next + 4 <= b.length && !mpegFrame(b, next)) continue
    frame = f
    at = i
    break
  }
  if (!frame) return null
  const info = emptyInfo('mp3', 'audio', 'audio/mpeg')
  info.title = id3.title
  info.cover = id3.cover
  const codec = frame.layer === 3 ? 'mp3' : frame.layer === 2 ? 'mp2' : 'mp1'
  info.audio.push({ index: 0, codec, channels: frame.channels })
  const side = frame.version === 3 ? (frame.mono ? 17 : 32) : frame.mono ? 9 : 17
  const xing = at + 4 + side
  const tag = ascii(b, xing, xing + 4)
  if ((tag === 'Xing' || tag === 'Info') && u32be(b, xing + 4) & 1) {
    const frames = u32be(b, xing + 8)
    info.durationSec = positive((frames * frame.samples) / frame.sampleRate)
  } else if (ascii(b, at + 36, at + 40) === 'VBRI') {
    const frames = u32be(b, at + 36 + 14)
    info.durationSec = positive((frames * frame.samples) / frame.sampleRate)
  }
  if (!info.durationSec) {
    const tail = await src.read(src.size - 128, 3)
    const audioBytes = src.size - id3.size - at - (ascii(tail, 0, 3) === 'TAG' ? 128 : 0)
    info.durationSec = positive((audioBytes * 8) / (frame.bitrate * 1000))
  }
  return info
}

// ---- FLAC ---------------------------------------------------------------------------------------

function streamInfo(b: Buffer, o: number): { rate: number; channels: number; bits: number; samples: number } {
  const rate = (u8(b, o + 10) << 12) | (u8(b, o + 11) << 4) | (u8(b, o + 12) >> 4)
  const channels = ((u8(b, o + 12) >> 1) & 7) + 1
  const bits = (((u8(b, o + 12) & 1) << 4) | (u8(b, o + 13) >> 4)) + 1
  const samples = (u8(b, o + 13) & 0x0f) * 2 ** 32 + u32be(b, o + 14)
  return { rate, channels, bits, samples }
}

function vorbisTitle(b: Buffer): string | undefined {
  let pos = 4 + u32le(b, 0)
  const count = u32le(b, pos)
  pos += 4
  for (let i = 0; i < Math.min(count, 1024) && pos + 4 <= b.length; i++) {
    const len = u32le(b, pos)
    const text = b.toString('utf8', pos + 4, Math.min(b.length, pos + 4 + len))
    pos += 4 + len
    const eq = text.indexOf('=')
    if (eq > 0 && text.slice(0, eq).toUpperCase() === 'TITLE') return text.slice(eq + 1).trim() || undefined
  }
  return undefined
}

export async function parseFlac(src: ByteSource): Promise<ProbeInfo | null> {
  const id3 = await readId3(src)
  let pos = id3.size
  if (ascii(await src.read(pos, 4), 0, 4) !== 'fLaC') return null
  pos += 4
  const info = emptyInfo('flac', 'audio', 'audio/flac')
  info.title = id3.title
  info.cover = id3.cover
  let found = false
  for (let n = 0; n < 128 && pos + 4 <= src.size; n++) {
    const h = await src.read(pos, 4)
    if (h.length < 4) break
    const last = (h[0]! & 0x80) !== 0
    const type = h[0]! & 0x7f
    const len = (h[1]! << 16) | (h[2]! << 8) | h[3]!
    const start = pos + 4
    if (type === 0 && len >= 34) {
      const s = streamInfo(await src.read(start, 34), 0)
      info.audio.push({ index: 0, codec: 'flac', channels: s.channels })
      if (s.rate > 0 && s.samples > 0) info.durationSec = s.samples / s.rate
      found = true
    } else if (type === 4 && !info.title) {
      info.title = vorbisTitle(await src.read(start, Math.min(len, 1024 * 1024)))
    } else if (type === 6 && !info.cover) {
      const p = await src.read(start, Math.min(len, 4096))
      const mimeLen = u32be(p, 4)
      const mime = ascii(p, 8, 8 + mimeLen).toLowerCase()
      const descLen = u32be(p, 8 + mimeLen)
      const dataLenAt = 8 + mimeLen + 4 + descLen + 16
      const dataLen = u32be(p, dataLenAt)
      if (dataLenAt + 4 <= p.length && dataLen > 0 && dataLenAt + 4 + dataLen <= len) {
        info.cover = { offset: start + dataLenAt + 4, length: dataLen, mime: mime.includes('png') ? 'image/png' : 'image/jpeg' }
      }
    }
    pos = start + len
    if (last) break
  }
  return found ? info : null
}

// ---- WAV ----------------------------------------------------------------------------------------

function wavCodec(tag: number, bits: number): string | undefined {
  if (tag === 1) return bits === 8 ? 'pcm_u8' : bits === 24 ? 'pcm_s24le' : bits === 32 ? 'pcm_s32le' : 'pcm_s16le'
  if (tag === 3) return bits === 64 ? 'pcm_f64le' : 'pcm_f32le'
  const map: Record<number, string> = { 6: 'pcm_alaw', 7: 'pcm_mulaw', 0x11: 'adpcm_ima_wav', 0x55: 'mp3', 0x50: 'mp2', 0x2000: 'ac3', 0x2001: 'dts', 0xff: 'aac' }
  return map[tag]
}

export async function parseWav(src: ByteSource): Promise<ProbeInfo | null> {
  const h = await src.read(0, 12)
  const riff = ascii(h, 0, 4)
  if ((riff !== 'RIFF' && riff !== 'RF64') || ascii(h, 8, 12) !== 'WAVE') return null
  const info = emptyInfo('wav', 'audio', 'audio/wav')
  let pos = 12
  let byteRate = 0
  let dataSize = -1
  let ds64 = 0
  let haveFmt = false
  for (let n = 0; n < 256 && pos + 8 <= src.size; n++) {
    const c = await src.read(pos, 8)
    if (c.length < 8) break
    const id = ascii(c, 0, 4)
    const size = u32le(c, 4)
    if (id === 'fmt ') {
      const f = await src.read(pos + 8, Math.min(size, 64))
      let tag = u16le(f, 0)
      const channels = u16le(f, 2)
      byteRate = u32le(f, 8)
      const bits = u16le(f, 14)
      if (tag === 0xfffe && f.length >= 26) tag = u16le(f, 24)
      info.audio.push({ index: 0, codec: wavCodec(tag, bits), channels: positive(channels) })
      haveFmt = true
    } else if (id === 'ds64') {
      const d = await src.read(pos + 8, 16)
      ds64 = u64le(d, 8)
    } else if (id === 'data') {
      dataSize = size === 0xffffffff && ds64 > 0 ? ds64 : size
      break
    }
    pos += 8 + size + (size & 1)
  }
  if (!haveFmt) return null
  if (dataSize >= 0 && byteRate > 0) {
    const available = Math.max(0, src.size - pos - 8)
    info.durationSec = positive(Math.min(dataSize, available) / byteRate)
  }
  return info
}

// ---- Ogg ----------------------------------------------------------------------------------------

interface OggStream {
  serial: number
  codec: string
  channels?: number
  rate: number
  preskip: number
  video: boolean
}

function oggPage(b: Buffer, o: number): { headerType: number; granule: number; serial: number; dataStart: number; firstPacket: Buffer; end: number } | null {
  if (ascii(b, o, o + 4) !== 'OggS' || u8(b, o + 4) !== 0) return null
  const segments = u8(b, o + 26)
  const tableEnd = o + 27 + segments
  if (tableEnd > b.length) return null
  let total = 0
  let first = -1
  for (let i = 0; i < segments; i++) {
    const lace = b[o + 27 + i]!
    total += lace
    if (first < 0 && lace < 255) first = total
  }
  const granuleLow = u32le(b, o + 6)
  const granuleHigh = b.readInt32LE(o + 10)
  return {
    headerType: u8(b, o + 5),
    granule: granuleHigh * 2 ** 32 + granuleLow,
    serial: u32le(b, o + 14),
    dataStart: tableEnd,
    firstPacket: b.subarray(tableEnd, Math.min(b.length, tableEnd + (first < 0 ? total : first))),
    end: tableEnd + total,
  }
}

function identify(serial: number, p: Buffer): OggStream | null {
  if (ascii(p, 0, 7) === '\x01vorbis') return { serial, codec: 'vorbis', channels: u8(p, 11), rate: u32le(p, 12), preskip: 0, video: false }
  if (ascii(p, 0, 8) === 'OpusHead') return { serial, codec: 'opus', channels: u8(p, 9), rate: 48000, preskip: u16le(p, 10), video: false }
  if (ascii(p, 0, 5) === '\x7fFLAC' && ascii(p, 9, 13) === 'fLaC') {
    const s = streamInfo(p, 17)
    return { serial, codec: 'flac', channels: s.channels, rate: s.rate, preskip: 0, video: false }
  }
  if (ascii(p, 0, 7) === '\x80theora') return { serial, codec: 'theora', rate: 0, preskip: 0, video: true }
  if (ascii(p, 0, 8) === 'Speex   ') return { serial, codec: 'speex', channels: u32le(p, 48), rate: u32le(p, 36), preskip: 0, video: false }
  return null
}

export async function parseOgg(src: ByteSource): Promise<ProbeInfo | null> {
  const b = await src.read(0, 64 * 1024)
  const streams: OggStream[] = []
  let pos = 0
  for (let n = 0; n < 16; n++) {
    const page = oggPage(b, pos)
    if (!page || !(page.headerType & 2)) break
    const s = identify(page.serial, page.firstPacket)
    if (s) streams.push(s)
    pos = page.end
  }
  if (streams.length === 0) return null
  const video = streams.find(s => s.video)
  const audio = streams.find(s => !s.video)
  const info = emptyInfo('ogg', video ? 'video' : 'audio', video ? 'video/ogg' : 'audio/ogg')
  if (video) info.video = { index: streams.indexOf(video), codec: video.codec }
  if (audio) info.audio.push({ index: streams.indexOf(audio), codec: audio.codec, channels: positive(audio.channels) })
  // Duration: granule position of the last page of the audio stream (or the first stream).
  const timed = audio ?? streams[0]!
  if (timed.rate > 0) {
    const tailStart = Math.max(0, src.size - 64 * 1024)
    const tail = await src.read(tailStart, 64 * 1024)
    for (let i = tail.length - 27; i >= 0; i--) {
      if (tail[i] !== 0x4f || ascii(tail, i, i + 4) !== 'OggS') continue
      const page = oggPage(tail, i)
      if (!page || page.serial !== timed.serial || page.granule < 0) continue
      info.durationSec = positive((page.granule - timed.preskip) / timed.rate)
      break
    }
  }
  return info
}

// ---- ADTS AAC -----------------------------------------------------------------------------------

const AAC_RATES = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350]

export async function parseAdts(src: ByteSource): Promise<ProbeInfo | null> {
  const id3 = await readId3(src)
  const b = await src.read(id3.size, 256 * 1024)
  if (b.length < 7 || b[0] !== 0xff || (b[1]! & 0xf6) !== 0xf0) return null
  const rate = AAC_RATES[(b[2]! >> 2) & 0xf]
  if (!rate) return null
  const config = ((b[2]! & 1) << 2) | (b[3]! >> 6)
  let pos = 0
  let frames = 0
  while (pos + 7 <= b.length && frames < 400) {
    if (b[pos] !== 0xff || (b[pos + 1]! & 0xf6) !== 0xf0) break
    const len = ((b[pos + 3]! & 3) << 11) | (b[pos + 4]! << 3) | (b[pos + 5]! >> 5)
    if (len < 7) break
    pos += len
    frames++
  }
  const info = emptyInfo('aac', 'audio', 'audio/aac')
  info.title = id3.title
  info.audio.push({ index: 0, codec: 'aac', channels: config === 7 ? 8 : positive(config) })
  if (frames > 0) {
    const average = Math.min(pos, b.length) / frames
    info.durationSec = positive((((src.size - id3.size) / average) * 1024) / rate)
  }
  return info
}

