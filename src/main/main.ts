/**
 * Composition root. Creates every service in the order given in core/wiring.ts (a factory that
 * needs another one comes after it), starts them and takes them down in an orderly way.
 */
import { app, dialog, powerMonitor } from 'electron'
import { autoUpdater } from 'electron-updater'
import { hostname } from 'node:os'
import { join, resolve } from 'node:path'
import { FarscreenError, errorMessage } from '../shared/model.ts'
import type { ReceiverFamily, ServerInfo } from '../shared/model.ts'
import { AppCommandBus } from './core/command-bus.ts'
import { createLogger } from './core/log.ts'
import { NoticeBoard } from './core/notices.ts'
import { AppStateHub } from './core/state-hub.ts'
import type { AppInfo, DriverRegistry, Logger, ReceiverDriver, ReceiverRegistry } from './core/types.ts'
import type { BaseDeps } from './core/wiring.ts'
import { createDiscovery } from './discovery/index.ts'
import { createEngineClient } from './engine/index.ts'
import { createSourcesService } from './engine/sources.ts'
import { createMediaLibrary } from './media/index.ts'
import { createPlatformService } from './platform/index.ts'
import { createAirplayDriver } from './receivers/airplay/index.ts'
import { createBrowserDriver } from './receivers/browser/index.ts'
import { createCastDriver } from './receivers/cast/index.ts'
import { createDlnaDriver } from './receivers/dlna/index.ts'
import { createRaopClient } from './receivers/raop/index.ts'
import { createHttpServer } from './server/index.ts'
import { createNetworkInfo } from './server/network.ts'
import { createRemoteService } from './server/remote.ts'
import { createSessionManager } from './sessions/index.ts'
import { buildServerInfo, holdDuringElevation, runSteps, shareWatching } from './shell/helpers.ts'
import { APP_USER_MODEL_ID, DesktopShell } from './shell/index.ts'
import { createStore } from './shell/store.ts'
import { createUpdater } from './shell/updater.ts'
import type { UpdaterBackend } from './shell/updater.ts'
import { createLiveStreamService } from './streams/index.ts'

const POLL_MS = 1000
const FIREWALL_RECHECK_MS = 5 * 60_000

const dev = process.argv.includes('--dev')
// The bundle is CommonJS in dist/main, so __dirname is dist/main.
const distDir = resolve(__dirname, '..')

interface Running {
  show(): void
  shutdown(): Promise<void>
  /** After shutdown: starts the installer of a downloaded update. True when it did. */
  finishQuit(): boolean
}

/** Only copies installed with the installer can update themselves (the portable build cannot). */
function updaterBackend(): UpdaterBackend | null {
  if (!app.isPackaged || process.platform !== 'win32' || process.env.PORTABLE_EXECUTABLE_DIR) return null
  return autoUpdater as unknown as UpdaterBackend
}

