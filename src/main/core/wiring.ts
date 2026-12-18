/**
 * The module map of the main process: which file exports which factory, and what each factory
 * receives. src/main/main.ts (the composition root) imports exactly these names from exactly
 * these files, in the order listed, so every module must export a `const` with the given type:
 *
 *   export const createHttpServer: CreateHttpServer = deps => { … }
 *
 * | # | File                                   | Export                 | Type                    |
 * |---|----------------------------------------|------------------------|-------------------------|
 * | 1 | src/main/shell/store.ts                | createStore            | CreateStore             |
 * | 2 | src/main/server/network.ts             | createNetworkInfo      | CreateNetworkInfo       |
 * | 3 | src/main/server/index.ts               | createHttpServer       | CreateHttpServer        |
 * | 4 | src/main/engine/index.ts               | createEngineClient     | CreateEngineClient      |
 * | 5 | src/main/engine/sources.ts             | createSourcesService   | CreateSourcesService    |
 * | 6 | src/main/platform/index.ts             | createPlatformService  | CreatePlatformService   |
 * | 7 | src/main/receivers/browser/index.ts    | createBrowserDriver    | CreateBrowserDriver     |
 * | 8 | src/main/receivers/cast/index.ts       | createCastDriver       | CreateDriver            |
 * | 9 | src/main/receivers/dlna/index.ts       | createDlnaDriver       | CreateDriver            |
 * |10 | src/main/receivers/airplay/index.ts    | createAirplayDriver    | CreateAirplayDriver     |
 * |11 | src/main/receivers/raop/index.ts       | createRaopClient       | CreateRaopClient        |
 * |12 | src/main/discovery/index.ts            | createDiscovery        | CreateDiscovery         |
 * |13 | src/main/streams/index.ts              | createLiveStreamService| CreateLiveStreamService |
 * |14 | src/main/media/index.ts                | createMediaLibrary     | CreateMediaLibrary      |
 * |15 | src/main/sessions/index.ts             | createSessionManager   | CreateSessionManager    |
 * |16 | src/main/server/remote.ts              | createRemoteService    | CreateRemoteService     |
 *
 * Rules for every factory
 *  - Synchronous and cheap: no I/O, no sockets, no timers that keep the process alive. Real work
 *    starts in an explicit start()/whenReady() or on first use.
 *  - May register command handlers (deps.bus.register) and state slices (deps.state.provide) for
 *    the commands / AppState keys it owns (ownership table below).
 *  - Must not import 'electron' at module top level unless the file lives under src/main/shell or
 *    src/main/engine: everything else has to load under plain `node --test`.
 *
 * Command ownership (who calls bus.register for what)
 *   sessions : source.select, receiver.connect, receiver.disconnect, receiver.setVolume, receiver.setMuted,
 *              receiver.submitAuth, receiver.cancelAuth, session.pause, session.resume, sessions.stopAll,
 *              media.play, media.pause, media.resume, media.stop, media.seek, media.next, media.previous,
 *              media.setSubtitle
 *   media    : media.add, media.remove, media.clear, media.move, media.setRepeat, media.setShuffle
 *              (media.setSubtitle is handled by sessions, which calls library.setSubtitle then re-applies)
 *   discovery: discovery.rescan, receiver.addByAddress, receiver.forget
 *   engine   : sources.refresh                      (src/main/engine/sources.ts)
 *   platform : virtualDisplay.enable, virtualDisplay.disable, virtualDisplay.refresh, app.openSystemCast, input.*
 *   remote   : remote.resetPairing, remote.setCodeEntryOpen
 *   shell    : settings.update, settings.reset, notice.dismiss, media.browse, app.openSettings,
 *              app.openReceiverPage, app.openExternal, app.hidePanel, app.quit
 *   updater  : app.checkForUpdates, app.installUpdate  (src/main/shell/updater.ts, registered in main.ts)
 *
 * AppState slice ownership (who calls state.provide for what)
 *   shell    : appVersion, platform, settings, notices, server, remotes, scanning (reads the services)
 *   sessions : selectedSource, sessions, authPrompt, queue (combines MediaLibrary + its own playback)
 *   engine   : sources                              (sources.ts)
 *   discovery: receivers
 *   platform : virtualDisplay
 *   media    : tools
 *   updater  : update
 */
import type {
  AppInfo, CommandBus, DiscoveryService, DriverRegistry, EngineClient, HttpService, LiveStreamService, Logger,
  MediaLibrary, NetworkInfo, Notices, PcmSink, PlatformService, ReceiverDriver, ReceiverRegistry, RemoteService,
  SessionManager, SourcesService, StateHub, Store, StoredCredential, WebHub,
} from './types.ts'

