/**
 * Protocol between the main process and the capture engine (a hidden renderer window that owns
 * every MediaStream, encoder and WebRTC peer). Main is the client, the engine is the worker.
 *
 * Transport: Electron IPC. Channel names are in ENGINE_CHANNELS. Control messages are plain
 * JSON objects; binary payloads (encoded chunks, PCM) travel as Uint8Array arguments.
 *
 * Concepts
 *  - A *pipeline* turns one input (a display, a window, computer audio, or a media file played
 *    inside the engine) into one encoded output for exactly one consumer. Pipelines with the
 *    same input share a single underlying capture.
 *  - Output kinds:
 *      'webrtc'   RTCPeerConnection to one browser receiver; signaling is relayed by main.
 *      'recorder' MediaRecorder; byte chunks of a fragmented MP4 or WebM stream go to main,
 *                 which serves them over HTTP (endless response or HLS).
 *      'pcm'      raw signed 16-bit little-endian interleaved stereo audio blocks go to main
 *                 (AirPlay audio).
 */

export const ENGINE_CHANNELS = {
  /** engine -> main (send): EngineEvent */
  event: 'engine:event',
  /** engine -> main (send): (pipelineId: string, chunk: RecorderChunkMeta, data: Uint8Array) */
  chunk: 'engine:chunk',
  /** engine -> main (send): (pipelineId: string, meta: PcmBlockMeta, data: Uint8Array) */
  pcm: 'engine:pcm',
  /** engine -> main (send): (pipelineId: string, meta: EncodedChunkMeta, data: Uint8Array) */
  encoded: 'engine:encoded',
  /** main -> engine (send): EngineRequest */
  request: 'engine:request',
  /** engine -> main (invoke): (next: CaptureTarget) => void. Names the source of the getDisplayMedia call that follows. */
  prepareCapture: 'engine:prepare-capture',
} as const

/**
 * What the engine's next getDisplayMedia call must be answered with. The engine serialises
 * prepareCapture + getDisplayMedia pairs, so main only ever has one target outstanding.
 */
export interface CaptureTarget {
  /** desktopCapturer id, or null for computer audio only. */
  sourceId: string | null
  audio: 'none' | 'loopback' | 'loopback-muted'
}

// ---- inputs ---------------------------------------------------------------------------------

export type EngineInput =
  /** Display or window capture. `audio` adds computer audio (loopback) to the stream. */
  | { kind: 'desktop'; sourceId: string; audio: boolean }
  /** Computer audio only. */
  | { kind: 'audio' }
  /**
   * A media file played by a hidden <video> element inside the engine and re-captured. Used when
   * a receiver cannot play the file itself (AirPlay audio, formats that need converting).
   * `url` is an http://127.0.0.1 URL served by main.
   */
  | { kind: 'player'; url: string; hasVideo: boolean }

export interface VideoParams {
  /** Upper bounds; the engine never upscales. */
  maxWidth: number
  maxHeight: number
  maxFps: number
  bitrateKbps: number
  /** 'detail' favours sharp text, 'motion' favours smoothness. */
  hint: 'detail' | 'motion'
  /** 0-10: shrink the picture and pad with black for TVs that crop edges. */
  underscanPercent: number
}

export interface AudioParams {
  bitrateKbps: number
  /** Silence local speakers while capturing (where the platform supports it). */
  muteLocal: boolean
}

// ---- outputs --------------------------------------------------------------------------------

export type RecorderContainer = 'mp4' | 'webm'
export type RecorderVideoCodec = 'h264' | 'vp8' | 'vp9' | 'av1'
export type RecorderAudioCodec = 'aac' | 'opus'

export type EngineOutput =
  | { kind: 'webrtc' }
  | {
      kind: 'recorder'
      container: RecorderContainer
      /** Null for audio-only streams. */
      videoCodec: RecorderVideoCodec | null
      /** Null for silent streams. */
      audioCodec: RecorderAudioCodec | null
      /** How often chunks are flushed. */
      timesliceMs: number
      /** Target distance between key frames. */
      keyFrameIntervalMs: number
    }
  | {
      kind: 'pcm'
      sampleRate: 44100 | 48000
      /** Samples per channel in every block sent to main (AirPlay audio uses 352). */
      blockFrames: number
    }
  /**
   * Low-latency encoded video (WebCodecs, realtime mode) for AirPlay screen mirroring. The
   * picture has a fixed size (within VideoParams) and a constant frame rate, also when the screen
   * is still. Chunks go to main on ENGINE_CHANNELS.encoded: first the codec configuration (avcC),
   * then length-prefixed (AVCC) access units. Audio is not carried.
   */
  | { kind: 'encoded'; videoCodec: 'h264'; keyFrameIntervalMs: number }

export interface PipelineSpec {
  id: string
  input: EngineInput
  /** Null = no video (audio-only). */
  video: VideoParams | null
  /** Null = no audio. */
  audio: AudioParams | null
  output: EngineOutput
}

// ---- capabilities ----------------------------------------------------------------------------

export interface RecorderFormat {
  container: RecorderContainer
  videoCodec: RecorderVideoCodec | null
  audioCodec: RecorderAudioCodec | null
  /** The exact MediaRecorder mimeType that will be used. */
  mimeType: string
}

