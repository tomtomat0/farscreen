/**
 * Service interfaces of the main process. Every module implements one or more of these and is
 * wired together in src/main/main.ts (the composition root). Modules depend only on these
 * interfaces and on src/shared/*, never on each other's implementation files.
 *
 * See src/main/core/wiring.ts for which file exports which factory.
 */
import type { IncomingMessage, ServerResponse } from 'node:http'
import type { Command, CommandOrigin, CommandResult, CommandType } from '../../shared/commands.ts'
import type {
  EncodedChunkMeta, EngineCapabilities, EngineInput, AudioParams, PcmBlockMeta, PipelineSpec, PipelineState, PlayerAction,
  PlayerState, RecorderAudioCodec, RecorderChunkMeta, RecorderContainer, RecorderVideoCodec, RtcSignal, VideoParams,
} from '../../shared/engine.ts'
import type {
  AppState, CaptureSource, LatencyClass, MediaItem, MediaQueueState, Notice, NoticeLevel, PlaybackStatus,
  Receiver, ReceiverCapabilities, ReceiverFamily, RepeatMode, Session, Settings, SourceSpec, SubtitleTrack,
  ToolsInfo, VirtualDisplayInfo,
} from '../../shared/model.ts'
import type { ClientToServer, ReceiverPageCaps, ServerToClient } from '../../shared/web.ts'
import type { Subscribable, Unsubscribe } from './emitter.ts'

export type { Subscribable, Unsubscribe }

export interface Disposable {
  dispose(): void
}

// ---------------------------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------------------------

export interface Logger {
  debug(message: string, ...extra: unknown[]): void
  info(message: string, ...extra: unknown[]): void
  warn(message: string, ...extra: unknown[]): void
  error(message: string, ...extra: unknown[]): void
  /** Child logger whose lines are prefixed with `[scope]`. */
  child(scope: string): Logger
}

// ---------------------------------------------------------------------------------------------
// Persistent store (settings, pairing secrets, pinned receivers)
// ---------------------------------------------------------------------------------------------

/** Secrets kept for a receiver. Stored encrypted at rest (Electron safeStorage) when available. */
export interface StoredCredential {
  /** Receiver password (AirPlay / RAOP password protected devices). */
  password?: string
  /** AirPlay pairing result: free-form string map owned by the AirPlay driver. */
  pairing?: Record<string, string>
}

export interface PinnedReceiver {
  /** Address exactly as the user typed it. */
  address: string
  /** Receivers found there the last time (shown offline until they answer again). */
  receivers: Receiver[]
}

export interface StoreEvents {
  [key: string]: unknown[]
  /** Settings changed. `changed` lists the keys whose value differs. */
  settings: [settings: Settings, changed: Array<keyof Settings>]
}

export interface Store extends Subscribable<StoreEvents> {
  readonly settings: Settings
  updateSettings(patch: Partial<Settings>): void
  resetSettings(): void

  getCredential(receiverId: string): StoredCredential | null
  setCredential(receiverId: string, credential: StoredCredential | null): void

  getPinned(): PinnedReceiver[]
  setPinned(pinned: PinnedReceiver[]): void

  /** Small pieces of app-private data (remote pairing key, last selected source, device uuid…). */
  getValue<T>(key: string, fallback: T): T
  setValue<T>(key: string, value: T): void

  /** Write pending changes to disk now (called on quit). */
  flush(): void
}

// ---------------------------------------------------------------------------------------------
// App state hub, command bus, notices
// ---------------------------------------------------------------------------------------------

export interface StateHubEvents {
  [key: string]: unknown[]
  state: [state: AppState]
}

/**
 * Assembles the AppState snapshot from slices owned by different services. A service registers a
 * getter for its slice once and calls `invalidate()` whenever that slice changed; the hub
 * coalesces invalidations (max ~15 pushes per second) and emits 'state'.
 */
export interface StateHub extends Subscribable<StateHubEvents> {
  provide<K extends keyof AppState>(key: K, getter: () => AppState[K]): void
  invalidate(): void
  snapshot(): AppState
}

export type CommandHandler<T extends CommandType = CommandType> = (
  command: Extract<Command, { type: T }>,
  origin: CommandOrigin,
) => void | CommandResult | Promise<void | CommandResult>

