/**
 * Domain model shared by every process of Farscreen (main, capture engine, UI windows and the
 * web pages served to other devices). Types only plus a few tiny pure helpers: this file must
 * stay free of Node, Electron and DOM imports.
 */

export const APP_NAME = 'Farscreen'

// ---------------------------------------------------------------------------------------------
// Receivers (destinations)
// ---------------------------------------------------------------------------------------------

/**
 * How we talk to a receiver.
 *  - browser: any device that opened our receiver page (WebRTC, real time)
 *  - cast:    Google Cast device (Chromecast, Google/Android TV, Nest speakers and displays, groups)
 *  - dlna:    UPnP/DLNA media renderer (most smart TVs, AV receivers, software players)
 *  - airplay: AirPlay device. Video-capable ones play URLs (files and a live stream of the screen),
 *             audio endpoints (RAOP) take live audio. One physical device = one Receiver.
 */
export type ReceiverFamily = 'browser' | 'cast' | 'dlna' | 'airplay'

/** Used only to pick an icon and wording. */
export type ReceiverKind = 'tv' | 'speaker' | 'group' | 'computer' | 'phone' | 'browser' | 'unknown'

/** Expected delay between the computer and the receiver for live mirroring. */
export type LatencyClass = 'realtime' | 'seconds'

export interface ReceiverCapabilities {
  /** Can show a live screen/window. */
  liveVideo: boolean
  /** Can play live computer audio. */
  liveAudio: boolean
  /** Can play video files. */
  mediaVideo: boolean
  /** Can play audio files. */
  mediaAudio: boolean
  /** Can show still images. */
  images: boolean
  /** Volume can be set remotely. */
  volume: boolean
  liveLatency: LatencyClass
  /** Shows subtitles of media files it plays (absent: unknown, treated as no). */
  subtitles?: boolean
}

/**
 * What a receiver needs before we may use it.
 *  - none:        ready
 *  - password:    the user must type the receiver's password
 *  - pin:         the receiver shows a code on screen that the user must type once (pairing)
 *  - unsupported: the receiver only accepts authentication schemes Farscreen does not implement
 */
export type ReceiverAuth = 'none' | 'password' | 'pin' | 'unsupported'

/** bluetooth: heard only over Bluetooth LE (an Apple TV that announces its address there). */
export type DiscoverySource = 'mdns' | 'ssdp' | 'manual' | 'web' | 'bluetooth'

export interface Receiver {
  /** Stable id: `${family}:${device unique id}`. */
  id: string
  family: ReceiverFamily
  name: string
  kind: ReceiverKind
  model?: string
  manufacturer?: string
  /** IPv4 (preferred) or IPv6 literal, never a hostname. Empty for browser receivers. */
  host: string
  /** Main control port (cast: 8009 or group port, dlna: description port, airplay: 7000, audio-only airplay: RAOP port). */
  port: number
  capabilities: ReceiverCapabilities
  auth: ReceiverAuth
  /** Shown when auth === 'unsupported' or when a capability is limited; plain sentence. */
  note?: string
  /** True once pairing credentials or a password are stored for this receiver. */
  paired: boolean
  source: DiscoverySource
  /** False once the receiver stopped answering / its advertisement expired. Kept while a session uses it. */
  online: boolean
  lastSeen: number
  /** Added by address by the user; kept across restarts. */
  pinned?: boolean
  /** Protocol-specific facts the drivers need (see each driver). Never shown raw to users. */
  meta: Record<string, string>
}

// ---------------------------------------------------------------------------------------------
// Sources (what is sent)
// ---------------------------------------------------------------------------------------------

export type SourceSpec =
  /**
   * A whole display. `sourceId` is the desktopCapturer id (`screen:<n>:<m>`), which is positional:
   * `displayId` (CaptureSource.displayId, when known) tells which monitor it meant when chosen.
   */
  | { kind: 'display'; sourceId: string; displayId?: string }
  /** A single application window. `sourceId` is the desktopCapturer id (`window:<hwnd>:<n>`). */
  | { kind: 'window'; sourceId: string }
  /** Computer audio only. */
  | { kind: 'audio' }
  /** The media queue (files). */
  | { kind: 'media' }

export interface CaptureSource {
  kind: 'display' | 'window'
  /** desktopCapturer source id. */
  sourceId: string
  name: string
  /** Electron display id for displays (matches screen.getAllDisplays()). */
  displayId?: string
  width?: number
  height?: number
  primary?: boolean
  /** A display provided by a virtual display driver (usable as an extended desktop). */
  virtual?: boolean
  /** Bumped every time a new thumbnail is available at `/api/thumb/<sourceId>`. */
  thumbVersion: number
}

