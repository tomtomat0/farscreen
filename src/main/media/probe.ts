/**
 * Probing a file: identify it by content (extension only as a hint), read its headers with the
 * built-in parsers, and let ffprobe refine stream details when it is installed.
 */
import { basename } from 'node:path'
import { FarscreenError } from '../../shared/model.ts'
import type { Container, ProbeInfo, SubtitleStream } from './formats.ts'
import { EXTENSIONS, HEIC_EXTENSIONS, TEXT_SUBTITLE_CODECS, emptyInfo, extensionOf, mimeFor, normalizeLanguage } from './formats.ts'
import { parseAdts, parseFlac, parseMp3, parseOgg, parseWav, readId3 } from './parse-audio.ts'
import { looksLikeEbml, parseMkv } from './parse-mkv.ts'
import { HEIF_BRANDS, looksLikeIsoBmff, parseMp4, readBrand } from './parse-mp4.ts'
import { looksLikeTs, parseAvi, parseImage, parseTs } from './parse-misc.ts'
import type { ByteSource } from './source.ts'
import { ascii, positive } from './source.ts'
import type { Spawner } from './tools.ts'
import { runTool } from './tools.ts'

const ASF_GUID = Buffer.from([0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11])

/** Which parser the first bytes call for. */
export function sniff(head: Buffer): Container | 'heic' | null {
  if (head.length < 4) return null
  if (looksLikeIsoBmff(head)) {
    const brand = ascii(head, 8, 12)
    if (ascii(head, 4, 8) === 'ftyp' && HEIF_BRANDS.has(brand)) return 'heic'
    return brand === 'qt  ' ? 'mov' : 'mp4'
  }
  if (looksLikeEbml(head)) return 'matroska'
  if (ascii(head, 0, 4) === 'fLaC') return 'flac'
  if (ascii(head, 0, 4) === 'OggS') return 'ogg'
  if ((ascii(head, 0, 4) === 'RIFF' || ascii(head, 0, 4) === 'RF64') && ascii(head, 8, 12) === 'WAVE') return 'wav'
  if (ascii(head, 0, 4) === 'RIFF' && ascii(head, 8, 12) === 'AVI ') return 'avi'
  if (ascii(head, 0, 4) === 'RIFF' && ascii(head, 8, 12) === 'WEBP') return 'image'
  if (head.subarray(0, 8).equals(ASF_GUID)) return 'asf'
  if (head[0] === 0x89 && ascii(head, 1, 4) === 'PNG') return 'image'
  if (ascii(head, 0, 4) === 'GIF8') return 'image'
  if (head[0] === 0xff && head[1] === 0xd8 && head[2] === 0xff) return 'image'
  if (ascii(head, 0, 2) === 'BM' && head.length >= 26) return 'image'
  if (ascii(head, 0, 3) === 'FLV') return 'flv'
  if (head[0] === 0 && head[1] === 0 && head[2] === 1 && (head[3] === 0xba || head[3] === 0xb3)) return 'mpeg'
  if (ascii(head, 0, 4) === 'FORM' && (ascii(head, 8, 12) === 'AIFF' || ascii(head, 8, 12) === 'AIFC')) return 'aiff'
  if (head[0] === 0x0b && head[1] === 0x77) return 'ac3'
  if (looksLikeTs(head)) return 'mpegts'
  if (ascii(head, 0, 3) === 'ID3') return 'mp3' // could also be ADTS or FLAC behind ID3: resolved below
  if (head[0] === 0xff && (head[1]! & 0xf6) === 0xf0) return 'aac'
  if (head[0] === 0xff && (head[1]! & 0xe0) === 0xe0) return 'mp3'
  return null
}

function plainName(path: string): string {
  const name = basename(path)
  const dot = name.lastIndexOf('.')
  return dot > 0 ? name.slice(0, dot) : name
}

const unreadable = (name: string): FarscreenError =>
  new FarscreenError('invalid', `"${name}" could not be read. The file may be damaged.`)

