/** Tray icon: follows the taskbar theme, turns amber while sending, and offers a live menu. */
import { Menu, Tray, nativeTheme } from 'electron'
import type { MenuItemConstructorOptions, Rectangle } from 'electron'
import { join } from 'node:path'
import type { Command } from '../../shared/commands.ts'
import type { AppState } from '../../shared/model.ts'
import { trayMenu } from './tray-menu.ts'
import type { TrayItem } from './tray-menu.ts'
import { liveSessions, tooltip } from './wording.ts'

export interface TrayIconOptions {
  distDir: string
  snapshot(): AppState
  execute(command: Command): void
  openPanel(): void
  togglePanel(): void
}

export class TrayIcon {
  private readonly options: TrayIconOptions
  private tray: Tray | null = null
  private image = ''
  private tip = ''
  private sending = false
  private readonly onTheme = (): void => this.refreshImage()

  constructor(options: TrayIconOptions) {
    this.options = options
  }

  start(): void {
    this.image = this.pickImage()
    const tray = new Tray(this.image)
    this.tray = tray
    tray.setToolTip('Farscreen')
    tray.on('click', () => this.options.togglePanel())
    // Built when asked for, so it always shows the current devices and sessions.
    tray.on('right-click', () => {
      tray.popUpContextMenu(Menu.buildFromTemplate(trayMenu(this.options.snapshot()).map(i => this.toMenu(i))))
    })
    nativeTheme.on('updated', this.onTheme)
  }

  bounds(): Rectangle | null {
    return this.tray && !this.tray.isDestroyed() ? this.tray.getBounds() : null
  }

  update(state: AppState): void {
    if (!this.tray || this.tray.isDestroyed()) return
    this.sending = liveSessions(state.sessions).length > 0
    this.refreshImage()
    const tip = tooltip(state)
    if (tip !== this.tip) this.tray.setToolTip(tip)
    this.tip = tip
  }

  dispose(): void {
    nativeTheme.off('updated', this.onTheme)
    if (this.tray && !this.tray.isDestroyed()) this.tray.destroy()
    this.tray = null
  }

  private pickImage(): string {
    // The taskbar has its own light/dark switch, separate from the app theme.
    const glyph = nativeTheme.shouldUseDarkColorsForSystemIntegratedUI ? 'light' : 'dark'
    return join(this.options.distDir, 'assets', this.sending ? 'tray-active.ico' : `tray-${glyph}.ico`)
  }

  private refreshImage(): void {
    const image = this.pickImage()
    if (image === this.image || !this.tray || this.tray.isDestroyed()) return
    this.image = image
    this.tray.setImage(image)
  }

  private toMenu(item: TrayItem): MenuItemConstructorOptions {
    if (item.type === 'separator') return { type: 'separator' }
    const { command, open } = item
    return {
      label: item.label,
      enabled: item.enabled ?? true,
      submenu: item.submenu?.map(i => this.toMenu(i)),
      click: () => {
        if (command) this.options.execute(command)
        else if (open) this.options.openPanel()
      },
    }
  }
}