/**
 * Single entry point for user actions. Services register handlers for the command types they
 * own. `execute` never rejects: failures come back as `{ ok: false, error }`, with
 * FarscreenError codes copied into `errorCode`.
 */
export interface CommandBus {
  register<T extends CommandType>(type: T, handler: CommandHandler<T>): void
  execute(command: Command, origin: CommandOrigin): Promise<CommandResult>
}

export interface Notices {
  /** Adds a notice (deduplicated by text+receiver) and returns its id. Info notices expire after ~8 s. */
  add(level: NoticeLevel, text: string, receiverId?: string): string
  dismiss(id: string): void
  list(): Notice[]
}

// ---------------------------------------------------------------------------------------------
// Network and HTTP/WebSocket server
// ---------------------------------------------------------------------------------------------

export interface LanAddress {
  address: string
  netmask: string
  /** Interface name as reported by the OS. */
  iface: string
  /** True for adapters that look virtual (VM, VPN, WSL); they are listed last. */
  virtual: boolean
}

export interface NetworkEvents {
  [key: string]: unknown[]
  change: [addresses: LanAddress[]]
}

export interface NetworkInfo extends Subscribable<NetworkEvents> {
  /** Usable IPv4 addresses of this computer, best first. Never includes loopback. */
  addresses(): LanAddress[]
  /**
   * The local IPv4 address a given remote host should use to reach us: the interface on the same
   * subnet as `remoteHost`, else the default-route interface. Falls back to '127.0.0.1'.
   */
  localAddressFor(remoteHost: string | null): string
}

export type HttpHandler = (req: IncomingMessage, res: ServerResponse, url: URL) => void | Promise<void>

export interface PublishFileOptions {
  mime: string
  /** File name used in the URL (sanitised by the server). Defaults to the file's own name. */
  name?: string
  /** Extra response headers (e.g. DLNA contentFeatures) sent with every response for this file. */
  headers?: Record<string, string>
}

export interface PublishedResource extends Disposable {
  /** Path including the unguessable token, e.g. `/media/3f9c…/Holiday.mp4`. */
  path: string
  /** Absolute URL for a receiver at `remoteHost` (null = loopback). */
  urlFor(remoteHost: string | null): string
}

export interface HttpService {
  /** Bound port, 0 before start(). */
  readonly port: number
  start(): Promise<void>
  stop(): Promise<void>
  /** `http://<address chosen for remoteHost>:<port>` without trailing slash. */
  baseUrlFor(remoteHost: string | null): string
  /**
   * Registers a handler for every request whose pathname equals `prefix` or starts with it
   * (when `prefix` ends with '/'). The longest matching prefix wins. All methods are passed in.
   */
  route(prefix: string, handler: HttpHandler): Disposable
  /** Serves a local file with Range/HEAD support under an unguessable URL until disposed. */
  publishFile(filePath: string, options: PublishFileOptions): PublishedResource
  /** Serves an in-memory document (subtitles, playlists, artwork) until disposed. */
  publishBuffer(data: Buffer | string, options: PublishFileOptions & { name: string }): PublishedResource
}

/** A web page connected over WebSocket that completed its hello. */
export interface WebClient<In extends ClientToServer, Out extends ServerToClient> {
  readonly id: string
  /** IPv4/IPv6 address of the peer. */
  readonly remoteAddress: string
  readonly userAgent: string
  send(message: Out): void
  onMessage(listener: (message: In) => void): Unsubscribe
  onClose(listener: () => void): Unsubscribe
  close(reason: string): void
  readonly open: boolean
}

/**
 * WebSocket endpoint (/ws). The hub parses and validates frames, answers pings, and hands each
 * client to the handler registered for its role after a syntactically valid 'hello'. The handler
 * receives the hello message as the first argument.
 */
export interface WebHub {
  onReceiver(
    handler: (
      hello: Extract<import('../../shared/web.ts').ReceiverToServer, { t: 'hello' }>,
      client: WebClient<import('../../shared/web.ts').ReceiverToServer, import('../../shared/web.ts').ServerToReceiver>,
    ) => void,
  ): void
  onRemote(
    handler: (
      hello: Extract<import('../../shared/web.ts').RemoteToServer, { t: 'hello' }>,
      client: WebClient<import('../../shared/web.ts').RemoteToServer, import('../../shared/web.ts').ServerToRemote>,
    ) => void,
  ): void
}

