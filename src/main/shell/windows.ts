/** The tray panel and the settings window, plus the IPC between them and the command bus. */
import { BrowserWindow, ipcMain, nativeTheme, screen, session } from 'electron'
import type { IpcMainInvokeEvent, Rectangle, WebContents, WebPreferences } from 'electron'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { UI_CHANNELS } from '../../shared/ipc.ts'
import type { UiSignal, WindowKind } from '../../shared/ipc.ts'
import type { Command, CommandResult } from '../../shared/commands.ts'
import type { AppState } from '../../shared/model.ts'
import type { CommandBus, Logger, StateHub } from '../core/types.ts'
import { contains, panelBounds } from './placement.ts'
import { isOwnPage } from './trust.ts'

const PANEL_SIZE = { width: 400, height: 640 }
/** A click on the tray icon first blurs (hides) the open panel; that click must not reopen it. */
const REOPEN_GUARD_MS = 300
const PARTITION = 'farscreen-ui'

export interface UiWindowsOptions {
  distDir: string
  dev: boolean
  log: Logger
  state: StateHub
  bus: CommandBus
  trayBounds(): Rectangle | null
  pinned: boolean
  /** `remember` is false when the pin is for this run only. */
  onPinned(pinned: boolean, remember: boolean): void
  onPanelVisible(visible: boolean): void
  /** Windows is shutting down or signing out: there is no time for the normal quit path. */
  onSessionEnd(): void
}

const background = (): string => (nativeTheme.shouldUseDarkColors ? '#141a3a' : '#eceef8')

export class UiWindows {
  private readonly options: UiWindowsOptions
  private readonly log: Logger
  private readonly pagePath: string
  private readonly pageUrl: string
  private panel: BrowserWindow | null = null
  private panelReady = false
  private showWhenReady = false
  private settings: BrowserWindow | null = null
  private dialogs = 0
  private hiddenByBlurAt = 0
  private isPinned: boolean
  /** Where the user dragged the pinned panel; it opens there again. */
  private moved = false
  private quitting = false
  private readonly cleanup: Array<() => void> = []

  constructor(options: UiWindowsOptions) {
    this.options = options
    this.log = options.log.child('windows')
    this.pagePath = join(options.distDir, 'ui', 'index.html')
    this.pageUrl = pathToFileURL(this.pagePath).href
    this.isPinned = options.pinned
  }

  start(): void {
    // A session of their own, so locking it down cannot affect the capture window.
    const ui = session.fromPartition(PARTITION)
    const allowed = new Set(['clipboard-sanitized-write'])
    ui.setPermissionRequestHandler((_wc, permission, callback) => callback(allowed.has(permission)))
    ui.setPermissionCheckHandler((_wc, permission) => allowed.has(permission))
    ui.on('will-download', event => event.preventDefault())

    ipcMain.handle(UI_CHANNELS.getState, event => {
      if (!this.senderKind(event)) throw new Error('Not allowed.')
      return this.options.state.snapshot()
    })
    ipcMain.handle(UI_CHANNELS.command, (event, command: Command): Promise<CommandResult> | CommandResult => {
      const origin = this.senderKind(event)
      if (!origin) {
        this.log.warn('ignored a command from an unknown page', event.senderFrame?.url)
        return { ok: false, error: 'Not allowed.', errorCode: 'invalid' }
      }
      return this.options.bus.execute(command, origin)
    })

    const recolour = (): void => {
      for (const w of [this.panel, this.settings]) if (w && !w.isDestroyed()) w.setBackgroundColor(background())
    }
    const replace = (): void => {
      if (this.panelVisible && !this.moved) this.place()
    }
    nativeTheme.on('updated', recolour)
    screen.on('display-metrics-changed', replace)
    screen.on('display-removed', replace)
    this.cleanup.push(
      () => ipcMain.removeHandler(UI_CHANNELS.getState),
      () => ipcMain.removeHandler(UI_CHANNELS.command),
      () => nativeTheme.off('updated', recolour),
      () => screen.off('display-metrics-changed', replace),
      () => screen.off('display-removed', replace),
      this.options.state.on('state', state => this.broadcast(state)),
    )
    this.ensurePanel()
  }

  get panelVisible(): boolean {
    return this.panel !== null && !this.panel.isDestroyed() && this.panel.isVisible()
  }

  get pinned(): boolean {
    return this.isPinned
  }

  /** `remember: false` pins for this run only and leaves the user's saved choice alone. */
  setPinned(pinned: boolean, remember = true): void {
    this.isPinned = pinned
    if (!pinned) this.moved = false
    this.options.onPinned(pinned, remember)
  }

