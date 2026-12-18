/** Desktop shell: windows, tray, shortcuts, notifications, start at sign-in and the commands it owns. */
import { app, dialog, globalShortcut, nativeTheme, Notification, powerSaveBlocker, shell } from 'electron'
import type { OpenDialogOptions } from 'electron'
import { execFile } from 'node:child_process'
import { join } from 'node:path'
import type { CommandOrigin, CommandResult } from '../../shared/commands.ts'
import { FarscreenError } from '../../shared/model.ts'
import type { Settings } from '../../shared/model.ts'
import type { HttpService, SessionManager } from '../core/types.ts'
import type { BaseDeps } from '../core/wiring.ts'
import { KeepAwake, loginArgs, savePinned } from './helpers.ts'
import { rejectedKeys } from './settings.ts'
import { ToastFeed } from './toasts.ts'
import { TrayIcon } from './tray.ts'
import { allowedExternalUrl } from './trust.ts'
import { UiWindows } from './windows.ts'

export const APP_USER_MODEL_ID = 'app.farscreen.desktop'

const VIDEO = ['mp4', 'm4v', 'mov', 'mkv', 'webm', 'avi', 'ts', 'm2ts', 'mts', 'mpg', 'mpeg', 'wmv', 'flv', 'ogv', '3gp']
const AUDIO = ['mp3', 'm4a', 'aac', 'flac', 'wav', 'ogg', 'oga', 'opus', 'wma', 'aiff', 'aif', 'ac3']
const IMAGE = ['jpg', 'jpeg', 'png', 'gif', 'webp', 'bmp', 'avif']
const PINNED_KEY = 'panelPinned'

export interface ShellDeps extends BaseDeps {
  http: HttpService
  sessions: SessionManager
  onPanelVisible(visible: boolean): void
  onSettingsOpened(): void
}

export class DesktopShell {
  private readonly deps: ShellDeps
  private readonly windows: UiWindows
  private readonly tray: TrayIcon
  private readonly toasts = new ToastFeed()
  private readonly awake = new KeepAwake(powerSaveBlocker)
  private readonly shown = new Set<Notification>()
  private readonly cleanup: Array<() => void> = []

  constructor(deps: ShellDeps) {
    this.deps = deps
    const { app: info, log, state, bus, store } = deps
    this.tray = new TrayIcon({
      distDir: info.distDir,
      snapshot: () => state.snapshot(),
      execute: command => {
        void bus.execute(command, 'tray').then(result => {
          if (!result.ok && result.errorCode !== 'cancelled') deps.notices.add('error', result.error ?? 'That did not work.')
        })
      },
      openPanel: () => this.windows.showPanel(),
      togglePanel: () => this.windows.togglePanel(),
    })
    this.windows = new UiWindows({
      distDir: info.distDir,
      dev: info.dev,
      log,
      state,
      bus,
      trayBounds: () => this.tray.bounds(),
      pinned: store.getValue<unknown>(PINNED_KEY, false) === true,
      onPinned: savePinned(store, state, PINNED_KEY),
      onPanelVisible: deps.onPanelVisible,
      onSessionEnd: () => store.flush(),
    })
    state.provide('panelPinned', () => this.windows.pinned)
    this.registerCommands()
  }

  start(): void {
    const { store, state, sessions, log } = this.deps
    nativeTheme.themeSource = store.settings.theme
    this.windows.start()
    try {
      this.tray.start()
    } catch (err) {
      // Without a tray icon there is no way back to a hidden panel, so keep it open (this run only:
      // the next start may well have a tray again, and the user's own choice must survive).
      log.error('could not create the tray icon', err)
      this.windows.setPinned(true, false)
      this.windows.showPanel()
    }
    if (store.settings.showNotifications) this.registerNotificationIdentity()
    this.readLoginItem()
    this.applyShortcuts(store.settings)
    this.cleanup.push(
      store.on('settings', (settings, changed) => this.applySettings(settings, changed)),
      sessions.on('change', () => this.awake.update(sessions.list(), store.settings)),
      state.on('state', snapshot => {
        this.tray.update(snapshot)
        for (const toast of this.toasts.next(snapshot, this.windows.panelVisible)) this.notify(toast.title, toast.body)
      }),
    )
  }