// ---------------------------------------------------------------------------------------------
// Capture engine client (main-process side of src/shared/engine.ts)
// ---------------------------------------------------------------------------------------------

export interface PipelineEvents {
  [key: string]: unknown[]
  /** 'ended' and 'error' are terminal: the handle is dead afterwards. */
  state: [state: PipelineState, error?: string]
  chunk: [meta: RecorderChunkMeta, data: Buffer]
  pcm: [meta: PcmBlockMeta, data: Buffer]
  /** 'encoded' pipelines: codec configuration and access units. */
  encoded: [meta: EncodedChunkMeta, data: Buffer]
  rtcSignal: [signal: RtcSignal]
  rtcState: [state: 'new' | 'connecting' | 'connected' | 'disconnected' | 'failed' | 'closed']
  stats: [stats: { width?: number; height?: number; fps?: number; bitrateKbps?: number; rttMs?: number }]
  player: [state: PlayerState]
}

export interface PipelineHandle extends Subscribable<PipelineEvents> {
  readonly id: string
  readonly spec: PipelineSpec
  readonly state: PipelineState
  /** Exact recorder mimeType once running (recorder pipelines). */
  readonly mimeType: string | null
  readonly width: number | null
  readonly height: number | null
  update(change: { input?: EngineInput; video?: VideoParams | null; audio?: AudioParams | null }): void
  setPaused(paused: boolean): void
  restartRecorder(): void
  /** 'encoded' pipelines: the next frame is a key frame, preceded by the codec configuration. */
  requestKeyFrame?(): void
  sendRtcSignal(signal: RtcSignal): void
  player(action: PlayerAction): void
  /** Idempotent. */
  stop(): void
}

export interface EngineClientEvents {
  [key: string]: unknown[]
  ready: [capabilities: EngineCapabilities]
  /** The engine window crashed or was reloaded; every pipeline handle has been failed. */
  lost: []
  preview: [sourceId: string, jpeg: Buffer, width: number, height: number]
}

export interface EngineClient extends Subscribable<EngineClientEvents> {
  /** Null until the engine window reported ready. */
  readonly capabilities: EngineCapabilities | null
  /** Resolves once the engine is ready (creating the hidden window on first use). */
  whenReady(): Promise<EngineCapabilities>
  /**
   * Starts a pipeline and resolves once it is running. Rejects with FarscreenError when the
   * capture or encoder cannot start. `spec.id` may be '' to have one assigned.
   */
  start(spec: PipelineSpec): Promise<PipelineHandle>
  /** Live previews of sources being captured (for phone remotes); empty list stops them. */
  setPreviewSources(sourceIds: string[], intervalMs: number, maxWidth: number): void
  /** Latest preview JPEG for a source, if any. */
  getPreview(sourceId: string): { jpeg: Buffer; version: number } | null
  dispose(): void
}

/** Displays and windows that can be captured, with thumbnails. */
export interface SourcesEvents {
  [key: string]: unknown[]
  change: [sources: CaptureSource[]]
}

export interface SourcesService extends Subscribable<SourcesEvents> {
  list(): CaptureSource[]
  /** Re-enumerates displays and windows and refreshes thumbnails. */
  refresh(): Promise<CaptureSource[]>
  /** JPEG thumbnail of a source (from the last refresh). */
  getThumbnail(sourceId: string): Buffer | null
  /** While true, refresh periodically (the panel is open or a remote is watching). */
  setWatching(watching: boolean): void
}

// ---------------------------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------------------------

/** One resolved DNS-SD service instance. */
export interface MdnsService {
  /** Full service type, lower-case, e.g. `_googlecast._tcp.local`. */
  type: string
  /** Instance label (the part before the type), unescaped. */
  name: string
  /** Target host name from the SRV record. */
  hostName: string
  /** IPv4 addresses first, then IPv6. At least one entry. */
  addresses: string[]
  port: number
  /** TXT record: keys lower-cased, values decoded as UTF-8. */
  txt: Record<string, string>
}