  togglePanel(): void {
    if (this.panelVisible) this.hidePanel()
    else if (Date.now() - this.hiddenByBlurAt > REOPEN_GUARD_MS) this.showPanel()
  }

  showPanel(): void {
    if (this.quitting) return
    const panel = this.ensurePanel()
    if (!this.panelReady) {
      this.showWhenReady = true
      return
    }
    if (!panel.isVisible()) {
      if (!this.moved || !this.onSomeDisplay(panel.getBounds())) {
        this.moved = false
        this.place()
      }
      panel.webContents.send(UI_CHANNELS.state, this.options.state.snapshot())
      panel.show()
      // Moving to a display with another scale factor resizes the window; set the bounds once more there.
      if (!this.moved) this.place()
      panel.webContents.send(UI_CHANNELS.signal, { type: 'shown' } satisfies UiSignal)
      this.options.onPanelVisible(true)
    }
    panel.focus()
  }

  hidePanel(): void {
    this.showWhenReady = false
    if (!this.panelVisible) return
    this.panel?.hide()
    this.options.onPanelVisible(false)
  }

  openSettings(section?: string): void {
    if (this.quitting) return
    const existing = this.settings
    if (existing && !existing.isDestroyed()) {
      if (existing.isMinimized()) existing.restore()
      existing.show()
      existing.focus()
      if (section) existing.webContents.send(UI_CHANNELS.signal, { type: 'section', section } satisfies UiSignal)
      return
    }
    const win = new BrowserWindow({
      width: 820,
      height: 640,
      minWidth: 620,
      minHeight: 440,
      show: false,
      title: 'Farscreen settings',
      icon: join(this.options.distDir, 'assets', 'icon.ico'),
      backgroundColor: background(),
      autoHideMenuBar: true,
      webPreferences: this.webPreferences(),
    })
    win.removeMenu()
    this.settings = win
    this.guard(win.webContents)
    win.once('ready-to-show', () => {
      if (!win.isDestroyed()) win.show()
    })
    win.on('closed', () => {
      if (this.settings === win) this.settings = null
      this.pageGone('settings')
    })
    win.webContents.on('render-process-gone', (_event, details) => {
      this.log.error(`settings page stopped: ${details.reason}`)
      if (!win.isDestroyed()) win.destroy()
    })
    this.load(win, 'settings', section)
  }

  /**
   * A page that ends without running its cleanup (window destroyed, renderer crashed) can no longer
   * say that it stopped showing the pairing code: code entry must not stay open for it.
   */
  private pageGone(origin: WindowKind): void {
    void Promise.resolve(this.options.bus.execute({ type: 'remote.setCodeEntryOpen', open: false }, origin)).catch(() => undefined)
  }

  /** Runs `show` (a system dialog) without the panel hiding itself meanwhile. */
  async withDialog<T>(origin: WindowKind | null, show: (parent: BrowserWindow | null) => Promise<T>): Promise<T> {
    const parent = origin === 'settings' ? this.settings : origin === 'panel' && this.panelVisible ? this.panel : null
    this.dialogs++
    try {
      return await show(parent && !parent.isDestroyed() ? parent : null)
    } finally {
      this.dialogs--
      if (parent && !parent.isDestroyed() && parent.isVisible()) parent.focus()
    }
  }

  /**
   * Runs `work` that brings up a system prompt of its own (the UAC prompt of an elevated helper)
   * without the panel hiding itself when the prompt takes the focus.
   */
  async withSystemPrompt<T>(work: () => Promise<T>): Promise<T> {
    // Only the panel gets the focus back, and only when it had it: a switch from Settings stays there.
    const hadFocus = this.panelVisible && this.panel?.isFocused() === true
    this.dialogs++
    try {
      return await work()
    } finally {
      this.dialogs--
      if (hadFocus && this.panelVisible) this.panel?.focus()
    }
  }

  dispose(): void {
    this.quitting = true
    for (const fn of this.cleanup.splice(0)) fn()
    for (const w of [this.panel, this.settings]) if (w && !w.isDestroyed()) w.destroy()
    this.panel = null
    this.settings = null
  }