function compose(log: Logger): Running {
  // ---- foundation ------------------------------------------------------------------------------
  const computerName = hostname() || 'Computer'
  const userDataDir = app.getPath('userData')
  const store = createStore({ userDataDir, log, defaultDeviceName: computerName })
  const state = new AppStateHub()
  const bus = new AppCommandBus(log, () => store.settings)
  const notices = new NoticeBoard(() => state.invalidate())
  const info: AppInfo = {
    version: app.getVersion(),
    platform: process.platform === 'darwin' ? 'darwin' : process.platform === 'linux' ? 'linux' : 'win32',
    rootDir: resolve(distDir, '..'),
    distDir,
    userDataDir,
    dev,
    deviceName: () => store.settings.deviceName || computerName,
  }
  const base: BaseDeps = { app: info, log, store, state, bus, notices }

  // ---- services --------------------------------------------------------------------------------
  const net = createNetworkInfo({ log })
  const { http, hub } = createHttpServer({ ...base, net })
  const engine = createEngineClient(base)
  const platform = createPlatformService(base)
  const sources = createSourcesService({ ...base, platform })
  // The panel and the phone remotes watch sources independently of each other.
  const watchView = shareWatching(sources)
  const panelWatch = watchView()

  let registry: ReceiverRegistry | null = null
  const driverDeps = { ...base, net, http }
  const raop = createRaopClient({ log, net })
  const list: ReceiverDriver[] = [
    createBrowserDriver({
      ...driverDeps,
      hub,
      registry: () => {
        if (!registry) throw new FarscreenError('internal', 'Farscreen is still starting.')
        return registry
      },
    }),
    createCastDriver(driverDeps),
    createDlnaDriver(driverDeps),
    createAirplayDriver({ ...driverDeps, raop }),
  ]
  const drivers: DriverRegistry = {
    all: () => [...list],
    get(family: ReceiverFamily) {
      const driver = list.find(d => d.family === family)
      if (!driver) throw new FarscreenError('unsupported', 'Farscreen cannot use this kind of device.')
      return driver
    },
  }
  const found = createDiscovery({ ...base, net, drivers })
  registry = found.registry
  const { discovery } = found
  const live = createLiveStreamService({ ...base, http, engine })
  const media = createMediaLibrary({ ...base, http })
  const sessions = createSessionManager({ ...base, net, http, engine, sources: watchView(), registry, drivers, live, media })
  const remote = createRemoteService({ ...base, net, http, hub, engine, sources: watchView() })
  const updater = createUpdater({
    log,
    store,
    notices,
    onChange: () => state.invalidate(),
    version: info.version,
    backend: updaterBackend(),
    quit: () => app.quit(),
  })
  bus.register('app.checkForUpdates', () => updater.check(true))
  bus.register('app.installUpdate', () => updater.restartToUpdate())

  // ---- firewall --------------------------------------------------------------------------------
  let firewallBlocked = false
  let checkingFirewall = false
  let firewallCheckedAt = 0
  const checkFirewall = async (): Promise<void> => {
    if (checkingFirewall || http.port === 0) return
    checkingFirewall = true
    firewallCheckedAt = Date.now()
    try {
      const blocked = !(await platform.checkInboundReachable(http.port))
      if (blocked !== firewallBlocked) {
        firewallBlocked = blocked
        state.invalidate()
      }
    } catch (err) {
      log.debug('firewall check failed', err)
    } finally {
      checkingFirewall = false
    }
  }

  // ---- state slices owned by the shell -----------------------------------------------------------
  const serverInfo = (): ServerInfo =>
    buildServerInfo({
      port: http.port,
      addresses: net.addresses().map(a => a.address),
      pairing: remote.pairingInfo(),
      localKey: remote.localKey,
      firewallBlocked,
    })
  state.provide('appVersion', () => info.version)
  state.provide('platform', () => info.platform)
  state.provide('settings', () => store.settings)
  state.provide('notices', () => notices.list())
  state.provide('server', serverInfo)
  state.provide('remotes', () => remote.connected)
  state.provide('scanning', () => discovery.scanning)
  state.provide('update', () => updater.info)

  // ---- desktop shell -----------------------------------------------------------------------------
  const desktop = new DesktopShell({
    ...base,
    http,
    sessions,
    onPanelVisible: visible => {
      panelWatch.setWatching(visible)
      if (visible && (firewallBlocked || Date.now() - firewallCheckedAt > FIREWALL_RECHECK_MS)) void checkFirewall()
    },
    onSettingsOpened: () => {
      void attempt('tool detection', () => media.refreshTools())
      void attempt('virtual display check', () => platform.refreshVirtualDisplay())
    },
  })
  holdDuringElevation(platform, work => desktop.withSystemPrompt(work))

  // ---- start -------------------------------------------------------------------------------------
  let stopping: Promise<void> | null = null

  /** Runs background work; failures are logged and, with `notice`, shown to the user. */
  async function attempt(what: string, run: () => Promise<unknown>, notice?: string): Promise<boolean> {
    try {
      await run()
      return true
    } catch (err) {
      log.error(`${what} failed`, err)
      if (notice && !stopping) notices.add('error', notice)
      return false
    }
  }

  const startHttp = async (): Promise<void> => {
    if (stopping) return
    const ok = await attempt(
      'starting the server',
      () => http.start(),
      'Farscreen could not open its network port, so other devices cannot connect. Choose another port in Settings, Network.',
    )
    state.invalidate()
    if (ok) void checkFirewall()
  }

  // Port changes are applied one after the other and always end with the newest value.
  let httpWork: Promise<void> = Promise.resolve()
  const restartHttp = (): void => {
    httpWork = httpWork.then(async () => {
      const wanted = store.settings.serverPort
      if (stopping || (wanted !== 0 && wanted === http.port)) return
      await attempt('stopping sessions', () => sessions.stopAll('The network port was changed.'))
      await attempt('stopping the server', () => http.stop())
      await startHttp()
    })
  }

  const offSettings = store.on('settings', (_settings, changed) => {
    if (changed.includes('serverPort')) restartHttp()
  })
  const offNet = net.on('change', () => {
    state.invalidate()
    void checkFirewall()
  })

  // These services have no change events for the values shown in the UI.
  let polled = ''
  const poll = setInterval(() => {
    const now = `${discovery.scanning}|${remote.connected}|${http.port}`
    if (now === polled) return
    polled = now
    state.invalidate()
  }, POLL_MS)
  poll.unref()

  const onSuspend = (): void => void attempt('stopping before sleep', () => sessions.stopAll('The computer went to sleep.'))
  const onResume = (): void => void attempt('looking for devices', () => discovery.rescan())
  powerMonitor.on('suspend', onSuspend)
  powerMonitor.on('resume', onResume)

  desktop.start()
  // First launch: without a window it would look as if Farscreen had not started.
  const firstRun = !store.getValue('launchedBefore', false)
  if (firstRun) store.setValue('launchedBefore', true)
  if (firstRun || process.argv.includes('--show-panel')) desktop.showPanel()

  httpWork = startHttp()
  void httpWork.then(() => {
    if (stopping) return
    void attempt(
      'discovery',
      () => discovery.start(),
      'Farscreen could not look for devices on your network. Check the network connection, then search again.',
    )
  })
  void attempt('capture engine', () => engine.whenReady(), 'Screen capture did not start. Quit Farscreen and open it again.')
  void attempt('reading displays and windows', () => sources.refresh())
  void attempt('virtual display check', () => platform.refreshVirtualDisplay())
  void attempt('tool detection', () => media.refreshTools())

  // ---- stop --------------------------------------------------------------------------------------
  const shutdown = (): Promise<void> => {
    stopping ??= runSteps(
      [
        {
          name: 'listeners',
          ms: 100,
          run: () => {
            clearInterval(poll)
            offSettings()
            offNet()
            powerMonitor.off('suspend', onSuspend)
            powerMonitor.off('resume', onResume)
          },
        },
        { name: 'settings', ms: 1000, run: () => store.flush() },
        { name: 'shell', ms: 500, run: () => desktop.dispose() },
        { name: 'sessions', ms: 3000, run: () => sessions.stopAll('Farscreen was closed.') },
        { name: 'session manager', ms: 1500, run: () => sessions.dispose() },
        { name: 'live streams', ms: 200, run: () => live.dispose() },
        { name: 'media', ms: 200, run: () => media.dispose() },
        { name: 'remotes', ms: 200, run: () => remote.dispose() },
        { name: 'discovery', ms: 1000, run: () => discovery.stop() },
        ...list.map(driver => ({ name: `${driver.family} driver`, ms: 200, run: () => driver.dispose?.() })),
        { name: 'server', ms: 1500, run: () => http.stop() },
        { name: 'engine', ms: 500, run: () => engine.dispose() },
        { name: 'platform', ms: 500, run: () => platform.dispose() },
        { name: 'updates', ms: 100, run: () => updater.dispose() },
        { name: 'notices', ms: 100, run: () => notices.dispose() },
        { name: 'state', ms: 100, run: () => state.dispose() },
        { name: 'store', ms: 1000, run: () => store.flush() },
      ],
      (name, err) => log.warn(`shutdown step "${name}": ${errorMessage(err)}`),
    )
    return stopping
  }

  return { show: () => desktop.showPanel(), shutdown, finishQuit: () => updater.finishQuit() }
}