export interface SsdpDevice {
  /** Address the response came from. */
  address: string
  /** LOCATION header: URL of the device description. */
  location: string
  /** ST / NT header. */
  target: string
  usn: string
  server: string
  /** All headers, keys lower-cased. */
  headers: Record<string, string>
}

/** A receiver as described by a driver; the registry fills in bookkeeping fields. */
export type ReceiverDraft = Omit<Receiver, 'online' | 'lastSeen' | 'paired' | 'source' | 'pinned'>

export interface RegistryEvents {
  [key: string]: unknown[]
  change: [receivers: Receiver[]]
  /** A receiver that was offline or unknown is now reachable. */
  online: [receiver: Receiver]
  offline: [receiver: Receiver]
}

export interface ReceiverRegistry extends Subscribable<RegistryEvents> {
  list(): Receiver[]
  get(id: string): Receiver | undefined
  /** Adds or refreshes a receiver and marks it online. */
  upsert(draft: ReceiverDraft, source: Receiver['source']): Receiver
  /** Marks offline; the entry is dropped later unless pinned or in use. */
  markOffline(id: string): void
  remove(id: string): void
  /** Re-reads `paired` from the store for a receiver (after pairing or forgetting). */
  refreshPaired(id: string): void
  /** Sessions call this so receivers in use are never dropped. */
  setInUse(id: string, inUse: boolean): void
}

export interface DiscoveryService {
  start(): Promise<void>
  stop(): Promise<void>
  /** Active sweep on every interface; resolves when the sweep window (≈4 s) is over. */
  rescan(): Promise<void>
  readonly scanning: boolean
  /** Probe an address typed by the user with every enabled driver; pins what is found. */
  addByAddress(address: string): Promise<Receiver[]>
  /** Forget a pinned receiver. */
  unpin(receiverId: string): void
}

// ---------------------------------------------------------------------------------------------
// Receiver drivers
// ---------------------------------------------------------------------------------------------

/** A way to deliver a live (real-time) source to a receiver, in a driver's order of preference. */
export type LiveFormat =
  | { transport: 'webrtc' }
  | {
      transport: 'live-http'
      /**
       * 'mp4' (fragmented) and 'webm' are served as the engine's recorder produces them.
       * 'mpegts' is remuxed in the main process from an H.264 + AAC fragmented-MP4 recording.
       */
      container: RecorderContainer | 'mpegts'
      videoCodec: RecorderVideoCodec | null
      audioCodec: RecorderAudioCodec | null
    }
  /** Live HLS playlist. Segments are fragmented MP4 ('fmp4') or MPEG-TS ('mpegts'). */
  | { transport: 'hls'; segments: 'fmp4' | 'mpegts'; videoCodec: 'h264' | null; audioCodec: 'aac' | null }
  | { transport: 'pcm'; sampleRate: 44100 | 48000; blockFrames: number }
  /**
   * AirPlay screen mirroring: H.264 from the engine's 'encoded' output, sent through
   * ReceiverConnection.openMirror() in real time. With audioCodec 'alac' the computer's sound goes
   * along (44.1 kHz PCM from a 'pcm' pipeline, packed as ALAC by the sink).
   */
  | { transport: 'airplay-mirror'; videoCodec: 'h264'; audioCodec: 'alac' | null }

/** Upper bounds a receiver imposes on live video (drivers return what the device can decode). */
export interface LiveLimits {
  maxWidth: number
  maxHeight: number
  maxFps: number
  /** Ceiling for the video bitrate, kbit/s. */
  maxVideoKbps: number
}

export interface LoadSubtitle {
  url: string
  label: string
  language?: string
}

/** Everything a driver needs to make a receiver play a URL (a file, a live stream or a playlist). */
export interface LoadRequest {
  url: string
  /** MIME type, with codecs parameter when known (e.g. `video/mp4; codecs="avc1.640028, mp4a.40.2"`). */
  mime: string
  kind: 'video' | 'audio' | 'image'
  /** True for never-ending streams: no duration, no seeking. */
  live: boolean
  title: string
  durationSec?: number
  startSec?: number
  sizeBytes?: number
  /** Whether the URL honours Range requests (false for live and converted streams). */
  seekable: boolean
  subtitles?: LoadSubtitle[]
  activeSubtitle?: number | null
  /** JPEG/PNG poster or cover art. */
  artUrl?: string
  width?: number
  height?: number
}