/**
 * What Linux lists on Wayland instead of screens and windows: the desktop's own dialog picks, so
 * these have no picture, no size and no name of what they show.
 *  - screen:portal:         what was chosen in the dialog last time, else the dialog
 *  - screen:portal-new:     always the dialog; listed once something was chosen before
 *  - screen:portal-virtual: a screen that exists only on the receiver
 */
export type PortalSource = 'chosen' | 'new' | 'virtual'

export function portalSource(source: SourceSpec | CaptureSource | null | undefined): PortalSource | null {
  if (!source || source.kind !== 'display') return null
  switch (source.sourceId) {
    case 'screen:portal':
      return 'chosen'
    case 'screen:portal-new':
      return 'new'
    case 'screen:portal-virtual':
      return 'virtual'
    default:
      return null
  }
}

export function sameSource(a: SourceSpec | null | undefined, b: SourceSpec | null | undefined): boolean {
  if (!a || !b) return a === b
  if (a.kind !== b.kind) return false
  if ((a.kind === 'display' || a.kind === 'window') && (b.kind === 'display' || b.kind === 'window')) {
    return a.sourceId === b.sourceId
  }
  return true
}

// ---------------------------------------------------------------------------------------------
// Media files and the queue
// ---------------------------------------------------------------------------------------------

export type MediaKind = 'video' | 'audio' | 'image'

export interface SubtitleTrack {
  id: string
  label: string
  language?: string
  /** 'sidecar' = separate .srt/.vtt file next to the media, 'embedded' = inside the container (needs ffmpeg). */
  origin: 'sidecar' | 'embedded'
}

export interface AudioTrackInfo {
  index: number
  codec: string
  channels: number
  language?: string
  title?: string
}

export interface MediaItem {
  id: string
  /** Absolute path on this computer. */
  path: string
  /** File name without directory. */
  name: string
  title: string
  kind: MediaKind
  sizeBytes: number
  /** MIME type of the file as stored. */
  mime: string
  durationSec?: number
  width?: number
  height?: number
  videoCodec?: string
  audioCodec?: string
  audioChannels?: number
  audioTracks?: AudioTrackInfo[]
  subtitles: SubtitleTrack[]
  /** Set when the file could not be read or probed. */
  error?: string
}

export type RepeatMode = 'off' | 'all' | 'one'

export interface MediaQueueState {
  items: MediaItem[]
  /** Item that is loaded (playing or paused), if any. */
  currentId: string | null
  repeat: RepeatMode
  shuffle: boolean
  /** Selected subtitle track of the current item, or null for none. */
  subtitleId: string | null
  /** Shared transport state, aggregated over all receivers that play the queue. */
  playback: PlaybackStatus
}

export type PlaybackState = 'idle' | 'loading' | 'playing' | 'paused' | 'buffering' | 'ended' | 'error'

export interface PlaybackStatus {
  state: PlaybackState
  positionSec: number
  durationSec: number | null
  /** Wall-clock ms (Date.now()) when positionSec was sampled; lets UIs extrapolate while playing. */
  at: number
  error?: string
}

export const IDLE_PLAYBACK: PlaybackStatus = { state: 'idle', positionSec: 0, durationSec: null, at: 0 }

// ---------------------------------------------------------------------------------------------
// Sessions (one per connected receiver)
// ---------------------------------------------------------------------------------------------

export type SessionState = 'connecting' | 'active' | 'paused' | 'reconnecting' | 'error'

/**
 * How content reaches the receiver.
 *  - webrtc:    peer-to-peer real-time stream to a browser receiver
 *  - live-http: endless HTTP response (fragmented MP4 / WebM / MPEG-TS) pulled by the receiver
 *  - hls:       live HLS playlist pulled by the receiver
 *  - pcm:       real-time audio packets pushed to an AirPlay audio endpoint
 *  - media-url: the receiver plays a file URL served by us
 */
export type TransportKind = 'webrtc' | 'live-http' | 'hls' | 'pcm' | 'media-url' | 'airplay-mirror'

export interface SessionStats {
  width?: number
  height?: number
  fps?: number
  bitrateKbps?: number
  /** Round-trip time for WebRTC sessions. */
  rttMs?: number
}

