/** Pure decisions: what to ask the engine for, given a source, a receiver and the settings. */
import type { AudioParams, EngineCapabilities, EngineInput, VideoParams } from '../../shared/engine.ts'
import { FarscreenError, resolveQuality } from '../../shared/model.ts'
import type { Receiver, Settings, SourceSpec } from '../../shared/model.ts'
import type { LiveFormat, LiveLimits, ReceiverDriver } from '../core/types.ts'

export interface LivePlan {
  input: EngineInput
  video: VideoParams | null
  audio: AudioParams | null
  format: LiveFormat
  /** Equal keys = the same encoded output would be produced. */
  key: string
}

export const NO_LIMITS: LiveLimits = { maxWidth: 3840, maxHeight: 2160, maxFps: 60, maxVideoKbps: 40000 }

/** Settings that influence running live sessions. */
export const LIVE_SETTINGS: ReadonlyArray<keyof Settings> = [
  'quality', 'frameRate', 'maxHeight', 'sendAudio', 'muteLocalAudio', 'underscanPercent', 'preferMotion',
]

export function videoParams(settings: Settings, limits: LiveLimits): VideoParams {
  const q = resolveQuality(settings)
  const maxHeight = Math.min(q.maxHeight, limits.maxHeight)
  return {
    maxHeight,
    maxWidth: Math.min(limits.maxWidth, Math.ceil((maxHeight * 16) / 9 / 2) * 2),
    maxFps: Math.min(q.fps, limits.maxFps),
    bitrateKbps: Math.min(q.videoKbps, limits.maxVideoKbps),
    hint: settings.preferMotion ? 'motion' : 'detail',
    underscanPercent: Math.min(10, Math.max(0, settings.underscanPercent)),
  }
}

export type PlanSource = Exclude<SourceSpec, { kind: 'media' }> | { kind: 'player'; url: string; hasVideo: boolean }

export interface PlanArgs {
  source: PlanSource
  receiver: Receiver
  driver: ReceiverDriver
  settings: Settings
  capabilities: EngineCapabilities
  pickFormat: (formats: LiveFormat[], capabilities: EngineCapabilities) => LiveFormat | null
}

/** Throws FarscreenError('unsupported') with a sentence for the user when nothing fits. */
export function planLive(args: PlanArgs): LivePlan {
  const { source, receiver, driver, settings, capabilities } = args
  const isPlayer = source.kind === 'player'
  const desktop = source.kind === 'display' || source.kind === 'window'
  const { liveVideo, liveAudio } = receiver.capabilities

  const video = (desktop || (isPlayer && source.hasVideo)) && liveVideo
  // Computer audio needs a working loopback capture; a file brings its own sound.
  const audioAvailable = isPlayer || capabilities.systemAudio
  // A speaker can only play the sound of a screen, so "send audio" off makes no sense there.
  const audio = liveAudio && audioAvailable && (!desktop || settings.sendAudio || !video)
  if (!video && !audio) {
    const why = liveAudio && !audioAvailable
      ? 'The sound of this computer cannot be captured.'
      : source.kind === 'audio'
        ? `${receiver.name} cannot play the sound of this computer.`
        : `${receiver.name} cannot show a live screen.`
    throw new FarscreenError('unsupported', receiver.note && !liveAudio ? `${why} ${receiver.note}` : why)
  }

  const wants = [{ video, audio }]
  // Better a silent picture than none.
  if (video && audio) wants.push({ video: true, audio: false })
  let format: LiveFormat | null = null
  for (const want of wants) {
    format = args.pickFormat(driver.liveFormats(receiver, want), capabilities)
    if (!format) continue
    const carriesVideo = format.transport === 'webrtc' ? want.video : format.transport !== 'pcm' && format.videoCodec !== null
    const carriesAudio = format.transport === 'webrtc' ? want.audio : format.transport === 'pcm' || format.audioCodec !== null
    const q = resolveQuality(settings)
    const limits = driver.liveLimits?.(receiver) ?? NO_LIMITS
    const params = {
      video: carriesVideo ? videoParams(settings, limits) : null,
      audio: carriesAudio ? { bitrateKbps: q.audioKbps, muteLocal: !isPlayer && settings.muteLocalAudio } : null,
    }
    let input: EngineInput
    if (isPlayer) input = { kind: 'player', url: source.url, hasVideo: source.hasVideo }
    else if (carriesVideo && desktop) input = { kind: 'desktop', sourceId: source.sourceId, audio: carriesAudio }
    else input = { kind: 'audio' }
    return { input, ...params, format, key: JSON.stringify([format, input, params.video, params.audio]) }
  }
  throw new FarscreenError('unsupported', `${receiver.name} does not support any live format this computer can produce.`)
}

/** Whether a running consumer can switch from one plan to the other without being set up again. */
export function sameShape(a: LivePlan, b: LivePlan): boolean {
  return (
    JSON.stringify(a.format) === JSON.stringify(b.format) && !a.video === !b.video && !a.audio === !b.audio
  )
}