export interface ConnectionEvents {
  [key: string]: unknown[]
  /** Playback progress of the last load(). Drivers emit at least once per second while playing. */
  playback: [status: PlaybackStatus]
  volume: [level: number | null, muted: boolean]
  /**
   * The connection is gone. `byReceiver` is true when the far end ended it (TV switched input,
   * another sender took over, device went away) as opposed to our own close().
   */
  closed: [info: { byReceiver: boolean; reason: string }]
}

export interface PcmSink {
  /**
   * Signed 16-bit little-endian interleaved stereo, in real time and in order. One call may carry
   * several consecutive blocks: `meta.frames` is the total number of sample frames in `block`
   * (always a multiple of the negotiated blockFrames).
   */
  write(block: Buffer, meta: PcmBlockMeta): void
  /** Drop everything buffered at the receiver (after a pause or a source switch). */
  flush(): void
  close(): Promise<void>
}

/** What a mirroring receiver agreed to show. */
export interface MirrorFormat {
  width: number
  height: number
  fps: number
  /** Ceiling for the video bitrate, kbit/s. */
  maxVideoKbps: number
}

export interface MirrorSinkEvents {
  [key: string]: unknown[]
  /** The receiver needs a key frame (after connecting or losing data). */
  keyFrame: []
}

/** A real-time screen mirroring stream to one receiver (AirPlay). */
export interface MirrorSink extends Subscribable<MirrorSinkEvents> {
  readonly format: MirrorFormat
  /**
   * One encoded chunk from an 'encoded' pipeline, in order: 'config' carries the avcC record,
   * 'video' an AVCC (length-prefixed) access unit. Never blocks; drops frames when the network
   * is behind and asks for a key frame afterwards.
   */
  write(meta: EncodedChunkMeta, data: Buffer): void
  /** True when the receiver takes sound with the picture (writeAudio is then used). */
  readonly audio?: boolean
  /**
   * Sound for the picture: signed 16-bit little-endian stereo at 44.1 kHz, in real time, a
   * multiple of 352 sample frames per call (a 'pcm' pipeline with blockFrames 352).
   */
  writeAudio?(block: Buffer, meta: PcmBlockMeta): void
  /** The sound restarts (after a pause or a source switch). */
  flushAudio?(): void
  /** Ends the mirroring stream (the connection stays open). Never rejects. Idempotent. */
  close(): Promise<void>
}

export interface RtcChannelEvents {
  [key: string]: unknown[]
  signal: [signal: RtcSignal]
  state: [state: 'connecting' | 'connected' | 'disconnected' | 'failed']
}

/** Signaling path to a browser receiver's RTCPeerConnection. */
export interface RtcChannel extends Subscribable<RtcChannelEvents> {
  send(signal: RtcSignal): void
  setPaused(paused: boolean): void
  close(): void
}

/**
 * An open control connection to one receiver. Methods a receiver family cannot support reject
 * with FarscreenError('unsupported', …).
 */
export interface ReceiverConnection extends Subscribable<ConnectionEvents> {
  readonly receiverId: string
  /** Make the receiver play a URL. Resolves once the receiver accepted the request. */
  load(request: LoadRequest): Promise<void>
  play(): Promise<void>
  pause(): Promise<void>
  seek(positionSec: number): Promise<void>
  /** Stop playback but keep the connection for the next load(). */
  stop(): Promise<void>
  /** level 0..1 */
  setVolume(level: number): Promise<void>
  setMuted(muted: boolean): Promise<void>
  /** Change the active subtitle of the loaded media, when the receiver supports it. */
  setSubtitle?(index: number | null): Promise<void>
  /** AirPlay audio endpoints: open a real-time audio sink. */
  openPcm?(format: { sampleRate: 44100 | 48000; blockFrames: number }): Promise<PcmSink>
  /** Browser receivers: open a WebRTC signaling channel for a live session. */
  openRtc?(options: { sessionId: string; audio: boolean; video: boolean }): Promise<RtcChannel>
  /**
   * AirPlay receivers: start screen mirroring. `want` is the picture the sender would like to
   * send; the sink's format is what the receiver accepted. Failures are reported on the
   * connection's 'closed' event once the stream runs.
   */
  openMirror?(want: MirrorFormat, options?: { audio: boolean }): Promise<MirrorSink>
  /** Ends the session on the receiver and releases sockets. Never rejects. Idempotent. */
  close(): Promise<void>
}

