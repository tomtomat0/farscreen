/**
 * What the media module knows about a file after probing (internal; MediaItem is the public view),
 * file-type tables, and the static list of what Chromium's own player can decode.
 * Codec names always follow ffprobe's vocabulary (h264, hevc, aac, ac3, eac3, pcm_s16le…), because
 * the drivers compare against those exact strings.
 */
import type { MediaKind } from '../../shared/model.ts'

export type Container =
  | 'mp4' | 'mov' | 'matroska' | 'webm' | 'mp3' | 'flac' | 'wav' | 'ogg' | 'aac' | 'mpegts' | 'avi' | 'asf'
  | 'mpeg' | 'flv' | 'aiff' | 'ac3' | 'image'

export interface VideoStream {
  /** ffmpeg stream index (for -map), when known. */
  index?: number
  codec?: string
  width?: number
  height?: number
  /**
   * Not plain 8-bit 4:2:0: more than 8 bits per sample (10-bit HEVC/H.264, HDR) or 4:2:2/4:4:4/RGB
   * chroma (H.264 High 4:2:2/4:4:4). Needs re-encoding for most TVs.
   */
  highBitDepth?: boolean
  fps?: number
}

export interface AudioStream {
  index?: number
  codec?: string
  channels?: number
  language?: string
  title?: string
  default?: boolean
}

export interface SubtitleStream {
  index?: number
  codec?: string
  language?: string
  title?: string
  /** Text-based (convertible to WebVTT); bitmap subtitles are not. */
  text: boolean
  forced?: boolean
}

export interface CoverRef {
  offset: number
  length: number
  mime: string
}

export interface ProbeInfo {
  container: Container
  kind: MediaKind
  mime: string
  title?: string
  durationSec?: number
  video?: VideoStream
  audio: AudioStream[]
  subtitles: SubtitleStream[]
  /** Embedded cover art (byte range inside the file). */
  cover?: CoverRef
}

export function emptyInfo(container: Container, kind: MediaKind, mime: string): ProbeInfo {
  return { container, kind, mime, audio: [], subtitles: [] }
}

/** Codecs of subtitle streams ffmpeg can turn into WebVTT. */
export const TEXT_SUBTITLE_CODECS = new Set(['subrip', 'srt', 'ass', 'ssa', 'mov_text', 'webvtt', 'text'])

export interface TypeEntry {
  kind: MediaKind
  mime: string
  container: Container
}

const T = (kind: MediaKind, mime: string, container: Container): TypeEntry => ({ kind, mime, container })

/** File extensions Farscreen accepts, lower-case without dot. */
export const EXTENSIONS: Record<string, TypeEntry> = {
  mp4: T('video', 'video/mp4', 'mp4'),
  m4v: T('video', 'video/mp4', 'mp4'),
  mov: T('video', 'video/quicktime', 'mov'),
  '3gp': T('video', 'video/3gpp', 'mp4'),
  mkv: T('video', 'video/x-matroska', 'matroska'),
  webm: T('video', 'video/webm', 'webm'),
  avi: T('video', 'video/x-msvideo', 'avi'),
  ts: T('video', 'video/mp2t', 'mpegts'),
  m2ts: T('video', 'video/mp2t', 'mpegts'),
  mts: T('video', 'video/mp2t', 'mpegts'),
  wmv: T('video', 'video/x-ms-wmv', 'asf'),
  mpg: T('video', 'video/mpeg', 'mpeg'),
  mpeg: T('video', 'video/mpeg', 'mpeg'),
  flv: T('video', 'video/x-flv', 'flv'),
  ogv: T('video', 'video/ogg', 'ogg'),
  mp3: T('audio', 'audio/mpeg', 'mp3'),
  m4a: T('audio', 'audio/mp4', 'mp4'),
  aac: T('audio', 'audio/aac', 'aac'),
  flac: T('audio', 'audio/flac', 'flac'),
  wav: T('audio', 'audio/wav', 'wav'),
  ogg: T('audio', 'audio/ogg', 'ogg'),
  oga: T('audio', 'audio/ogg', 'ogg'),
  opus: T('audio', 'audio/ogg', 'ogg'),
  wma: T('audio', 'audio/x-ms-wma', 'asf'),
  mka: T('audio', 'audio/x-matroska', 'matroska'),
  aiff: T('audio', 'audio/aiff', 'aiff'),
  aif: T('audio', 'audio/aiff', 'aiff'),
  ac3: T('audio', 'audio/ac3', 'ac3'),
  jpg: T('image', 'image/jpeg', 'image'),
  jpeg: T('image', 'image/jpeg', 'image'),
  png: T('image', 'image/png', 'image'),
  gif: T('image', 'image/gif', 'image'),
  webp: T('image', 'image/webp', 'image'),
  bmp: T('image', 'image/bmp', 'image'),
  avif: T('image', 'image/avif', 'image'),
}

/** Pictures we recognise but cannot send anywhere. */
export const HEIC_EXTENSIONS = new Set(['heic', 'heif'])

export function extensionOf(path: string): string {
  const name = path.split(/[\\/]/).pop() ?? ''
  const dot = name.lastIndexOf('.')
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : ''
}