/** Header-only probe. Throws FarscreenError with a plain sentence when the file cannot be used. */
export async function probeHeaders(src: ByteSource, path: string): Promise<ProbeInfo> {
  const name = basename(path)
  const ext = extensionOf(path)
  if (HEIC_EXTENSIONS.has(ext)) throw heic(name)
  if (src.size === 0) throw new FarscreenError('invalid', `"${name}" is empty.`)
  const head = await src.read(0, 4096)
  let kind = sniff(head)
  if (kind === 'mp3' && ascii(head, 0, 3) === 'ID3') {
    // Look behind the tag: FLAC and AAC files sometimes carry one too.
    const id3 = await readId3(src)
    const after = await src.read(id3.size, 16)
    const inner = sniff(after)
    if (inner === 'flac' || inner === 'aac') kind = inner
  }
  const byExt = EXTENSIONS[ext]
  if (kind === 'heic') throw heic(name)
  if (kind === null) {
    if (!byExt) throw unsupported(name)
    throw unreadable(name)
  }
  const fallbackMime = byExt?.container === kind ? byExt.mime : mimeFor(kind, byExt?.kind ?? 'video', byExt?.mime ?? 'application/octet-stream')
  let info: ProbeInfo | null = null
  switch (kind) {
    case 'mp4':
    case 'mov':
      info = await parseMp4(src, fallbackMime)
      break
    case 'matroska':
      info = await parseMkv(src)
      break
    case 'mp3':
      info = await parseMp3(src)
      break
    case 'flac':
      info = await parseFlac(src)
      break
    case 'wav':
      info = await parseWav(src)
      break
    case 'ogg':
      info = await parseOgg(src)
      break
    case 'aac':
      info = await parseAdts(src)
      break
    case 'mpegts':
      info = await parseTs(src)
      break
    case 'avi':
      info = await parseAvi(src)
      break
    case 'image': {
      const picture = await parseImage(src)
      if (picture) {
        info = emptyInfo('image', 'image', picture.mime)
        if (picture.width) info.video = { width: picture.width, height: picture.height }
      }
      break
    }
    default: {
      // Containers without a built-in reader: accepted on their extension, details unknown.
      const mediaKind = byExt && byExt.kind !== 'image' ? byExt.kind : kind === 'aiff' || kind === 'ac3' ? 'audio' : 'video'
      info = emptyInfo(kind, mediaKind, byExt?.container === kind ? byExt.mime : mimeFor(kind, mediaKind, fallbackMime))
      if (kind === 'ac3') info.audio.push({ index: 0, codec: 'ac3' })
    }
  }
  if (!info) throw unreadable(name)
  return info
}

function heic(name: string): FarscreenError {
  return new FarscreenError('unsupported', `"${name}" is a HEIC picture, which TVs and browsers cannot show. Save it as JPEG first.`)
}

function unsupported(name: string): FarscreenError {
  return new FarscreenError('unsupported', `"${name}" is not a video, music or picture file Farscreen can play.`)
}

export function displayTitle(info: ProbeInfo, path: string): string {
  const t = info.title?.replace(/[\u0000-\u001f]/g, '').trim()
  return t && t.length <= 300 ? t : plainName(path)
}

// ---- ffprobe ------------------------------------------------------------------------------------

interface FfStream {
  index?: unknown
  codec_type?: unknown
  codec_name?: unknown
  width?: unknown
  height?: unknown
  pix_fmt?: unknown
  avg_frame_rate?: unknown
  r_frame_rate?: unknown
  channels?: unknown
  disposition?: { default?: unknown; forced?: unknown; attached_pic?: unknown }
  tags?: { language?: unknown; title?: unknown }
}

const FFPROBE_TIMEOUT_MS = 15_000