export type MediaSupport =
  /** The receiver can play the file as it is. */
  | { mode: 'direct'; mime: string }
  /** The receiver needs another format; `reason` is shown to the user. */
  | { mode: 'convert'; reason: string; target: MediaConvertTarget }
  | { mode: 'unsupported'; reason: string }
  /** The receiver takes this kind of content only live (AirPlay speakers): play it locally and send the sound. */
  | { mode: 'live'; reason: string }

/** What a converted stream must look like for a receiver. */
export interface MediaConvertTarget {
  container: 'mp4' | 'mpegts' | 'mp3'
  videoCodec: 'h264' | null
  audioCodec: 'aac' | 'ac3' | 'eac3' | 'mp3'
  /** Maximum channels the receiver accepts for the audio codec. */
  maxAudioChannels: number
  maxHeight: number
  /** The receiver needs byte-range requests on the converted stream (AirPlay video). */
  needsRanges?: boolean
}

/** A user-driven pairing in progress (the receiver shows a code on its screen). */
export interface PairingFlow {
  /** Completes pairing; resolves with the credential to store. Rejects 'auth-failed' on a wrong code. */
  submit(code: string): Promise<StoredCredential>
  cancel(): void
}

export interface ReceiverDriver {
  readonly family: ReceiverFamily

  // -- discovery hooks (all optional) ---------------------------------------------------------
  /** DNS-SD service types this driver understands, e.g. ['_googlecast._tcp.local']. */
  readonly mdnsTypes?: string[]
  /**
   * Turn an advertised service into a receiver. `existing` is the receiver with the same id that
   * is already known (lets a driver merge two service types of one device). Return null to ignore.
   */
  fromMdns?(service: MdnsService, existing: Receiver | undefined): ReceiverDraft | null
  /** Id of the receiver a withdrawn mDNS service belonged to (so it can be marked offline). */
  idFromMdns?(type: string, name: string): string | null
  /** SSDP search targets this driver understands. */
  readonly ssdpTargets?: string[]
  /** Turn an SSDP answer into a receiver (may fetch the device description). */
  fromSsdp?(device: SsdpDevice, signal: AbortSignal): Promise<ReceiverDraft | null>
  /** Check whether `host` (IPv4/IPv6 literal) is a receiver of this family ("connect by address"). */
  probe?(host: string, signal: AbortSignal): Promise<ReceiverDraft[]>

  // -- capabilities ---------------------------------------------------------------------------
  /**
   * Ways to send a live source of the given shape to this receiver, best first. Empty when the
   * receiver cannot take live content.
   */
  liveFormats(receiver: Receiver, want: { video: boolean; audio: boolean }): LiveFormat[]
  /** Decoder limits for live video on this receiver. Omit for "no special limits" (4K, 60 fps). */
  liveLimits?(receiver: Receiver): LiveLimits
  /** Whether and how the receiver can play a media file. */
  mediaSupport(receiver: Receiver, item: MediaItem): MediaSupport

  // -- sessions -------------------------------------------------------------------------------
  /**
   * Open a control connection. Rejects with FarscreenError:
   *  'auth-required' when a password/PIN is needed and `credential` lacks it,
   *  'auth-failed' when the stored one is wrong, 'unreachable', 'busy', 'unsupported'.
   */
  connect(receiver: Receiver, credential: StoredCredential | null): Promise<ReceiverConnection>
  /** Start PIN pairing (receivers with auth 'pin'): makes the receiver display its code. */
  beginPairing?(receiver: Receiver): Promise<PairingFlow>
  /** Stop background work (called on quit). */
  dispose?(): void
}