  showPanel(): void {
    this.windows.showPanel()
  }

  /** See UiWindows.withSystemPrompt. */
  withSystemPrompt<T>(work: () => Promise<T>): Promise<T> {
    return this.windows.withSystemPrompt(work)
  }

  dispose(): void {
    for (const fn of this.cleanup.splice(0)) fn()
    globalShortcut.unregisterAll()
    this.awake.dispose()
    this.windows.dispose()
    this.tray.dispose()
  }

  private registerCommands(): void {
    const { bus, store, notices, http } = this.deps
    bus.register('settings.update', ({ patch }) => {
      const rejected = rejectedKeys(patch)
      if (rejected.includes('panelShortcut') || rejected.includes('stopShortcut')) {
        throw new FarscreenError('invalid', 'Use Ctrl or Alt together with another key for a shortcut.')
      }
      if (rejected.includes('serverPort')) throw new FarscreenError('invalid', 'Use a port between 1024 and 65535, or 0 for automatic.')
      if (rejected.length > 0) throw new FarscreenError('invalid', 'That setting has a value Farscreen cannot use.')
      store.updateSettings(patch)
    })
    bus.register('settings.reset', () => store.resetSettings())
    bus.register('notice.dismiss', ({ noticeId }) => notices.dismiss(noticeId))
    bus.register('media.browse', (_command, origin) => this.browse(origin))
    bus.register('app.openSettings', ({ section }) => {
      this.windows.openSettings(typeof section === 'string' ? section : undefined)
      this.deps.onSettingsOpened()
    })
    bus.register('app.openReceiverPage', async () => {
      if (http.port === 0) throw new FarscreenError('internal', 'The receiver page is not running. Check the port in Settings, Network.')
      await shell.openExternal(`${http.baseUrlFor(null)}/`)
    })
    bus.register('app.openExternal', async ({ url }) => {
      const allowed = allowedExternalUrl(url)
      if (!allowed) throw new FarscreenError('invalid', 'Farscreen does not open this link.')
      await shell.openExternal(allowed)
    })
    bus.register('app.hidePanel', () => this.windows.hidePanel())
    bus.register('app.setPanelPinned', ({ pinned }) => this.windows.setPinned(pinned === true))
    // Deferred so the window that asked still gets its answer.
    bus.register('app.quit', () => void setTimeout(() => app.quit(), 0))
  }

  private async browse(origin: CommandOrigin): Promise<CommandResult> {
    const kind = origin === 'panel' || origin === 'settings' ? origin : null
    const options: OpenDialogOptions = {
      title: 'Choose files to send',
      properties: ['openFile', 'multiSelections'],
      filters: [
        { name: 'Video, music and pictures', extensions: [...VIDEO, ...AUDIO, ...IMAGE] },
        { name: 'Video', extensions: VIDEO },
        { name: 'Music', extensions: AUDIO },
        { name: 'Pictures', extensions: IMAGE },
        { name: 'All files', extensions: ['*'] },
      ],
    }
    const result = await this.windows.withDialog(kind, parent =>
      parent ? dialog.showOpenDialog(parent, options) : dialog.showOpenDialog(options),
    )
    if (result.canceled || result.filePaths.length === 0) throw new FarscreenError('cancelled', 'No files were chosen.')
    const added = await this.deps.bus.execute({ type: 'media.add', paths: result.filePaths }, 'internal')
    if (added.ok && origin === 'tray') {
      await this.deps.bus.execute({ type: 'source.select', source: { kind: 'media' } }, 'internal')
      this.windows.showPanel()
    }
    return added
  }

