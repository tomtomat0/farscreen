/** Entry of the phone remote page served at /remote. */
import { render } from 'preact'
import { App } from './app.tsx'
import { RemoteController } from './controller.ts'
import type { SocketLike } from './link.ts'
import { keyStore, phoneName, readHashKey } from './pairing.ts'
import type { StorageLike } from './pairing.ts'

const RELOAD_STORAGE = 'farscreen.remote.reloadedAt'
const RELOAD_GUARD_MS = 30_000

function storage(kind: 'localStorage' | 'sessionStorage'): StorageLike | null {
  try {
    return window[kind]
  } catch {
    return null
  }
}

/** Reloads once; a second request within the guard time would be a loop, so it is refused. */
function reloadOnce(): boolean {
  const session = storage('sessionStorage')
  const now = Date.now()
  try {
    const last = Number(session?.getItem(RELOAD_STORAGE) ?? 0)
    if (Number.isFinite(last) && now - last < RELOAD_GUARD_MS) return false
    session?.setItem(RELOAD_STORAGE, String(now))
  } catch {
    // without storage the guard cannot work: let the person reload by hand
    return false
  }
  location.reload()
  return true
}

/** The key from the QR code; removed from the address bar so it is not bookmarked or shared. */
function takeHashKey(): string | null {
  const key = readHashKey(location.hash)
  if (location.hash) {
    try {
      history.replaceState(null, '', location.pathname + location.search)
    } catch {
      // old browsers: the fragment stays
    }
  }
  return key
}

/** 100vh is wrong on phones with collapsing toolbars; the CSS uses --vh instead. */
function trackViewport(): void {
  const set = (): void => document.documentElement.style.setProperty('--vh', `${window.innerHeight / 100}px`)
  set()
  window.addEventListener('resize', set)
  window.addEventListener('orientationchange', set)
}

function main(): void {
  trackViewport()
  const ctl = new RemoteController({
    url: `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws`,
    socket: url => new WebSocket(url) as unknown as SocketLike,
    keys: keyStore(storage('localStorage')),
    hashKey: takeHashKey(),
    name: phoneName(navigator.userAgent),
    reload: reloadOnce,
  })
  window.addEventListener('online', () => ctl.wake())
  // Opening the QR link again in the same tab changes only the fragment: no reload happens.
  window.addEventListener('hashchange', () => {
    const key = takeHashKey()
    if (key) ctl.pairWithKey(key)
  })
  // Phones freeze background pages and their sockets often die silently: after a long absence
  // connect afresh instead of waiting for the silence watchdog.
  let hiddenAt = 0
  document.addEventListener('visibilitychange', () => {
    const visible = document.visibilityState === 'visible'
    if (!visible) hiddenAt = Date.now()
    ctl.setVisible(visible)
    if (visible && hiddenAt > 0 && Date.now() - hiddenAt > 15_000) ctl.refresh()
  })
  window.addEventListener('pageshow', e => {
    if (e.persisted) ctl.refresh()
  })
  const root = document.getElementById('app')
  if (!root) return
  root.textContent = ''
  render(<App ctl={ctl} />, root)
  ctl.start()
}

main()
