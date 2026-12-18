/** Pure knowledge about Cast devices: advertisements, models, formats. */
import { isIP } from 'node:net'
import type { MediaItem, Receiver, ReceiverKind } from '../../../shared/model.ts'
import { capabilities } from '../../core/types.ts'
import type { LiveFormat, LiveLimits, MdnsService, MediaSupport, ReceiverDraft } from '../../core/types.ts'

export const CAST_TYPE = '_googlecast._tcp.local'
export const CAST_PORT = 8009

/** `ca` TXT bits. */
const CA_VIDEO_OUT = 1
const CA_AUDIO_OUT = 4
const CA_MULTIZONE_GROUP = 32

export type DeviceClass = 'video' | 'audio' | 'group'

/** Lower-case `md` values with a known class (pychromecast's table plus newer names). */
const MODEL_CLASS: Record<string, DeviceClass> = {
  chromecast: 'video',
  'eureka dongle': 'video',
  'chromecast ultra': 'video',
  'chromecast hd': 'video',
  'google tv streamer': 'video',
  'google nest hub': 'video',
  'google nest hub max': 'video',
  'google home hub': 'video',
  'chromecast audio': 'audio',
  'google home': 'audio',
  'google home mini': 'audio',
  'google home max': 'audio',
  'google nest mini': 'audio',
  'nest audio': 'audio',
  'google nest audio': 'audio',
  'google cast group': 'group',
}

/** Device id as Cast writes it in TXT `id`: hex, lower-case, no hyphens. */
export function normalizeId(raw: string | undefined): string | null {
  const id = (raw ?? '').trim().toLowerCase().replace(/-/g, '')
  return /^[0-9a-f]{8,64}$/.test(id) ? id : null
}

export function classify(port: number, md: string | undefined, ca: string | undefined): DeviceClass {
  if (port !== CAST_PORT) return 'group'
  const known = MODEL_CLASS[(md ?? '').trim().toLowerCase()]
  if (known) return known
  const bits = /^\d{1,10}$/.test((ca ?? '').trim()) ? Number(ca) : NaN
  if (!Number.isFinite(bits)) return 'video'
  if (bits & CA_VIDEO_OUT) return 'video'
  if (bits & CA_MULTIZONE_GROUP) return 'group'
  if (bits & CA_AUDIO_OUT) return 'audio'
  return 'video'
}

const KIND: Record<DeviceClass, ReceiverKind> = { video: 'tv', audio: 'speaker', group: 'group' }

export function draftFor(args: {
  id: string; name: string; host: string; port: number; cls: DeviceClass; model?: string; manufacturer?: string
}): ReceiverDraft {
  const video = args.cls === 'video'
  return {
    id: `cast:${args.id}`,
    family: 'cast',
    name: args.name.slice(0, 120) || 'Cast device',
    kind: KIND[args.cls],
    model: args.model || undefined,
    manufacturer: args.manufacturer || (args.model ? 'Google' : undefined),
    host: args.host,
    port: args.port,
    auth: 'none',
    capabilities: capabilities({
      liveVideo: video,
      liveAudio: true,
      mediaVideo: video,
      mediaAudio: true,
      images: video,
      volume: true,
      liveLatency: 'seconds',
      // The Default Media Receiver shows WebVTT text tracks.
      subtitles: video,
    }),
    note: args.cls === 'group' ? 'Plays sound on every speaker of the group.' : undefined,
    meta: { castId: args.id, cls: args.cls, md: args.model ?? '' },
  }
}

/** Prefers IPv4, never returns a host name. */
export function pickAddress(addresses: string[]): string | null {
  return addresses.find(a => isIP(a) === 4) ?? addresses.find(a => isIP(a) === 6) ?? null
}