export interface Session {
  id: string
  receiverId: string
  source: SourceSpec
  state: SessionState
  transport: TransportKind | null
  latency: LatencyClass | null
  startedAt: number
  /** Human-readable problem when state === 'error' or 'reconnecting'. */
  error?: string
  /** Machine-readable reason, e.g. 'auth-required', see FarscreenErrorCode. */
  errorCode?: string
  stats?: SessionStats
  /** 0..1, null when the receiver has no remote volume. */
  volume: number | null
  muted: boolean
  /** Live sessions: whether the computer's sound goes along with the picture. */
  withSound?: boolean
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

export type QualityPreset = 'auto' | 'data-saver' | 'balanced' | 'sharp' | 'max'

export interface Settings {
  /** Name other devices see for this computer. */
  deviceName: string
  quality: QualityPreset
  /** Target frames per second for live mirroring. */
  frameRate: 15 | 30 | 60
  /** Longest edge cap in pixels for live video, 0 = follow the preset. */
  maxHeight: 0 | 720 | 1080 | 1440 | 2160
  /** Send computer audio along with a mirrored screen or window. */
  sendAudio: boolean
  /** Silence the computer's own speakers while audio is being sent. */
  muteLocalAudio: boolean
  /** Shrink the picture slightly for TVs that crop the edges (percent, 0-10). */
  underscanPercent: number
  /** Prefer the smoothest motion (video, games) over the sharpest text. */
  preferMotion: boolean
  /** Use ffmpeg (when installed) to convert files a receiver cannot play. */
  convertUnsupportedMedia: boolean
  /** Keep 5.1 surround tracks untouched when a receiver can take them. */
  surroundPassthrough: boolean
  launchAtLogin: boolean
  /** Look for new versions on GitHub and download them in the background. */
  autoUpdate: boolean
  /** Stay available from the tray when the panel is closed. */
  showNotifications: boolean
  keepAwake: boolean
  /** Phone remote: allow web remote pages to connect at all. */
  remoteEnabled: boolean
  /** Phone remote: allow moving the pointer and typing on this computer. */
  remoteInputEnabled: boolean
  /** Fixed HTTP port for the receiver/remote pages (0 = automatic, starting at 4747). */
  serverPort: number
  /** Discover and use each device family. */
  enableCast: boolean
  enableDlna: boolean
  enableAirplay: boolean
  /** UI theme. */
  theme: 'system' | 'light' | 'dark'
  /** Global shortcut that opens the panel, Electron accelerator syntax, '' = none. */
  panelShortcut: string
  /** Global shortcut that stops all sending. */
  stopShortcut: string
}

export const DEFAULT_SETTINGS: Settings = {
  deviceName: '',
  quality: 'auto',
  frameRate: 30,
  maxHeight: 0,
  sendAudio: true,
  muteLocalAudio: false,
  underscanPercent: 0,
  preferMotion: false,
  convertUnsupportedMedia: true,
  surroundPassthrough: true,
  launchAtLogin: false,
  // Off until the user turns it on; running a newer installer still updates an installed copy.
  autoUpdate: false,
  showNotifications: true,
  keepAwake: true,
  remoteEnabled: true,
  remoteInputEnabled: false,
  serverPort: 0,
  enableCast: true,
  enableDlna: true,
  enableAirplay: true,
  theme: 'system',
  panelShortcut: 'CommandOrControl+Shift+F',
  stopShortcut: '',
}

/** Concrete encoder targets for a quality preset. */
export interface QualityTarget {
  maxHeight: number
  /** Video bitrate ceiling at 30 fps. */
  videoKbps: number
  audioKbps: number
}

export const QUALITY_TARGETS: Record<Exclude<QualityPreset, 'auto'>, QualityTarget> = {
  'data-saver': { maxHeight: 720, videoKbps: 1800, audioKbps: 96 },
  balanced: { maxHeight: 1080, videoKbps: 4500, audioKbps: 128 },
  sharp: { maxHeight: 1080, videoKbps: 9000, audioKbps: 160 },
  max: { maxHeight: 2160, videoKbps: 20000, audioKbps: 192 },
}

/** Resolves the preset (and the optional height cap / frame rate) into encoder numbers. */
export function resolveQuality(s: Pick<Settings, 'quality' | 'maxHeight' | 'frameRate'>): QualityTarget & { fps: number } {
  const base = QUALITY_TARGETS[s.quality === 'auto' ? 'balanced' : s.quality]
  const maxHeight = s.maxHeight > 0 ? Math.min(s.maxHeight, 2160) : base.maxHeight
  // Scale bitrate with pixel count relative to the preset and with frame rate (sub-linear).
  const areaScale = (maxHeight / base.maxHeight) ** 2
  const fpsScale = s.frameRate === 60 ? 1.5 : s.frameRate === 15 ? 0.7 : 1
  const videoKbps = Math.round(Math.min(40000, Math.max(600, base.videoKbps * Math.min(areaScale, 4) * fpsScale)))
  return { maxHeight, videoKbps, audioKbps: base.audioKbps, fps: s.frameRate }
}

// ---------------------------------------------------------------------------------------------
// Application state snapshot (pushed to the UI windows; a subset goes to phone remotes)
// ---------------------------------------------------------------------------------------------

export interface ServerInfo {
  /** HTTP port of the built-in server, 0 while it is not running. */
  port: number
  /** `http://<lan-ip>:<port>` for every usable LAN address, best first. */
  baseUrls: string[]
  /** Page other devices open to become a receiver (first base URL + '/'). */
  receiverUrl: string
  /** Page phones open to control the app, includes the pairing key. */
  remoteUrl: string
  /** Six-digit code a phone can type instead of scanning the remote QR code. */
  remoteCode: string
  /** Secret for this app's own windows to call `http://127.0.0.1:<port>/api/*`. */
  localKey: string
  /** True when the firewall appears to block other devices from reaching us. */
  firewallBlocked: boolean
  /** Linux: a firewall that is switched on and does not tell Farscreen what it lets in. */
  firewallUnread?: 'ufw' | 'firewalld'
}

export interface VirtualDisplayInfo {
  /** A supported virtual display driver is installed. */
  driverInstalled: boolean
  driverName?: string
  /** We can switch the virtual monitor on and off ourselves. */
  controllable: boolean
  /** A virtual monitor is currently attached. */
  active: boolean
  /** Plain-language hint for the user (how to get one, or why it failed). */
  hint?: string
}

export interface ToolsInfo {
  ffmpegPath: string | null
  ffmpegVersion: string | null
  ffprobePath: string | null
}

export type NoticeLevel = 'info' | 'warning' | 'error'

export interface Notice {
  id: string
  level: NoticeLevel
  text: string
  receiverId?: string
  at: number
}

/** A receiver is asking the user for something (PIN shown on the TV, password). */
export interface AuthPrompt {
  receiverId: string
  kind: 'pin' | 'password'
  /** Set after a failed attempt. */
  error?: string
}

/** The Bluetooth radio of this computer. none: there is no Bluetooth radio. */
export type BluetoothState = 'on' | 'off' | 'none'

export interface AppState {
  appVersion: string
  platform: 'win32' | 'darwin' | 'linux'
  settings: Settings
  /** Source applied to newly connected receivers. */
  selectedSource: SourceSpec | null
  sources: CaptureSource[]
  receivers: Receiver[]
  sessions: Session[]
  queue: MediaQueueState
  server: ServerInfo
  virtualDisplay: VirtualDisplayInfo
  tools: ToolsInfo
  notices: Notice[]
  authPrompt: AuthPrompt | null
  /** Number of phone remotes currently connected. */
  remotes: number
  /** True while a discovery sweep is running. */
  scanning: boolean
  /** The Bluetooth radio, which finds Apple TVs on other networks nearby. Absent when not watched. */
  bluetooth?: BluetoothState
  /** The tray panel stays open when it loses focus. */
  panelPinned?: boolean
  /** Linux: the shortcuts that do not work with the keys in the settings, as the desktop did not give them. */
  idleShortcuts?: (keyof Settings)[]
  /** Updates from GitHub releases. Absent in older states and test fixtures. */
  update?: UpdateInfo
}

/**
 * unavailable: this copy cannot update itself (not installed with the installer).
 * downloading: `version` is on its way; ready: `version` installs when Farscreen quits.
 */
export type UpdateStatus = 'unavailable' | 'idle' | 'checking' | 'downloading' | 'ready' | 'error'

export interface UpdateInfo {
  status: UpdateStatus
  version?: string
  /** 0–100 while downloading. */
  percent?: number
  /** Last time a check finished. */
  checkedAt?: number
  error?: string
  /** Linux: another version was installed over this one and takes over after a restart. */
  restart?: boolean
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

export type FarscreenErrorCode =
  | 'unreachable' // could not connect / timed out
  | 'auth-required' // password or PIN needed (see Receiver.auth)
  | 'auth-failed' // wrong password / PIN
  | 'unsupported' // receiver or format not supported
  | 'busy' // receiver is in use and refused us
  | 'rejected' // receiver refused the request (bad format, HTTP 4xx/5xx, SOAP fault…)
  | 'closed' // connection closed by the receiver
  | 'cancelled'
  | 'invalid' // bad input from the user or caller
  | 'internal'
  | 'source-gone' // the window or screen to capture disappeared (while starting)

export class FarscreenError extends Error {
  readonly code: FarscreenErrorCode
  constructor(code: FarscreenErrorCode, message: string, options?: { cause?: unknown }) {
    super(message, options)
    this.name = 'FarscreenError'
    this.code = code
  }
}

export function errorCode(err: unknown): FarscreenErrorCode {
  return err instanceof FarscreenError ? err.code : 'internal'
}

export function errorMessage(err: unknown): string {
  if (err instanceof Error) return err.message
  return typeof err === 'string' ? err : 'Unknown error'
}