function main(): void {
  if (!app.requestSingleInstanceLock()) {
    app.quit()
    return
  }
  app.setAppUserModelId(APP_USER_MODEL_ID)

  const logFile = join(app.getPath('userData'), 'logs', 'farscreen.log')
  const log = createLogger({ level: dev ? 'debug' : 'info', file: logFile })
  // A closed console (started from a shortcut) must not take the app down.
  for (const stream of [process.stdout, process.stderr]) stream.on('error', () => undefined)
  process.on('uncaughtException', err => log.error('uncaught exception', err))
  process.on('unhandledRejection', err => log.error('unhandled rejection', err))

  // The capture engine lives in a hidden window and must keep running at full speed there.
  app.commandLine.appendSwitch('disable-renderer-backgrounding')
  app.commandLine.appendSwitch('disable-background-timer-throttling')
  app.commandLine.appendSwitch('disable-backgrounding-occluded-windows')
  app.commandLine.appendSwitch('autoplay-policy', 'no-user-gesture-required')
  // Receivers often cannot resolve .local ICE candidates. Appending this switch replaces an earlier
  // value, so features disabled on the command line are carried over.
  const features = new Set(app.commandLine.getSwitchValue('disable-features').split(',').filter(Boolean))
  features.add('WebRtcHideLocalIpsWithMdns')
  app.commandLine.appendSwitch('disable-features', [...features].join(','))

  let running: Running | null = null
  let showRequested = false
  let finished = false

  app.on('second-instance', () => {
    if (running) running.show()
    else showRequested = true
  })
  // Farscreen lives in the tray: closing windows never quits it.
  app.on('window-all-closed', () => undefined)
  app.on('web-contents-created', (_event, contents) => {
    contents.setWindowOpenHandler(() => ({ action: 'deny' }))
    contents.on('will-navigate', event => event.preventDefault())
    contents.on('will-attach-webview', event => event.preventDefault())
  })
  app.on('before-quit', event => {
    if (finished || !running) return
    event.preventDefault()
    const current = running
    void current.shutdown().finally(() => {
      finished = true
      // The installer is started detached; a short pause lets a failed start fall back (elevation).
      if (current.finishQuit()) setTimeout(() => app.exit(0), 500)
      else app.exit(0)
    })
  })
  process.on('SIGINT', () => app.quit())
  process.on('SIGTERM', () => app.quit())

  void app.whenReady().then(() => {
    log.info(`Farscreen ${app.getVersion()} on ${process.platform} ${process.arch}, Electron ${process.versions.electron}`)
    try {
      running = compose(log)
      if (showRequested) running.show()
    } catch (err) {
      log.error('start failed', err)
      dialog.showErrorBox('Farscreen could not start', `${errorMessage(err)}\n\nDetails are in ${logFile}`)
      app.exit(1)
    }
  })
}

main()