export function fromService(service: MdnsService): ReceiverDraft | null {
  if (service.type.toLowerCase() !== CAST_TYPE) return null
  const id = normalizeId(service.txt.id)
  const host = pickAddress(service.addresses)
  if (!id || !host || !(service.port > 0 && service.port < 65536)) return null
  const md = service.txt.md?.trim()
  return draftFor({
    id,
    name: service.txt.fn?.trim() || service.name,
    host,
    port: service.port,
    cls: classify(service.port, md, service.txt.ca),
    model: md,
  })
}

/** Instance names end in the device id (`Chromecast-Ultra-0123…`); only a fallback. */
export function idFromInstance(name: string): string | null {
  const m = /([0-9a-f]{32})$/i.exec(name.replace(/-/g, ''))
  return m ? `cast:${m[1]!.toLowerCase()}` : null
}

// ---- models and decoders (Google's supported media table) --------------------------------------

interface ModelInfo {
  limits: LiveLimits
  vp9: boolean
  hevc: boolean
  av1: boolean
}

const HD30: LiveLimits = { maxWidth: 1920, maxHeight: 1080, maxFps: 30, maxVideoKbps: 8000 }
const HD60: LiveLimits = { maxWidth: 1920, maxHeight: 1080, maxFps: 60, maxVideoKbps: 10000 }

export function modelInfo(receiver: Pick<Receiver, 'meta' | 'model'>): ModelInfo {
  const md = (receiver.meta.md || receiver.model || '').toLowerCase()
  if (/nest hub max/.test(md)) return { limits: { maxWidth: 1280, maxHeight: 720, maxFps: 30, maxVideoKbps: 4000 }, vp9: true, hevc: false, av1: false }
  if (/nest hub|home hub/.test(md)) return { limits: { maxWidth: 1280, maxHeight: 720, maxFps: 60, maxVideoKbps: 5000 }, vp9: true, hevc: false, av1: false }
  if (/tv streamer/.test(md)) return { limits: { maxWidth: 3840, maxHeight: 2160, maxFps: 60, maxVideoKbps: 25000 }, vp9: true, hevc: true, av1: true }
  if (/google tv/.test(md)) return { limits: { maxWidth: 3840, maxHeight: 2160, maxFps: 30, maxVideoKbps: 20000 }, vp9: true, hevc: true, av1: false }
  // Ultra: H.264 is limited to 1080p60 even though VP9/HEVC go to 4K.
  if (/ultra/.test(md)) return { limits: HD60, vp9: true, hevc: true, av1: false }
  // Plain "Chromecast" covers 1st to 3rd generation; TVs with Cast built in are vendor specific.
  return { limits: HD30, vp9: false, hevc: false, av1: false }
}

export function isAudioOnly(receiver: Pick<Receiver, 'capabilities'>): boolean {
  return !receiver.capabilities.liveVideo && !receiver.capabilities.mediaVideo
}

export function liveFormatsFor(receiver: Receiver, want: { video: boolean; audio: boolean }): LiveFormat[] {
  if (want.video) {
    if (!receiver.capabilities.liveVideo) return []
    const aac = want.audio ? ('aac' as const) : null
    // Endless fragmented MP4 first (proven by mkchromecast/go-chromecast), WebM next (VLC), HLS last.
    return [
      { transport: 'live-http', container: 'mp4', videoCodec: 'h264', audioCodec: aac },
      { transport: 'live-http', container: 'webm', videoCodec: 'vp8', audioCodec: want.audio ? 'opus' : null },
      { transport: 'hls', segments: 'fmp4', videoCodec: 'h264', audioCodec: aac },
    ]
  }
  if (!want.audio || !receiver.capabilities.liveAudio) return []
  return [
    { transport: 'live-http', container: 'mp4', videoCodec: null, audioCodec: 'aac' },
    { transport: 'live-http', container: 'webm', videoCodec: null, audioCodec: 'opus' },
  ]
}

// ---- files ---------------------------------------------------------------------------------------