export interface EngineCapabilities {
  /** Every recorder combination MediaRecorder.isTypeSupported() accepted, most compatible first. */
  recorderFormats: RecorderFormat[]
  /** Computer-audio capture is available. */
  systemAudio: boolean
  /** WebRTC video codecs the sender offers, e.g. ['H264','VP8','VP9','AV1']. */
  rtcVideoCodecs: string[]
  /** Codecs the 'encoded' output can produce (WebCodecs); absent or empty when it cannot. */
  encodedVideoCodecs?: Array<'h264'>
}

// ---- WebRTC signaling (relayed verbatim between engine and receiver page) ----------------------

export type RtcSignal =
  | { type: 'offer'; sdp: string }
  | { type: 'answer'; sdp: string }
  | { type: 'candidate'; candidate: string; sdpMid: string | null; sdpMLineIndex: number | null }
  | { type: 'end-of-candidates' }

// ---- media player input ----------------------------------------------------------------------

export type PlayerAction =
  | { action: 'play' }
  | { action: 'pause' }
  | { action: 'seek'; positionSec: number }

export interface PlayerState {
  state: 'loading' | 'playing' | 'paused' | 'buffering' | 'ended' | 'error'
  positionSec: number
  durationSec: number | null
  error?: string
}

// ---- main -> engine ----------------------------------------------------------------------------

export type EngineRequest =
  /** Start a pipeline. The engine answers with a 'pipeline' event (state 'running' or 'error'). */
  | { op: 'start'; spec: PipelineSpec }
  | { op: 'stop'; pipelineId: string }
  /**
   * Change parameters or the input of a running pipeline without tearing down the consumer.
   * WebRTC: replaces tracks / encoder parameters. Recorder: restarts the recorder (a fresh init
   * chunk follows). PCM: switches the audio input.
   */
  | { op: 'update'; pipelineId: string; input?: EngineInput; video?: VideoParams | null; audio?: AudioParams | null }
  /** Pause/resume delivery: video freezes on the last frame, audio is silenced. */
  | { op: 'setPaused'; pipelineId: string; paused: boolean }
  /**
   * Recorder pipelines: restart the recorder so the next chunk is a fresh init segment followed
   * by a key frame. Main calls this whenever a new HTTP client attaches to the stream.
   */
  | { op: 'restartRecorder'; pipelineId: string }
  /** Encoded pipelines: make the next frame a key frame, preceded by the codec configuration. */
  | { op: 'keyFrame'; pipelineId: string }
  /** WebRTC pipelines: signaling from the receiver page. */
  | { op: 'rtcSignal'; pipelineId: string; signal: RtcSignal }
  /** Player inputs: transport control of the hidden media element feeding `pipelineId`. */
  | { op: 'player'; pipelineId: string; action: PlayerAction }
  /** Ask for the capabilities again (also sent spontaneously when the engine loads). */
  | { op: 'capabilities' }
  /**
   * Live previews for the phone remote: while the list is non-empty the engine posts a small
   * JPEG of each listed desktop source that is currently being captured.
   */
  | { op: 'previews'; sourceIds: string[]; intervalMs: number; maxWidth: number }

// ---- engine -> main ----------------------------------------------------------------------------

export type PipelineState = 'starting' | 'running' | 'paused' | 'ended' | 'error'

export type EngineEvent =
  | { ev: 'ready'; capabilities: EngineCapabilities }
  | {
      ev: 'pipeline'
      pipelineId: string
      state: PipelineState
      /** For 'error' (start failed or capture died) and 'ended' (source closed, e.g. window gone). */
      error?: string
      /** For recorder pipelines once running: the exact mimeType with codecs string. */
      mimeType?: string
      width?: number
      height?: number
    }
  | { ev: 'rtcSignal'; pipelineId: string; signal: RtcSignal }
  | { ev: 'rtcState'; pipelineId: string; state: 'new' | 'connecting' | 'connected' | 'disconnected' | 'failed' | 'closed' }
  | { ev: 'stats'; pipelineId: string; width?: number; height?: number; fps?: number; bitrateKbps?: number; rttMs?: number }
  | { ev: 'player'; pipelineId: string; state: PlayerState }
  | { ev: 'preview'; sourceId: string; jpegBase64: string; width: number; height: number }
  | { ev: 'log'; level: 'debug' | 'info' | 'warn' | 'error'; message: string }

export interface RecorderChunkMeta {
  /** Increments from 0 after every (re)start of the recorder. */
  seq: number
  /** Increments each time the recorder is restarted; chunks of older generations must be dropped. */
  generation: number
  /** True for the first chunk after a (re)start: it begins with the container's init segment. */
  init: boolean
  /** Milliseconds since the recorder (re)started when this chunk was flushed. */
  timecodeMs: number
}

export interface EncodedChunkMeta {
  /** 'config': `data` is the decoder configuration (an AVCDecoderConfigurationRecord). */
  kind: 'config' | 'video'
  /** Key frame (always true for 'config'). */
  key: boolean
  /** Capture time of the picture, Unix epoch milliseconds with sub-millisecond precision. */
  captureMs: number
  /** Time the encoder handed the chunk out, same clock as captureMs. */
  encodedMs: number
  width: number
  height: number
}

export interface PcmBlockMeta {
  /** Index of the first sample frame of this message since the pipeline started. */
  frameIndex: number
  /**
   * Sample frames (per channel) in this message. The engine may batch several consecutive blocks
   * into one message, so this is a multiple of the pipeline's `blockFrames`.
   */
  frames: number
  /** True when every sample in the message is digital silence (lets the sender idle). */
  silent: boolean
}