/** Mime type of a container once the kind (video or audio only) is known. */
export function mimeFor(container: Container, kind: MediaKind, fallback: string): string {
  const video = kind === 'video'
  switch (container) {
    case 'mp4': return video ? (fallback === 'video/3gpp' ? fallback : 'video/mp4') : 'audio/mp4'
    case 'mov': return video ? 'video/quicktime' : 'audio/mp4'
    case 'matroska': return video ? 'video/x-matroska' : 'audio/x-matroska'
    case 'webm': return video ? 'video/webm' : 'audio/webm'
    case 'ogg': return video ? 'video/ogg' : 'audio/ogg'
    case 'mp3': return 'audio/mpeg'
    case 'flac': return 'audio/flac'
    case 'wav': return 'audio/wav'
    case 'aac': return 'audio/aac'
    case 'mpegts': return 'video/mp2t'
    case 'avi': return 'video/x-msvideo'
    case 'asf': return video ? 'video/x-ms-wmv' : 'audio/x-ms-wma'
    default: return fallback
  }
}

// ---- Chromium's own <video> (the engine's hidden player, used to re-capture files) ------------

const CHROMIUM_CONTAINERS = new Set<Container>(['mp4', 'mov', 'webm', 'matroska', 'ogg', 'mp3', 'flac', 'wav', 'aac'])
/**
 * Checked with canPlayType() in Electron 45 (Chromium 156): H.264 also in Matroska, VP8/VP9/AV1;
 * no Theora, no AC-3/E-AC-3. HEVC depends on the machine's hardware decoder (it was available on
 * the development laptop), so it is allowed on Windows and fails at playback where it is missing.
 */
const CHROMIUM_VIDEO = new Set(['h264', 'vp8', 'vp9', 'av1'])
const CHROMIUM_AUDIO = new Set(['aac', 'mp3', 'opus', 'vorbis', 'flac', 'pcm_u8', 'pcm_s16le', 'pcm_s24le', 'pcm_s32le', 'pcm_f32le'])

/** Whether the engine can play the file itself (all codecs must be known). */
export function chromiumCanPlay(info: ProbeInfo, platform: string): boolean {
  if (info.kind === 'image' || !CHROMIUM_CONTAINERS.has(info.container)) return false
  if (info.video) {
    const codec = info.video.codec
    const hevc = codec === 'hevc' && platform === 'win32' && !info.video.highBitDepth
    if (!codec || (!CHROMIUM_VIDEO.has(codec) && !hevc)) return false
  }
  const audio = info.audio[0]
  if (audio && (!audio.codec || !CHROMIUM_AUDIO.has(audio.codec))) return false
  return !!info.video || !!audio
}

// ---- languages ----------------------------------------------------------------------------------

/** ISO 639-2 (bibliographic and terminology) to 639-1 for the common ones. */
const ISO3: Record<string, string> = {
  eng: 'en', ger: 'de', deu: 'de', fre: 'fr', fra: 'fr', spa: 'es', ita: 'it', por: 'pt', dut: 'nl', nld: 'nl',
  swe: 'sv', nor: 'no', nob: 'nb', nno: 'nn', dan: 'da', fin: 'fi', pol: 'pl', cze: 'cs', ces: 'cs', slo: 'sk',
  slk: 'sk', rus: 'ru', ukr: 'uk', tur: 'tr', jpn: 'ja', chi: 'zh', zho: 'zh', kor: 'ko', ara: 'ar', heb: 'he',
  hin: 'hi', gre: 'el', ell: 'el', hun: 'hu', rum: 'ro', ron: 'ro', bul: 'bg', hrv: 'hr', srp: 'sr', slv: 'sl',
  est: 'et', lav: 'lv', lit: 'lt', tha: 'th', vie: 'vi', ind: 'id', may: 'ms', msa: 'ms', per: 'fa', fas: 'fa',
  cat: 'ca', ice: 'is', isl: 'is', gle: 'ga', wel: 'cy', cym: 'cy', baq: 'eu', eus: 'eu', glg: 'gl',
}

let displayNames: Intl.DisplayNames | null | undefined

/** Normalises a language tag (ISO 639-2 codes become 639-1); undefined for "und" and junk. */
export function normalizeLanguage(raw: string | undefined): string | undefined {
  if (!raw) return undefined
  let tag = raw.trim().replace(/_/g, '-')
  if (!/^[A-Za-z]{2,3}(-[A-Za-z0-9]{1,8})*$/.test(tag)) return undefined
  const [primary, ...rest] = tag.split('-')
  const lower = primary!.toLowerCase()
  if (lower === 'und' || lower === 'mul' || lower === 'zxx' || lower === 'mis') return undefined
  tag = [ISO3[lower] ?? lower, ...rest].join('-')
  try {
    return Intl.getCanonicalLocales(tag)[0]
  } catch {
    return undefined
  }
}

/** "English", "Brazilian Portuguese"… or undefined when unknown. */
export function languageName(tag: string | undefined): string | undefined {
  if (!tag) return undefined
  if (displayNames === undefined) {
    try {
      displayNames = new Intl.DisplayNames(['en'], { type: 'language', fallback: 'none' })
    } catch {
      displayNames = null
    }
  }
  try {
    return displayNames?.of(tag) ?? undefined
  } catch {
    return undefined
  }
}