/** Dependencies every module may ask for. */
export interface BaseDeps {
  app: AppInfo
  log: Logger
  store: Store
  state: StateHub
  bus: CommandBus
  notices: Notices
}

// 1 ---------------------------------------------------------------------------------------------
export type CreateStore = (options: { userDataDir: string; log: Logger; defaultDeviceName: string }) => Store

// 2 ---------------------------------------------------------------------------------------------
export type CreateNetworkInfo = (deps: { log: Logger }) => NetworkInfo

// 3 ---------------------------------------------------------------------------------------------
/** The HTTP server also hosts the WebSocket hub and the static receiver/remote pages. */
export interface HttpServerBundle {
  http: HttpService
  hub: WebHub
}
export type CreateHttpServer = (deps: BaseDeps & { net: NetworkInfo }) => HttpServerBundle

// 4, 5 ------------------------------------------------------------------------------------------
export type CreateEngineClient = (deps: BaseDeps) => EngineClient
export type CreateSourcesService = (deps: BaseDeps & { platform: PlatformService }) => SourcesService

// 6 ---------------------------------------------------------------------------------------------
export type CreatePlatformService = (deps: BaseDeps) => PlatformService

// 7-10 ------------------------------------------------------------------------------------------
export interface DriverDeps extends BaseDeps {
  net: NetworkInfo
  http: HttpService
}
export type CreateDriver = (deps: DriverDeps) => ReceiverDriver
/** The browser driver announces receiver pages to the registry itself (they are not "discovered"). */
export type CreateBrowserDriver = (deps: DriverDeps & { hub: WebHub; registry: () => ReceiverRegistry }) => ReceiverDriver

// 11 --------------------------------------------------------------------------------------------
/** Target of an AirPlay audio (RAOP) session; built by the AirPlay driver from Receiver.meta. */
export interface RaopTarget {
  host: string
  port: number
  /** Device name, for logs. */
  name: string
  /** TXT record of the _raop._tcp service (keys lower-case). */
  txt: Record<string, string>
  password?: string
}

export interface RaopSession {
  /** Real-time audio sink (44.1 kHz stereo s16le, 352-frame blocks). */
  readonly sink: PcmSink
  /** level 0..1 */
  setVolume(level: number): Promise<void>
  /**
   * Called when the receiver ends the session or the control connection drops. `byReceiver`: the
   * receiver closed it (not a network error or time-out).
   */
  onClosed(listener: (reason: string, info?: { byReceiver: boolean }) => void): void
  close(): Promise<void>
}

export interface RaopClient {
  /** Which sessions we could open, judged from the TXT record alone. */
  canStream(txt: Record<string, string>): { ok: true } | { ok: false; reason: string; needs: 'password' | 'pairing' | 'unsupported' }
  /** Opens the RTSP session and starts the audio clock. Rejects with FarscreenError. */
  open(target: RaopTarget, options: { volume: number; clientName: string }): Promise<RaopSession>
}
export type CreateRaopClient = (deps: { log: Logger; net: NetworkInfo }) => RaopClient
export type CreateAirplayDriver = (deps: DriverDeps & { raop: RaopClient }) => ReceiverDriver

// 12 --------------------------------------------------------------------------------------------
export interface DiscoveryBundle {
  registry: ReceiverRegistry
  discovery: DiscoveryService
}
export type CreateDiscovery = (deps: BaseDeps & { net: NetworkInfo; drivers: DriverRegistry }) => DiscoveryBundle

// 13 --------------------------------------------------------------------------------------------
export type CreateLiveStreamService = (deps: BaseDeps & { http: HttpService; engine: EngineClient }) => LiveStreamService

// 14 --------------------------------------------------------------------------------------------
export type CreateMediaLibrary = (deps: BaseDeps & { http: HttpService }) => MediaLibrary

// 15 --------------------------------------------------------------------------------------------
export type CreateSessionManager = (
  deps: BaseDeps & {
    net: NetworkInfo
    http: HttpService
    engine: EngineClient
    sources: SourcesService
    registry: ReceiverRegistry
    drivers: DriverRegistry
    live: LiveStreamService
    media: MediaLibrary
  },
) => SessionManager

// 16 --------------------------------------------------------------------------------------------
export type CreateRemoteService = (
  deps: BaseDeps & {
    net: NetworkInfo
    http: HttpService
    hub: WebHub
    engine: EngineClient
    sources: SourcesService
  },
) => RemoteService

export type { StoredCredential }