export interface DriverRegistry {
  get(family: ReceiverFamily): ReceiverDriver
  all(): ReceiverDriver[]
}

/** Helper for drivers: capability sets must always be complete objects. */
export function capabilities(partial: Partial<ReceiverCapabilities>): ReceiverCapabilities {
  return {
    liveVideo: false,
    liveAudio: false,
    mediaVideo: false,
    mediaAudio: false,
    images: false,
    volume: false,
    liveLatency: 'seconds',
    ...partial,
  }
}

// ---------------------------------------------------------------------------------------------
// Live streams served over HTTP (fed by engine recorder pipelines)
// ---------------------------------------------------------------------------------------------

export interface LiveStreamEvents {
  [key: string]: unknown[]
  /** The capture ended (window closed, display removed) or failed; the stream is dead. */
  ended: [error?: string]
  /** A receiver started or stopped pulling the stream. */
  clients: [count: number]
  /** Someone at `remoteAddress` (IPv4/IPv6, no ::ffff: prefix) requested the stream or a part of it. */
  fetch: [remoteAddress: string]
  stats: [stats: { width?: number; height?: number; fps?: number; bitrateKbps?: number }]
  /**
   * Receivers must load urlFor() again because their HTTP response cannot continue (the format
   * changed, or they fell too far behind). `remoteAddress` is null when all are affected.
   */
  reload: [remoteAddress: string | null]
  /** Player inputs: state of the engine's hidden media element. */
  player: [state: PlayerState]
}

export interface LiveStream extends Subscribable<LiveStreamEvents> {
  readonly id: string
  /** URL a receiver at `remoteHost` should load. */
  urlFor(remoteHost: string | null): string
  /** MIME type to announce to the receiver, with codecs parameter. */
  readonly mime: string
  readonly transport: 'live-http' | 'hls'
  readonly hasVideo: boolean
  /** Switch input or quality in place. Receivers keep their HTTP connection where the format allows. */
  update(change: { input?: EngineInput; video?: VideoParams | null; audio?: AudioParams | null }): void
  setPaused(paused: boolean): void
  /** Player inputs: transport control of the engine's hidden media element. */
  player?(action: PlayerAction): void
  stop(): void
}

export interface LiveStreamRequest {
  format: Extract<LiveFormat, { transport: 'live-http' | 'hls' }>
  input: EngineInput
  video: VideoParams | null
  audio: AudioParams | null
}

export interface LiveStreamService {
  /** Starts the engine pipeline and resolves once the first init segment is available. */
  create(request: LiveStreamRequest): Promise<LiveStream>
  /** Of the driver's formats, the first one the engine can actually produce (null if none). */
  pickFormat(formats: LiveFormat[], capabilities: EngineCapabilities): LiveFormat | null
  dispose(): void
}

// ---------------------------------------------------------------------------------------------
// Media library (queue, probing, conversion)
// ---------------------------------------------------------------------------------------------

export interface MediaLibraryEvents {
  [key: string]: unknown[]
  change: []
}

/** How a queue item will be delivered to one receiver. */
export type PreparedMedia =
  /** The receiver plays this URL itself. Dispose when playback of the item ends. */
  | { mode: 'url'; request: LoadRequest; converted: boolean; dispose(): void }
  /**
   * The receiver cannot play the file and no converter is available: the engine plays it and
   * the result is sent as a live source. `playerUrl` is a loopback URL for the engine.
   */
  | {
      mode: 'recapture'; playerUrl: string; hasVideo: boolean; dispose(): void
      /**
       * Set when `playerUrl` is an ffmpeg conversion (a file Chromium cannot decode): it begins at
       * this position of the file and cannot seek, so seeking means preparing the item again.
       */
      offsetSec?: number
    }
  | { mode: 'unsupported'; reason: string }

export interface MediaLibrary extends Subscribable<MediaLibraryEvents> {
  readonly items: MediaItem[]
  readonly currentId: string | null
  readonly repeat: RepeatMode
  readonly shuffle: boolean
  readonly subtitleId: string | null
  readonly tools: ToolsInfo

