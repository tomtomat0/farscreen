/**
 * Which files a browser can play. The receiver page runs canPlayType() over PROBES and reports
 * the accepted ones (ReceiverPageCaps.playable); the driver compares files against that list.
 * Shared with the page, so no Node imports.
 */
import type { MediaItem } from '../../../shared/model.ts'
import type { ReceiverPageCaps } from '../../../shared/web.ts'
import type { MediaSupport } from '../../core/types.ts'

/** Names as ffprobe reports them -> the type that tells whether a browser decodes them. */
const VIDEO_CODECS: Record<string, string> = {
  h264: 'video/mp4; codecs="avc1.640028"',
  hevc: 'video/mp4; codecs="hvc1.1.6.L120.90"',
  av1: 'video/mp4; codecs="av01.0.08M.08"',
  vp9: 'video/webm; codecs="vp9"',
  vp8: 'video/webm; codecs="vp8"',
}
const AUDIO_CODECS: Record<string, string> = {
  aac: 'audio/mp4; codecs="mp4a.40.2"',
  mp3: 'audio/mpeg',
  ac3: 'audio/mp4; codecs="ac-3"',
  eac3: 'audio/mp4; codecs="ec-3"',
  opus: 'audio/webm; codecs="opus"',
  vorbis: 'audio/webm; codecs="vorbis"',
  flac: 'audio/flac',
}
const CONTAINERS = [
  'video/mp4', 'video/webm', 'video/ogg', 'video/mp2t', 'video/x-matroska', 'audio/mp4', 'audio/webm', 'audio/ogg', 'audio/aac', 'audio/wav',
]

export const PROBES: string[] = [...new Set([...CONTAINERS, ...Object.values(VIDEO_CODECS), ...Object.values(AUDIO_CODECS)])]

const ALIASES: Record<string, string> = {
  'video/x-m4v': 'video/mp4',
  'video/m4v': 'video/mp4',
  'video/mpeg2-ts': 'video/mp2t',
  'video/vnd.dlna.mpeg-tts': 'video/mp2t',
  'video/matroska': 'video/x-matroska',
  'audio/x-m4a': 'audio/mp4',
  'audio/m4a': 'audio/mp4',
  'audio/mp3': 'audio/mpeg',
  'audio/x-wav': 'audio/wav',
  'audio/wave': 'audio/wav',
  'audio/vnd.wave': 'audio/wav',
  'audio/x-flac': 'audio/flac',
  'audio/opus': 'audio/ogg',
  'audio/x-aac': 'audio/aac',
  'application/ogg': 'audio/ogg',
}

const IMAGES = new Set(['image/jpeg', 'image/png', 'image/gif', 'image/webp', 'image/bmp', 'image/svg+xml', 'image/avif', 'image/x-icon'])

const bare = (mime: string): string => mime.split(';')[0]!.trim().toLowerCase()

export function browserMediaSupport(name: string, caps: Pick<ReceiverPageCaps, 'playable'>, item: MediaItem): MediaSupport {
  const mime = ALIASES[bare(item.mime)] ?? bare(item.mime)
  if (item.kind === 'image') {
    return IMAGES.has(mime)
      ? { mode: 'direct', mime }
      : { mode: 'unsupported', reason: `${name} cannot show pictures of this type.` }
  }
  const playable = new Set(caps.playable)
  const isVideo = item.kind === 'video'
  const video = isVideo ? item.videoCodec?.toLowerCase() : undefined
  const audio = item.audioCodec?.toLowerCase()
  const pcm = !!audio && audio.startsWith('pcm_')

  const videoOk = video === undefined || (video in VIDEO_CODECS && playable.has(VIDEO_CODECS[video]!))
  const audioOk = audio === undefined || (pcm ? mime === 'audio/wav' : audio in AUDIO_CODECS && playable.has(AUDIO_CODECS[audio]!))
  // QuickTime files with ordinary codecs play everywhere once they are labelled MP4.
  const container = mime === 'video/quicktime' && video !== undefined ? 'video/mp4' : mime
  if (videoOk && audioOk && playable.has(container)) return { mode: 'direct', mime: container }

  const reason = `${name} cannot play this ${isVideo ? 'video' : 'audio'} format.`
  const aac = playable.has(AUDIO_CODECS.aac!)
  if (isVideo) {
    if (!aac || !playable.has(VIDEO_CODECS.h264!) || !playable.has('video/mp4')) return { mode: 'unsupported', reason }
    return {
      mode: 'convert',
      reason,
      target: { container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 },
    }
  }
  if (playable.has('audio/mpeg')) {
    return { mode: 'convert', reason, target: { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 } }
  }
  if (aac) {
    return { mode: 'convert', reason, target: { container: 'mp4', videoCodec: null, audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 0 } }
  }
  return { mode: 'unsupported', reason }
}
