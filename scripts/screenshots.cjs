// Renders Farscreen's windows with their demo data (src/ui/mock.ts) into the README screenshots.
// Run with `npm run screenshots`, which builds the UI with --dev first.
const { app, BrowserWindow, nativeTheme } = require('electron')
const { join } = require('node:path')
const { writeFileSync, mkdirSync } = require('node:fs')

const root = join(__dirname, '..')
const uiDir = join(root, 'dist', 'ui')
const outDir = join(root, 'docs', 'images')
app.commandLine.appendSwitch('force-device-scale-factor', '2')
app.on('window-all-closed', () => {})

const SHOTS = [
  { name: 'panel-sending-dark', query: { window: 'panel', scene: 'sending', theme: 'dark' }, width: 400, height: 640 },
  { name: 'panel-devices', query: { window: 'panel', scene: 'idle', theme: 'light' }, width: 400, height: 640 },
  { name: 'panel-media-dark', query: { window: 'panel', scene: 'media', theme: 'dark' }, width: 400, height: 640 },
  { name: 'settings-picture', query: { window: 'settings', section: 'picture', theme: 'light' }, width: 820, height: 640 },
  { name: 'settings-remote-dark', query: { window: 'settings', section: 'remote', theme: 'dark' }, width: 820, height: 640 },
]

app.whenReady().then(async () => {
  mkdirSync(outDir, { recursive: true })
  for (const shot of SHOTS) {
    nativeTheme.themeSource = shot.query.theme
    const win = new BrowserWindow({ show: false, width: shot.width, height: shot.height, useContentSize: true, backgroundColor: shot.query.theme === 'dark' ? '#111827' : '#ffffff' })
    for (let attempt = 1; ; attempt++) {
      try {
        await win.loadFile(join(uiDir, 'index.html'), { query: shot.query })
        break
      } catch (err) {
        console.log(shot.name, 'load failed, attempt', attempt, err.message.slice(0, 60))
        if (attempt === 4) throw err
        await new Promise(r => setTimeout(r, 500))
      }
    }
    await new Promise(r => setTimeout(r, 1500))
    const image = await win.webContents.capturePage()
    writeFileSync(join(outDir, `${shot.name}.png`), image.toPNG())
    console.log(shot.name, image.getSize())
    win.destroy()
  }
  app.quit()
})
