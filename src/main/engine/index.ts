/** Electron side of the engine client: the hidden capture window, its session and its IPC. */
import { BrowserWindow, screen, session } from 'electron'
import type { IpcMainEvent, IpcMainInvokeEvent, Session } from 'electron'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { ENGINE_CHANNELS } from '../../shared/engine.ts'
import type { CaptureTarget, EncodedChunkMeta, EngineEvent, PcmBlockMeta, RecorderChunkMeta } from '../../shared/engine.ts'
import type { Logger } from '../core/types.ts'
import type { CreateEngineClient } from '../core/wiring.ts'
import { EngineClientCore } from './client.ts'
import type { EnginePort, EnginePortEvents } from './client.ts'
import { isDisplayGone } from './display-ids.ts'
import { isInsideDir, isSameFile } from './file-urls.ts'

const PARTITION = 'farscreen-engine' // in memory, shared with nothing else
const ALLOWED_PERMISSIONS = new Set(['display-capture', 'media', 'speaker-selection'])
const TARGET_TTL_MS = 10_000

export const createEngineClient: CreateEngineClient = ({ app, log: rootLog }) => {
  const log = rootLog.child('engine')
  const client: EngineClientCore = new EngineClientCore(
    events => openWindow(app.distDir, log, events, sourceId => client.pinnedDisplays(sourceId)),
    log,
  )
  return client
}

function openWindow(
  distDir: string, log: Logger, events: EnginePortEvents, pinnedDisplays: (sourceId: string) => string[],
): EnginePort {
  const pageFile = join(distDir, 'capture', 'capture.html')
  const pageUrl = pathToFileURL(pageFile).href
  const captureRoot = new URL('.', pageUrl).href

  let next: { target: CaptureTarget; at: number } | null = null
  const ses = session.fromPartition(PARTITION)
  configureSession(ses, captureRoot, () => {
    const entry = next
    next = null
    return entry && Date.now() - entry.at < TARGET_TTL_MS ? entry.target : null
  })

  const win = new BrowserWindow({
    show: false,
    width: 320,
    height: 200,
    skipTaskbar: true,
    focusable: false,
    title: 'Farscreen capture engine',
    webPreferences: {
      session: ses,
      preload: join(distDir, 'preload', 'capture.cjs'),
      sandbox: true,
      contextIsolation: true,
      nodeIntegration: false,
      backgroundThrottling: false, // timers must run at full speed although the window is hidden
      autoplayPolicy: 'no-user-gesture-required',
      spellcheck: false,
    },
  })
  const { webContents } = win
  let gone = false
  const lost = (reason: string): void => {
    if (gone) return
    gone = true
    events.onGone(reason)
  }

  webContents.setWindowOpenHandler(() => ({ action: 'deny' }))
  webContents.on('will-navigate', event => event.preventDefault())
  webContents.on('render-process-gone', (_event, details) => lost(`process gone (${details.reason})`))
  webContents.on('did-fail-load', (_event, code, description, _url, isMainFrame) => {
    if (isMainFrame) lost(`page failed to load (${code} ${description})`)
  })
  let navigated = false
  webContents.on('did-start-navigation', details => {
    if (!details.isMainFrame || details.isSameDocument) return
    if (navigated) lost('reloaded')
    navigated = true
  })
  win.on('unresponsive', () => lost('unresponsive'))
  win.on('closed', () => lost('window closed'))

  // Listening on this webContents alone already excludes other windows; also insist on our own
  // page in the top frame.
  const trusted = (event: IpcMainEvent | IpcMainInvokeEvent): boolean => {
    if (gone) return false
    const frame = event.senderFrame
    const ok = frame !== null && frame.parent === null && isSameFile(frame.url, pageUrl)
    if (!ok) log.warn(`ignored an engine message from ${frame?.url ?? 'a closed frame'}`)
    return ok
  }
  const { ipc } = webContents
  ipc.on(ENGINE_CHANNELS.event, (event, message: EngineEvent) => {
    if (trusted(event)) events.onEvent(message)
  })
  ipc.on(ENGINE_CHANNELS.chunk, (event, id: string, meta: RecorderChunkMeta, data: Uint8Array) => {
    if (trusted(event)) events.onChunk(id, meta, data)
  })
  ipc.on(ENGINE_CHANNELS.pcm, (event, id: string, meta: PcmBlockMeta, data: Uint8Array) => {
    if (trusted(event)) events.onPcm(id, meta, data)
  })
  ipc.on(ENGINE_CHANNELS.encoded, (event, id: string, meta: EncodedChunkMeta, data: Uint8Array) => {
    if (trusted(event)) events.onEncoded?.(id, meta, data)
  })
  ipc.handle(ENGINE_CHANNELS.prepareCapture, (event, target: CaptureTarget) => {
    if (!trusted(event)) throw new Error('not allowed')
    if (target.sourceId !== null) {
      if (!/^(screen|window):\d+:\d+$/.test(target.sourceId)) throw new Error('invalid source')
      const attached = screen.getAllDisplays().map(d => String(d.id))
      if (isDisplayGone(target.sourceId, attached, pinnedDisplays(target.sourceId))) throw new Error('display is gone')
    }
    next = { target, at: Date.now() }
  })

  void win.loadFile(pageFile).catch(err => lost(`page failed to load (${String(err)})`))

  return {
    post(request) {
      if (!gone && !win.isDestroyed()) webContents.send(ENGINE_CHANNELS.request, request)
    },
    destroy() {
      gone = true
      if (!win.isDestroyed()) win.destroy()
    },
  }
}

/** The partition outlives an engine window, so a new window simply replaces every handler. */
function configureSession(ses: Session, captureRoot: string, takeTarget: () => CaptureTarget | null): void {
  ses.setPermissionRequestHandler((_contents, permission, callback) => callback(ALLOWED_PERMISSIONS.has(permission)))
  ses.setPermissionCheckHandler((_contents, permission) => ALLOWED_PERMISSIONS.has(permission))
  ses.setDisplayMediaRequestHandler((_request, callback) => {
    const target = takeTarget()
    // An empty answer makes getDisplayMedia fail, which is right for a call nobody announced.
    if (!target) return callback({})
    const { sourceId, audio } = target
    callback({
      ...(sourceId !== null ? { video: { id: sourceId, name: sourceId } } : {}),
      ...(audio !== 'none' ? { audio: audio === 'loopback-muted' ? 'loopbackWithMute' : 'loopback' } : {}),
    })
  })

  // The page needs its own files, and media from our server on loopback. Nothing else.
  const isMedia = (url: string): boolean => /^http:\/\/127\.0\.0\.1(:\d+)?\//.test(url)
  ses.webRequest.onBeforeRequest((details, callback) => {
    const { url } = details
    callback({ cancel: !(isInsideDir(url, captureRoot) || /^(blob|data|devtools):/.test(url) || isMedia(url)) })
  })
  // Reading the pictures and sound of a played file requires CORS approval; it is our own server.
  ses.webRequest.onHeadersReceived((details, callback) => {
    if (!isMedia(details.url)) return callback({})
    const responseHeaders = { ...details.responseHeaders }
    for (const name of Object.keys(responseHeaders)) {
      if (name.toLowerCase() === 'access-control-allow-origin') delete responseHeaders[name]
    }
    callback({ responseHeaders: { ...responseHeaders, 'Access-Control-Allow-Origin': ['*'] } })
  })
}
