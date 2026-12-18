/** MediaRecorder format table. Pure: the support probe is injected. */
import type { RecorderAudioCodec, RecorderContainer, RecorderFormat, RecorderVideoCodec } from '../shared/engine.ts'

const VIDEO: Record<RecorderVideoCodec, string[]> = {
  // High profile first; Constrained Baseline for systems whose encoder offers nothing better.
  h264: ['avc1.640028', 'avc1.4D0028', 'avc1.42E01F'],
  vp8: ['vp8'],
  vp9: ['vp9', 'vp09.00.40.08'],
  av1: ['av01.0.08M.08', 'av1'],
}

const AUDIO: Record<RecorderAudioCodec, string[]> = {
  aac: ['mp4a.40.2'],
  opus: ['opus'],
}

/** Most widely playable first. */
const COMBINATIONS: Array<[RecorderContainer, RecorderVideoCodec | null, RecorderAudioCodec | null]> = [
  ['mp4', 'h264', 'aac'],
  ['mp4', 'h264', null],
  ['mp4', null, 'aac'],
  ['webm', 'vp8', 'opus'],
  ['webm', 'vp8', null],
  ['webm', 'vp9', 'opus'],
  ['webm', 'vp9', null],
  ['webm', null, 'opus'],
  ['mp4', 'h264', 'opus'],
  ['mp4', 'vp9', 'aac'],
  ['mp4', 'vp9', 'opus'],
  ['mp4', 'vp9', null],
  ['mp4', 'av1', 'aac'],
  ['mp4', 'av1', 'opus'],
  ['mp4', 'av1', null],
  ['mp4', null, 'opus'],
  ['webm', 'av1', 'opus'],
  ['webm', 'av1', null],
  // Chromium really writes Matroska for these (mimeType video/x-matroska).
  ['webm', 'h264', 'opus'],
  ['webm', 'h264', null],
]

/** Spellings to try for one combination, best first. */
export function mimeCandidates(
  container: RecorderContainer,
  video: RecorderVideoCodec | null,
  audio: RecorderAudioCodec | null,
): string[] {
  const type = `${video ? 'video' : 'audio'}/${container}`
  const videos = video ? VIDEO[video] : [null]
  const audios = audio ? AUDIO[audio] : [null]
  const out: string[] = []
  for (const v of videos) {
    for (const a of audios) {
      const codecs = [v, a].filter(c => c !== null).join(',')
      out.push(codecs ? `${type};codecs=${codecs}` : type)
    }
  }
  return out
}

export function pickMime(
  container: RecorderContainer,
  video: RecorderVideoCodec | null,
  audio: RecorderAudioCodec | null,
  isSupported: (mime: string) => boolean,
): string | null {
  if (!video && !audio) return null
  return mimeCandidates(container, video, audio).find(isSupported) ?? null
}

export function listFormats(isSupported: (mime: string) => boolean): RecorderFormat[] {
  const out: RecorderFormat[] = []
  for (const [container, videoCodec, audioCodec] of COMBINATIONS) {
    const mimeType = pickMime(container, videoCodec, audioCodec, isSupported)
    if (mimeType) out.push({ container, videoCodec, audioCodec, mimeType })
  }
  return out
}

/** The Windows AAC encoder only accepts these rates. */
const AAC_KBPS = [96, 128, 160, 192]

export function audioBitsPerSecond(codec: RecorderAudioCodec, kbps: number): number {
  if (codec !== 'aac') return Math.round(Math.min(510, Math.max(32, kbps)) * 1000)
  return AAC_KBPS.reduce((best, k) => (Math.abs(k - kbps) < Math.abs(best - kbps) ? k : best)) * 1000
}