const num = (v: unknown): number | undefined => {
  const n = typeof v === 'number' ? v : typeof v === 'string' ? Number.parseFloat(v) : NaN
  return Number.isFinite(n) ? n : undefined
}
const text = (v: unknown, max = 200): string | undefined => (typeof v === 'string' && v.trim() ? v.trim().slice(0, max) : undefined)

/** ffprobe pixel formats of 8-bit 4:2:0 video, the only kind TVs and Chromium decode everywhere. */
const PLAIN_420 = new Set(['yuv420p', 'yuvj420p', 'nv12', 'nv21'])

function rate(v: unknown): number | undefined {
  if (typeof v !== 'string') return undefined
  const [a, b] = v.split('/').map(Number)
  return a && b ? positive(a / b) : undefined
}

/** Merges ffprobe's JSON into header-derived info (ffprobe wins on stream details). */
export function applyFfprobe(base: ProbeInfo, json: unknown): ProbeInfo {
  if (!json || typeof json !== 'object') return base
  const root = json as { streams?: unknown; format?: { duration?: unknown; tags?: Record<string, unknown> } }
  const streams = Array.isArray(root.streams) ? (root.streams as FfStream[]).slice(0, 256) : []
  const info: ProbeInfo = { ...base, audio: [], subtitles: [], video: undefined }
  for (const s of streams) {
    if (!s || typeof s !== 'object') continue
    const index = num(s.index)
    const codec = text(s.codec_name, 40)
    const language = normalizeLanguage(text(s.tags?.language, 20))
    const title = text(s.tags?.title)
    if (s.codec_type === 'video') {
      if (num(s.disposition?.attached_pic) === 1 || info.video || base.kind === 'image') continue
      const pix = text(s.pix_fmt, 40) ?? ''
      // Anything but 8-bit 4:2:0 (10-bit, 4:2:2, 4:4:4, RGB) has to be re-encoded, as the header parsers decide too.
      const known = pix !== '' && pix !== 'unknown' && pix !== 'none'
      info.video = {
        index, codec, width: positive(num(s.width)), height: positive(num(s.height)),
        highBitDepth: (known ? !PLAIN_420.has(pix) : base.video?.highBitDepth === true) || undefined,
        fps: rate(s.avg_frame_rate) ?? rate(s.r_frame_rate),
      }
    } else if (s.codec_type === 'audio') {
      info.audio.push({ index, codec, channels: positive(num(s.channels)), language, title, default: num(s.disposition?.default) === 1 })
    } else if (s.codec_type === 'subtitle') {
      const sub: SubtitleStream = { index, codec, language, title, text: !!codec && TEXT_SUBTITLE_CODECS.has(codec), forced: num(s.disposition?.forced) === 1 || undefined }
      info.subtitles.push(sub)
    }
  }
  if (base.kind === 'image') return { ...base }
  if (!info.video && info.audio.length === 0) return base
  info.kind = info.video ? 'video' : 'audio'
  info.mime = mimeFor(info.container, info.kind, base.mime)
  info.durationSec = positive(num(root.format?.duration)) ?? base.durationSec
  const tags = root.format?.tags
  const tagTitle = tags && typeof tags === 'object' ? text(tags.title ?? tags.TITLE, 300) : undefined
  info.title = base.title ?? tagTitle
  // A default audio track goes first: it is the one played and converted.
  const preferred = info.audio.findIndex(a => a.default)
  if (preferred > 0) info.audio.unshift(...info.audio.splice(preferred, 1))
  return info
}

export async function runFfprobe(spawner: Spawner, ffprobe: string, path: string, signal?: AbortSignal): Promise<unknown | null> {
  const r = await runTool(
    spawner, ffprobe,
    ['-v', 'error', '-hide_banner', '-print_format', 'json', '-show_format', '-show_streams', '-i', path],
    { timeoutMs: FFPROBE_TIMEOUT_MS, maxStdout: 8 * 1024 * 1024, signal },
  )
  if (r.code !== 0) return null
  try {
    return JSON.parse(r.stdout.toString('utf8'))
  } catch {
    return null
  }
}
