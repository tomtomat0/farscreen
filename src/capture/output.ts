import type { AudioParams, EngineEvent, VideoParams } from '../shared/engine.ts'

type StatsEvent = Extract<EngineEvent, { ev: 'stats' }>
export type Stats = Omit<StatsEvent, 'ev' | 'pipelineId'>

export interface OutputInfo {
  mimeType?: string
  width?: number
  height?: number
}

/** The consumer-specific end of a pipeline. */
export interface Output {
  /** Resolves once data flows (webrtc: once the offer is out). */
  start(): Promise<void>
  /** Parameters or input changed; the tracks stay the same objects. */
  reconfigure(video: VideoParams | null, audio: AudioParams | null): void
  info(): OutputInfo
  stats(): Promise<Stats | null>
  /** Idempotent. */
  close(): void
}