  /** Probes and appends files. Unreadable files come back with `error` set and are not added. */
  add(paths: string[]): Promise<MediaItem[]>
  remove(itemId: string): void
  clear(): void
  move(itemId: string, toIndex: number): void
  get(itemId: string): MediaItem | undefined
  setCurrent(itemId: string | null): void
  setRepeat(repeat: RepeatMode): void
  setShuffle(shuffle: boolean): void
  setSubtitle(subtitleId: string | null): void
  /** Item that follows / precedes the current one honouring repeat and shuffle (null at the ends). */
  nextItem(manual: boolean): MediaItem | null
  previousItem(): MediaItem | null

  /**
   * Decide how to deliver `item` to `receiver` and publish the needed URLs.
   * `startSec` matters for converted streams, which cannot seek by Range.
   */
  prepare(item: MediaItem, receiver: Receiver, driver: ReceiverDriver, startSec: number): Promise<PreparedMedia>
  /** Re-detects ffmpeg/ffprobe. */
  refreshTools(): Promise<ToolsInfo>
  dispose(): void
}

export type { SubtitleTrack }

// ---------------------------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------------------------

export interface SessionManagerEvents {
  [key: string]: unknown[]
  change: []
}

export interface SessionManager extends Subscribable<SessionManagerEvents> {
  list(): Session[]
  readonly selectedSource: SourceSpec | null
  /** Aggregated transport state of the media queue across receivers. */
  readonly playback: PlaybackStatus
  /** The receiver waiting for a PIN/password, if any. */
  readonly authPrompt: AppState['authPrompt']
  /** Stops everything and closes every connection (called on quit and on sleep). */
  stopAll(reason?: string): Promise<void>
  dispose(): Promise<void>
}

// ---------------------------------------------------------------------------------------------
// Platform integration (Windows first)
// ---------------------------------------------------------------------------------------------

export interface PlatformEvents {
  [key: string]: unknown[]
  virtualDisplay: [info: VirtualDisplayInfo]
}

export interface PlatformService extends Subscribable<PlatformEvents> {
  readonly virtualDisplay: VirtualDisplayInfo
  refreshVirtualDisplay(): Promise<VirtualDisplayInfo>
  /** Attach / detach the virtual monitor when a controllable driver is installed. */
  setVirtualDisplay(enabled: boolean): Promise<VirtualDisplayInfo>
  /** True when `name` (a monitor's friendly name / EDID name) belongs to a known virtual driver. */
  isVirtualMonitorName(name: string): boolean
  /** Opens the system's wireless display (Miracast) picker. */
  openSystemCast(): Promise<void>
  /** Synthesises pointer/keyboard input (phone remote). No-ops when unsupported. */
  input(command: Extract<Command, { type: `input.${string}` }>): void
  /** Best-effort check whether other devices can reach `port` (firewall). */
  checkInboundReachable(port: number): Promise<boolean>
  dispose(): void
}

// ---------------------------------------------------------------------------------------------
// Phone remote service
// ---------------------------------------------------------------------------------------------

export interface RemoteService {
  /** Number of paired remotes currently connected. */
  readonly connected: number
  /** Secret the app's own windows use for /api/* requests on loopback. */
  readonly localKey: string
  /** URL (with key) and typed code for pairing. */
  pairingInfo(): { url: string; code: string }
  resetPairing(): void
  /**
   * Typed six-digit codes are accepted only while code entry is open: while the pairing card is
   * shown on this computer, and for a while after. The QR key always works.
   */
  setCodeEntryOpen(open: boolean): void
  /** True when `key` is the pairing key or a key issued to a paired remote (used by /api routes). */
  isValidKey(key: string): boolean
  dispose(): void
}

// ---------------------------------------------------------------------------------------------
// The service container handed to module factories
// ---------------------------------------------------------------------------------------------

export interface AppInfo {
  version: string
  platform: 'win32' | 'darwin' | 'linux'
  /** Absolute path of the built app (the folder containing dist/). */
  rootDir: string
  /** Absolute path of dist/. */
  distDir: string
  /** Writable per-user data directory. */
  userDataDir: string
  /** Started with --dev. */
  dev: boolean
  /** Name other devices see (Settings.deviceName or the computer name). */
  deviceName(): string
}

export type { MediaQueueState, LatencyClass, ReceiverPageCaps }
