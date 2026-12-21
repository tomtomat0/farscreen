/**
 * Updates from GitHub releases (electron-updater, installed copies on Windows only).
 *
 * New versions download in the background. A downloaded update is installed when Farscreen quits,
 * or at once with "Restart to update". Installing always happens after Farscreen's own orderly
 * shutdown (main.ts calls `finishQuit`), never from electron-updater's own quit hook, because
 * main.ts ends the process with app.exit(), which skips the 'quit' event that hook listens for.
 */
import type { UpdateInfo } from '../../shared/model.ts'
import { errorMessage } from '../../shared/model.ts'
import type { Logger, Notices } from '../core/types.ts'
import type { Store } from '../core/types.ts'

/** The part of electron-updater's AppUpdater that Farscreen uses. */
export interface UpdaterBackend {
  autoDownload: boolean
  autoInstallOnAppQuit: boolean
  allowPrerelease: boolean
  /** Only for web installers, which Farscreen does not build. */
  disableWebInstaller: boolean
  logger: unknown
  checkForUpdates(): Promise<unknown>
  /** Starts the downloaded installer. Synchronous; returns false when there is nothing to install. */
  install(isSilent: boolean, isForceRunAfter: boolean): boolean
  on(event: 'checking-for-update', listener: () => void): unknown
  on(event: 'update-available', listener: (info: { version: string }) => void): unknown
  on(event: 'update-not-available', listener: (info: { version: string }) => void): unknown
  on(event: 'download-progress', listener: (progress: { percent: number }) => void): unknown
  on(event: 'update-downloaded', listener: (info: { version: string }) => void): unknown
  on(event: 'error', listener: (err: Error) => void): unknown
}

export interface UpdaterDeps {
  log: Logger
  store: Store
  notices: Notices
  /** Called after every change of `info`. */
  onChange(): void
  /** The running version, e.g. 0.1.0-alpha.1. */
  version: string
  /** Null when this copy cannot update itself (not installed, or not Windows). */
  backend: UpdaterBackend | null
  /** Asks the app to quit; main.ts then calls `finishQuit`. */
  quit(): void
  firstCheckMs?: number
  intervalMs?: number
}

export interface Updater {
  readonly info: UpdateInfo
  /** Checks now. `manual` checks also report "no update" and failures to the user. */
  check(manual: boolean): Promise<void>
  /** Quits and installs the downloaded update, then opens Farscreen again. */
  restartToUpdate(): void
  /**
   * Called by main.ts once Farscreen has shut down. Starts the installer when an update is ready.
   * Returns true when it did; the caller still ends the process.
   */
  finishQuit(): boolean
  dispose(): void
}

export const FIRST_CHECK_MS = 30_000
export const CHECK_INTERVAL_MS = 4 * 60 * 60_000

export function createUpdater(deps: UpdaterDeps): Updater {
  const { log, store, notices, backend } = deps
  let info: UpdateInfo = backend ? { status: 'idle' } : { status: 'unavailable' }
  let manualPending = false
  let relaunch = false
  let disposed = false
  const timers: Array<ReturnType<typeof setTimeout>> = []
  let offSettings: (() => void) | undefined

  const set = (next: UpdateInfo): void => {
    info = next
    deps.onChange()
  }

  if (backend) {
    backend.autoDownload = true
    backend.autoInstallOnAppQuit = false
    backend.disableWebInstaller = true
    // Alpha and beta builds follow pre-releases; stable builds only stable releases.
    backend.allowPrerelease = deps.version.includes('-')
    backend.logger = {
      info: (m: unknown) => log.debug(`[update] ${String(m)}`),
      warn: (m: unknown) => log.warn(`[update] ${String(m)}`),
      error: (m: unknown) => log.warn(`[update] ${String(m)}`),
      debug: (m: unknown) => log.debug(`[update] ${String(m)}`),
    }
    backend.on('checking-for-update', () => {
      if (info.status !== 'ready' && info.status !== 'downloading') set({ ...info, status: 'checking', error: undefined })
    })
    backend.on('update-not-available', () => {
      set({ status: 'idle', checkedAt: Date.now() })
      if (manualPending) notices.add('info', `Farscreen ${deps.version} is the newest version.`)
      manualPending = false
    })
    backend.on('update-available', ({ version }) => {
      log.info(`[update] downloading Farscreen ${version}`)
      set({ status: 'downloading', version, percent: 0, checkedAt: Date.now() })
    })
    backend.on('download-progress', ({ percent }) => {
      if (info.status !== 'downloading') return
      const rounded = Math.floor(percent)
      if (rounded !== info.percent) set({ ...info, percent: rounded })
    })
    backend.on('update-downloaded', ({ version }) => {
      log.info(`[update] Farscreen ${version} is ready to install`)
      manualPending = false
      set({ status: 'ready', version, checkedAt: Date.now() })
    })
    backend.on('error', err => {
      log.warn(`[update] ${errorMessage(err)}`)
      // An update that is already downloaded stays installable.
      if (info.status === 'ready') return
      set({ status: 'error', error: 'Farscreen could not check for updates. Check the internet connection and try again.', checkedAt: Date.now() })
      if (manualPending) notices.add('warning', 'Farscreen could not check for updates. Check the internet connection and try again.')
      manualPending = false
    })
  }

  const check = async (manual: boolean): Promise<void> => {
    if (!backend || disposed) return
    if (info.status === 'ready' || info.status === 'downloading' || info.status === 'checking') return
    manualPending ||= manual
    try {
      await backend.checkForUpdates()
    } catch {
      // Reported through the 'error' event.
    }
  }

  if (backend) {
    const automatic = (): void => {
      if (store.settings.autoUpdate) void check(false)
    }
    const first = setTimeout(automatic, deps.firstCheckMs ?? FIRST_CHECK_MS)
    const every = setInterval(automatic, deps.intervalMs ?? CHECK_INTERVAL_MS)
    first.unref?.()
    every.unref?.()
    timers.push(first, every)
    // Turning automatic updates on checks soon, instead of at the next interval.
    offSettings = store.on('settings', (_settings, changed) => {
      if (!changed.includes('autoUpdate') || !store.settings.autoUpdate) return
      const soon = setTimeout(automatic, deps.firstCheckMs ?? FIRST_CHECK_MS)
      soon.unref?.()
      timers.push(soon)
    })
  }

  return {
    get info() {
      return { ...info }
    },
    check,
    restartToUpdate() {
      if (info.status !== 'ready') return
      relaunch = true
      deps.quit()
    },
    finishQuit() {
      if (!backend || info.status !== 'ready') return false
      try {
        const started = backend.install(true, relaunch)
        if (started) log.info(`[update] installing Farscreen ${info.version}${relaunch ? ', then opening it again' : ''}`)
        return started
      } catch (err) {
        log.warn(`[update] could not start the installer: ${errorMessage(err)}`)
        return false
      }
    },
    dispose() {
      disposed = true
      offSettings?.()
      for (const t of timers) clearTimeout(t)
    },
  }
}