/** File MIME type -> what to announce in LOAD. */
const VIDEO_MIME: Record<string, string> = {
  'video/mp4': 'video/mp4',
  'video/x-m4v': 'video/mp4',
  'video/quicktime': 'video/mp4',
  'video/webm': 'video/webm',
  'video/x-matroska': 'video/x-matroska',
  'video/mp2t': 'video/mp2t',
}
const AUDIO_MIME: Record<string, string> = {
  'audio/mpeg': 'audio/mpeg',
  'audio/mp3': 'audio/mpeg',
  'audio/mp4': 'audio/mp4',
  'audio/x-m4a': 'audio/mp4',
  'audio/m4a': 'audio/mp4',
  'audio/aac': 'audio/aac',
  'audio/aacp': 'audio/aac',
  'audio/flac': 'audio/flac',
  'audio/x-flac': 'audio/flac',
  'audio/wav': 'audio/wav',
  'audio/x-wav': 'audio/wav',
  'audio/wave': 'audio/wav',
  'audio/ogg': 'audio/ogg',
  'audio/opus': 'audio/ogg',
  'audio/webm': 'audio/webm',
}
const IMAGE_MIME = new Set(['image/jpeg', 'image/png', 'image/gif', 'image/webp', 'image/bmp', 'image/apng'])
const AUDIO_CODECS = new Set(['aac', 'mp3', 'opus', 'vorbis', 'flac', 'pcm_s16le', 'pcm_s24le', 'pcm_u8'])
const PASSTHROUGH = new Set(['ac3', 'eac3'])

const baseMime = (mime: string): string => mime.split(';')[0]!.trim().toLowerCase()

export function mediaSupportFor(receiver: Receiver, item: MediaItem, opts: { surroundPassthrough: boolean }): MediaSupport {
  const mime = baseMime(item.mime)
  const audioOnly = isAudioOnly(receiver)
  if (item.kind === 'image') {
    if (audioOnly || !receiver.capabilities.images) return { mode: 'unsupported', reason: 'This device has no screen to show pictures on.' }
    return IMAGE_MIME.has(mime) ? { mode: 'direct', mime } : { mode: 'unsupported', reason: 'This device cannot show this kind of picture.' }
  }
  const audioCodec = item.audioCodec?.toLowerCase()
  const channels = item.audioChannels ?? 2
  const surround = channels > 2
  const audioOk =
    !audioCodec ||
    (AUDIO_CODECS.has(audioCodec) && !(audioCodec === 'aac' && surround)) ||
    (PASSTHROUGH.has(audioCodec) && opts.surroundPassthrough && item.kind === 'video')

  if (item.kind === 'audio') {
    const announced = AUDIO_MIME[mime]
    if (announced && audioOk && !PASSTHROUGH.has(audioCodec ?? '')) return { mode: 'direct', mime: announced }
    return {
      mode: 'convert',
      reason: 'This device cannot play this sound file as it is.',
      target: { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 },
    }
  }
  if (audioOnly) return { mode: 'unsupported', reason: 'This device only plays sound.' }
  const info = modelInfo(receiver)
  const videoCodec = item.videoCodec?.toLowerCase()
  const videoOk =
    !videoCodec ||
    videoCodec === 'h264' ||
    videoCodec === 'vp8' ||
    (videoCodec === 'vp9' && info.vp9) ||
    (videoCodec === 'hevc' && info.hevc) ||
    (videoCodec === 'av1' && info.av1)
  // The live limits are the H.264/VP8 decoder limits; VP9/HEVC/AV1 capable models go higher.
  const tooTall = (videoCodec === 'h264' || videoCodec === 'vp8') && Math.min(item.height ?? 0, item.width ?? 0) > info.limits.maxHeight
  const announced = VIDEO_MIME[mime]
  if (announced && videoOk && audioOk && !tooTall) return { mode: 'direct', mime: announced }
  return {
    mode: 'convert',
    reason: 'This device cannot play the file as it is.',
    target: { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: Math.min(info.limits.maxHeight, 1080) },
  }
}
