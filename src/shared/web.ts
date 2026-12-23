/**
 * Protocol between the built-in HTTP/WebSocket server (main process) and the two web pages it
 * serves to other devices:
 *   - the receiver page  (GET /)        a TV, tablet or computer that shows what we send
 *   - the remote page    (GET /remote)  a phone that controls the app
 *
 * WebSocket endpoint: ws://<host>:<port>/ws   Text frames only, each one JSON-encoded message.
 * The first message from a client must be 'hello'. The server closes sockets that stay silent
 * for 10 s after connecting or that miss three pings.
 *
 * HTTP routes (all on the same port):
 *   GET  /                         receiver page (HTML); also /receiver.js, /receiver.css
 *   GET  /remote                   remote page (HTML); also /remote.js, /remote.css
 *   GET  /favicon.png
 *   GET  /media/<token>/<name>     media file, Range + HEAD supported (token is unguessable)
 *   GET  /live/<streamId>/<name>   endless live stream (fragmented MP4 or WebM)
 *   GET  /hls/<streamId>/...       live HLS: index.m3u8, init.mp4, seg-<n>.m4s
 *   GET  /sub/<token>.vtt          WebVTT subtitles
 *   GET  /api/thumb/<sourceId>?k=  JPEG thumbnail of a capture source (k = remote key or local key)
 *   GET  /api/preview/<sourceId>?k= latest live preview JPEG of a source being captured
 *   GET  /api/info                 { app: 'Farscreen', name: <device name>, version } (for probing)
 */
import type { Command, CommandResult } from './commands.ts'
import type {
  AppState, CaptureSource, MediaQueueState, Notice, PlaybackState, Receiver, Session, Settings, SourceSpec,
} from './model.ts'
import type { RtcSignal } from './engine.ts'

export const WEB_PROTOCOL_VERSION = 1

// ---------------------------------------------------------------------------------------------
// Receiver page
// ---------------------------------------------------------------------------------------------

export interface ReceiverPageCaps {
  webrtc: boolean
  /** Media Source Extensions present. */
  mse: boolean
  /** RTCRtpReceiver.getCapabilities('video') mime types, lower-case, e.g. ['video/h264','video/vp8']. */
  rtcVideoCodecs: string[]
  /** canPlayType() answered 'probably' or 'maybe' for these MIME types. */
  playable: string[]
  screenWidth: number
  screenHeight: number
}

export type ReceiverToServer =
  | {
      t: 'hello'
      role: 'receiver'
      v: number
      /** Random id kept in localStorage so the device keeps its identity across reloads. */
      deviceId: string
      /** Name the person gave this screen on the receiver page, or a guess from the user agent. */
      name: string
      userAgent: string
      caps: ReceiverPageCaps
    }
  /** The person renamed this screen on the receiver page. */
  | { t: 'rename'; name: string }
  | { t: 'rtc.signal'; sessionId: string; signal: RtcSignal }
  /** Connection progress of the page's RTCPeerConnection. */
  | { t: 'rtc.state'; sessionId: string; state: 'connecting' | 'connected' | 'disconnected' | 'failed' }
  /** State of the page's media element while it plays a file URL. */
  | {
      t: 'media.state'
      sessionId: string
      state: PlaybackState
      positionSec: number
      durationSec: number | null
      error?: string
    }
  | { t: 'volume'; level: number; muted: boolean }
  /** The person closed the session from the receiver side. */
  | { t: 'leave'; sessionId: string }
  | { t: 'pong' }

export interface WebSubtitle {
  url: string
  label: string
  language?: string
}

export type ServerToReceiver =
  | { t: 'welcome'; v: number; hostName: string; receiverId: string }
  /** Nothing is being sent: show the waiting screen. */
  | { t: 'idle' }
  /** A live session starts: create an RTCPeerConnection and wait for the offer. */
  | { t: 'rtc.start'; sessionId: string; audio: boolean; video: boolean }
  | { t: 'rtc.signal'; sessionId: string; signal: RtcSignal }
  | { t: 'rtc.stop'; sessionId: string }
  /** Play a file (or image) URL in the page's own player. */
  | {
      t: 'media.load'
      sessionId: string
      url: string
      mime: string
      kind: 'video' | 'audio' | 'image'
      title: string
      startSec: number
      autoplay: boolean
      subtitles: WebSubtitle[]
      activeSubtitle: number | null
    }
  | { t: 'media.play'; sessionId: string }
  | { t: 'media.pause'; sessionId: string }
  | { t: 'media.seek'; sessionId: string; positionSec: number }
  | { t: 'media.subtitle'; sessionId: string; index: number | null }
  | { t: 'media.stop'; sessionId: string }
  /** Live sessions: sender paused/resumed. */
  | { t: 'paused'; sessionId: string; paused: boolean }
  | { t: 'volume'; level: number; muted: boolean }
  | { t: 'ping' }
  /** The server is going away or the session was refused. */
  | { t: 'bye'; reason: string }

// ---------------------------------------------------------------------------------------------
// Remote page
// ---------------------------------------------------------------------------------------------

/** The part of the app state a paired phone may see. File paths are reduced to names. */
export interface RemoteState {
  hostName: string
  /** System of the computer, for the names of its keys. Absent: Windows, as older versions send it. */
  platform?: AppState['platform']
  selectedSource: SourceSpec | null
  sources: CaptureSource[]
  receivers: Receiver[]
  sessions: Session[]
  queue: MediaQueueState
  notices: Notice[]
  settings: Pick<Settings, 'remoteInputEnabled' | 'sendAudio' | 'quality'>
}

export type RemoteToServer =
  /**
   * Pair with either the key from the QR code / URL (`key`) or the six-digit code typed by hand
   * (`code`). On success the server returns a `key` to store for the next visit.
   */
  | { t: 'hello'; role: 'remote'; v: number; key?: string; code?: string; name: string }
  | { t: 'command'; id: number; command: Command }
  /** Ask for live previews of these sources (empty list stops them). */
  | { t: 'previews'; sourceIds: string[] }
  | { t: 'pong' }

export type ServerToRemote =
  | { t: 'welcome'; v: number; key: string; state: RemoteState }
  /** Wrong key or code, or remotes are disabled. */
  | { t: 'denied'; reason: string }
  | { t: 'state'; state: RemoteState }
  | { t: 'result'; id: number; result: CommandResult }
  /** A new preview JPEG is available at /api/preview/<sourceId>?k=<key>&v=<version>. */
  | { t: 'preview'; sourceId: string; version: number }
  | { t: 'ping' }
  | { t: 'bye'; reason: string }

export type ClientToServer = ReceiverToServer | RemoteToServer
export type ServerToClient = ServerToReceiver | ServerToRemote