  private ensurePanel(): BrowserWindow {
    if (this.panel && !this.panel.isDestroyed()) return this.panel
    this.panelReady = false
    const win = new BrowserWindow({
      ...PANEL_SIZE,
      show: false,
      frame: false,
      title: 'Farscreen',
      icon: join(this.options.distDir, 'assets', 'icon.ico'),
      resizable: false,
      maximizable: false,
      minimizable: false,
      fullscreenable: false,
      skipTaskbar: true,
      alwaysOnTop: true,
      backgroundColor: background(),
      webPreferences: this.webPreferences(),
    })
    this.panel = win
    this.guard(win.webContents)
    win.on('blur', () => {
      if (this.isPinned || this.dialogs > 0 || win.webContents.isDevToolsOpened()) return
      this.hiddenByBlurAt = Date.now()
      this.hidePanel()
    })
    win.on('moved', () => {
      // Also fires for our own setBounds on some systems; only a drag leaves the panel elsewhere.
      if (this.isPinned && win.isVisible() && this.draggedAway(win.getBounds())) this.moved = true
    })
    win.on('close', event => {
      if (this.quitting) return
      event.preventDefault()
      this.hidePanel()
    })
    win.on('session-end', () => this.options.onSessionEnd())
    win.webContents.on('did-finish-load', () => {
      if (this.panel !== win) return
      this.panelReady = true
      if (!this.showWhenReady) return
      this.showWhenReady = false
      this.showPanel()
    })
    win.webContents.on('render-process-gone', (_event, details) => {
      this.log.error(`panel page stopped: ${details.reason}`)
      if (this.panel !== win || this.quitting) return
      this.pageGone('panel')
      const wasVisible = this.panelVisible
      // A fresh window is created the next time the panel is opened.
      this.panel = null
      this.panelReady = false
      win.destroy()
      if (wasVisible) this.options.onPanelVisible(false)
    })
    this.load(win, 'panel')
    return win
  }

  private webPreferences(): WebPreferences {
    return {
      preload: join(this.options.distDir, 'preload', 'ui.cjs'),
      partition: PARTITION,
      sandbox: true,
      contextIsolation: true,
      nodeIntegration: false,
      webviewTag: false,
      navigateOnDragDrop: false,
      spellcheck: false,
      devTools: this.options.dev,
    }
  }

  private load(win: BrowserWindow, kind: WindowKind, section?: string): void {
    const query: Record<string, string> = { window: kind }
    if (section) query.section = section
    win.loadFile(this.pagePath, { query }).catch(err => {
      if (!win.isDestroyed()) this.log.error(`could not load the ${kind} page`, err)
    })
  }

  /** Links and new windows are already refused for every page in main.ts; these windows also keep their zoom and content. */
  private guard(contents: WebContents): void {
    contents.setWindowOpenHandler(() => ({ action: 'deny' }))
    contents.on('will-navigate', event => event.preventDefault())
    contents.on('before-input-event', (event, input) => {
      if (input.type !== 'keyDown') return
      if (this.options.dev) {
        if (input.key === 'F12') contents.toggleDevTools()
        return
      }
      const combo = input.control || input.meta
      if (input.key === 'F5' || (combo && ['r', '+', '-', '=', '0'].includes(input.key.toLowerCase()))) event.preventDefault()
    })
  }

  private senderKind(event: IpcMainInvokeEvent): WindowKind | null {
    const frame = event.senderFrame
    if (!frame || frame !== event.sender.mainFrame || !isOwnPage(frame.url, this.pageUrl)) return null
    if (this.panel && !this.panel.isDestroyed() && event.sender === this.panel.webContents) return 'panel'
    if (this.settings && !this.settings.isDestroyed() && event.sender === this.settings.webContents) return 'settings'
    return null
  }

  private broadcast(state: AppState): void {
    if (this.panelVisible && this.panelReady) this.panel?.webContents.send(UI_CHANNELS.state, state)
    if (this.settings && !this.settings.isDestroyed()) this.settings.webContents.send(UI_CHANNELS.state, state)
  }

  private target(): Rectangle {
    const tray = this.options.trayBounds()
    const usable = tray && tray.width > 0 && tray.height > 0 ? tray : null
    const display = usable ? screen.getDisplayMatching(usable) : screen.getPrimaryDisplay()
    return panelBounds(usable, display, PANEL_SIZE)
  }

  private place(): void {
    if (this.panel && !this.panel.isDestroyed()) this.panel.setBounds(this.target())
  }

  private draggedAway(b: Rectangle): boolean {
    const t = this.target()
    return Math.abs(b.x - t.x) > 4 || Math.abs(b.y - t.y) > 4
  }

  private onSomeDisplay(b: Rectangle): boolean {
    return screen.getAllDisplays().some(d => contains(d.workArea, b.x + b.width / 2, b.y + 20))
  }
}