  private applySettings(settings: Settings, changed: Array<keyof Settings>): void {
    if (changed.includes('theme')) nativeTheme.themeSource = settings.theme
    if (changed.includes('panelShortcut') || changed.includes('stopShortcut')) this.applyShortcuts(settings)
    if (changed.includes('launchAtLogin')) this.writeLoginItem(settings.launchAtLogin)
    if (changed.includes('keepAwake')) this.awake.update(this.deps.sessions.list(), settings)
    if (changed.includes('showNotifications') && settings.showNotifications) this.registerNotificationIdentity()
    this.deps.state.invalidate()
  }

  private applyShortcuts(settings: Settings): void {
    globalShortcut.unregisterAll()
    const bind = (accelerator: string, what: string, run: () => void): void => {
      if (!accelerator) return
      let ok = false
      try {
        ok = globalShortcut.register(accelerator, run)
      } catch (err) {
        this.deps.log.warn(`shortcut ${accelerator} was refused`, err)
      }
      if (ok) return
      const shown = accelerator.replace('CommandOrControl', 'Ctrl')
      this.deps.notices.add('warning', `Another app already uses ${shown}. Pick a different shortcut to ${what} in Settings.`)
    }
    bind(settings.panelShortcut, 'open Farscreen', () => this.windows.togglePanel())
    bind(settings.stopShortcut, 'stop sending', () => void this.deps.bus.execute({ type: 'sessions.stopAll' }, 'internal'))
  }

  // -- start at sign-in ---------------------------------------------------------------------------

  private loginItem(): { path: string; args: string[] } {
    return { path: process.execPath, args: loginArgs(app.isPackaged, this.deps.app.rootDir) }
  }

  private writeLoginItem(on: boolean): void {
    try {
      app.setLoginItemSettings({ ...this.loginItem(), openAtLogin: on, enabled: on, name: 'Farscreen' })
    } catch (err) {
      this.deps.log.warn('could not change the sign-in entry', err)
      this.deps.notices.add('warning', 'Windows did not let Farscreen change whether it starts at sign-in.')
    }
  }

  /** People can switch start-up apps off in Windows itself; show that instead of undoing it. */
  private readLoginItem(): void {
    const { store } = this.deps
    if (!store.settings.launchAtLogin || process.platform !== 'win32') return
    const actual = app.getLoginItemSettings(this.loginItem())
    if (!actual.openAtLogin || !actual.executableWillLaunchAtLogin) store.updateSettings({ launchAtLogin: false })
  }

  // -- notifications ------------------------------------------------------------------------------

  /** Without an installer, Windows takes the name and picture of notifications from this per-user key. */
  private registerNotificationIdentity(): void {
    if (process.platform !== 'win32' || app.isPackaged) return
    const key = `HKCU\\Software\\Classes\\AppUserModelId\\${APP_USER_MODEL_ID}`
    const values: Array<[string, string]> = [
      ['DisplayName', 'Farscreen'],
      ['IconUri', join(this.deps.app.distDir, 'assets', 'icon.png')],
    ]
    for (const [name, data] of values) {
      execFile('reg.exe', ['add', key, '/v', name, '/t', 'REG_SZ', '/d', data, '/f'], { windowsHide: true, timeout: 5000 }, err => {
        if (err) this.deps.log.debug('could not register the notification name', err)
      })
    }
  }

  private notify(title: string, body: string): void {
    if (!this.deps.store.settings.showNotifications || !Notification.isSupported()) return
    const n = new Notification({ title, body, icon: join(this.deps.app.distDir, 'assets', 'icon.png'), silent: true })
    this.shown.add(n) // keeps the object, and with it the click handler, alive until the toast is gone
    const forget = (): void => void this.shown.delete(n)
    n.on('click', () => {
      forget()
      this.windows.showPanel()
    })
    n.on('close', forget)
    n.on('failed', (_event, error) => {
      forget()
      this.deps.log.debug(`notification failed: ${error}`)
    })
    n.show()
  }
}
