// Runs inside Electron 45 with --user-data-dir. Modes:
//   --mode=make --repo=<farscreen>          writes farscreen.json with the real JsonStore and safeStorage
//   --mode=read --repo=<farscreen> --ids=a,b prints what the real JsonStore reads from farscreen.json
//   --mode=lock --hold=<ms>                  prints whether the single-instance lock was granted
const { app, safeStorage } = require('electron')
// store.ts loads safeStorage through require, which an ES module only finds as a global.
globalThis.require = require
const { pathToFileURL } = require('node:url')
const path = require('node:path')
const arg = name => (process.argv.find(a => a.startsWith(`--${name}=`)) || '').slice(name.length + 3)
const out = obj => process.stdout.write(`${JSON.stringify(obj)}\n`)
const log = { debug() {}, info() {}, warn() {}, error() {}, child() { return log } }

app.whenReady().then(async () => {
  try {
    const mode = arg('mode')
    if (mode === 'lock') {
      const got = app.requestSingleInstanceLock()
      out({ lock: got })
      if (got) await new Promise(r => setTimeout(r, Number(arg('hold') || 0)))
      return app.quit()
    }
    const url = pathToFileURL(path.join(arg('repo'), 'src/main/shell/store.ts')).href
    const { createStore } = await import(url)
    const store = createStore({ userDataDir: app.getPath('userData'), log, defaultDeviceName: 'Desk' })
    if (mode === 'make') {
      store.updateSettings({ quality: 'sharp', deviceName: 'Studio', underscanPercent: 2.5, serverPort: 4811, remoteEnabled: false, panelShortcut: 'Alt+F9', theme: 'dark' })
      store.setCredential('airplay:AA:BB', { password: 'hunter2 ünïcode', pairing: { ltsk: 'c2VjcmV0LWx0c2s=', ltpk: 'cHVibGlj' } })
      store.setCredential('raop:CC', { password: 'speaker-pw' })
      store.setCredential('remote.pairing', { password: 'k'.repeat(43) })
      store.setPinned([{ address: '192.168.1.50', receivers: [{ id: 'dlna:uuid-1', family: 'dlna', name: 'Living room TV', kind: 'tv', model: 'X1', host: '192.168.1.50', port: 1400, capabilities: { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds' }, auth: 'none', paired: false, source: 'manual', online: true, lastSeen: 1766000000123, meta: { location: 'http://192.168.1.50:1400/desc.xml' } }] }, { address: 'tv.local', receivers: [] }])
      store.setValue('launchedBefore', true)
      store.setValue('airplay.senderId', 'A1B2C3D4E5F6')
      store.setValue('nested', { list: [1, 2.5, 'x', null, true, { deep: {} }], 'ünï': 'cödé' })
      store.flush()
      out({ made: true, safeStorage: safeStorage.isEncryptionAvailable() })
    } else if (mode === 'read') {
      const ids = arg('ids') ? arg('ids').split(',') : []
      out({ settings: store.settings, credentials: Object.fromEntries(ids.map(id => [id, store.getCredential(id)])), pinned: store.getPinned(), values: { launchedBefore: store.getValue('launchedBefore', null), nested: store.getValue('nested', null), fromRust: store.getValue('fromRust', null) } })
    }
  } catch (err) {
    out({ error: String(err && err.stack || err) })
  }
  app.quit()
})
