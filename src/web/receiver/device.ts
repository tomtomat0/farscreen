/**
 * Facts about and services of the device showing this page. Runs on old TV browsers and over plain
 * http, where storage, wake lock, fullscreen and crypto.randomUUID may all be missing.
 */
import { PROBES } from '../../main/receivers/browser/formats.ts'
import type { ReceiverPageCaps } from '../../shared/web.ts'

const PREFIX = 'farscreen.'

export function remember(key: string, value: string): void {
  try {
    localStorage.setItem(PREFIX + key, value)
  } catch {
    // private mode or storage switched off: the value lasts until the page closes
  }
}

export function recall(key: string): string | null {
  try {
    return localStorage.getItem(PREFIX + key)
  } catch {
    return null
  }
}

/** Like remember(), but only for reloads of this tab. */
export function rememberForTab(key: string, value: string): void {
  try {
    sessionStorage.setItem(PREFIX + key, value)
  } catch {
    // forgotten on reload
  }
}

export function recallForTab(key: string): string | null {
  try {
    return sessionStorage.getItem(PREFIX + key)
  } catch {
    return null
  }
}

/** Random id that identifies this screen across reloads. */
export function deviceId(): string {
  const stored = recall('device')
  if (stored && /^[A-Za-z0-9_-]{16,64}$/.test(stored)) return stored
  const bytes = new Uint8Array(16)
  crypto.getRandomValues(bytes)
  let id = ''
  for (let i = 0; i < bytes.length; i++) id += ('0' + bytes[i]!.toString(16)).slice(-2)
  remember('device', id)
  return id
}

export function guessName(ua: string): string {
  if (/AFT[A-Z]|Silk/.test(ua) && /Android|Linux/.test(ua)) return 'Fire TV'
  if (/Web0S|webOS|NetCast/i.test(ua)) return 'LG TV'
  if (/Tizen/i.test(ua) && /TV/i.test(ua)) return 'Samsung TV'
  if (/BRAVIA/i.test(ua)) return 'Sony TV'
  if (/SMART-?TV|HbbTV|GoogleTV|Android TV|VIERA/i.test(ua)) return 'TV'
  if (/Xbox/i.test(ua)) return 'Xbox'
  if (/PlayStation/i.test(ua)) return 'PlayStation'
  if (/iPad/.test(ua)) return 'iPad'
  if (/iPhone/.test(ua)) return 'iPhone'
  if (/Android/.test(ua)) return /Mobile/.test(ua) ? 'Android phone' : 'Android tablet'
  const browser = /Edg\//.test(ua) ? 'Edge' : /Firefox\//.test(ua) ? 'Firefox' : /Chrome\//.test(ua) ? 'Chrome' : /Safari\//.test(ua) ? 'Safari' : 'Browser'
  const system = /Windows/.test(ua) ? 'Windows' : /Macintosh/.test(ua) ? 'Mac' : /CrOS/.test(ua) ? 'Chromebook' : /Linux/.test(ua) ? 'Linux' : ''
  return system ? `${browser} on ${system}` : 'Web browser'
}

export function readCaps(video: HTMLVideoElement): ReceiverPageCaps {
  const playable = PROBES.filter(type => {
    try {
      return video.canPlayType(type) !== ''
    } catch {
      return false
    }
  })
  const rtcVideoCodecs: string[] = []
  try {
    const codecs = RTCRtpReceiver.getCapabilities('video')?.codecs ?? []
    for (const c of codecs) {
      const mime = c.mimeType.toLowerCase()
      if (rtcVideoCodecs.indexOf(mime) < 0 && rtcVideoCodecs.length < 64) rtcVideoCodecs.push(mime)
    }
  } catch {
    // older browsers have no getCapabilities(); the offer decides
  }
  const ratio = window.devicePixelRatio || 1
  const size = (n: number): number => Math.max(0, Math.min(32768, Math.round((n || 0) * ratio)))
  return {
    webrtc: typeof RTCPeerConnection === 'function',
    mse: 'MediaSource' in window,
    rtcVideoCodecs,
    playable,
    screenWidth: size(screen.width || window.innerWidth),
    screenHeight: size(screen.height || window.innerHeight),
  }
}

// ---- fullscreen ---------------------------------------------------------------------------------

type LegacyElement = HTMLElement & { webkitRequestFullscreen?: () => void; webkitRequestFullScreen?: () => void }
type LegacyDocument = Document & { webkitFullscreenElement?: Element; webkitExitFullscreen?: () => void; webkitFullscreenEnabled?: boolean }

export function canFullscreen(): boolean {
  const el = document.documentElement as LegacyElement
  const d = document as LegacyDocument
  return (!!el.requestFullscreen && d.fullscreenEnabled !== false) || !!el.webkitRequestFullscreen || !!el.webkitRequestFullScreen
}

export function isFullscreen(): boolean {
  const d = document as LegacyDocument
  return !!(d.fullscreenElement || d.webkitFullscreenElement)
}

/** Must be called from a key press or click. */
export function enterFullscreen(): void {
  if (isFullscreen()) return
  const el = document.documentElement as LegacyElement
  try {
    if (el.requestFullscreen) quiet(el.requestFullscreen({ navigationUI: 'hide' }))
    else if (el.webkitRequestFullscreen) el.webkitRequestFullscreen()
    else if (el.webkitRequestFullScreen) el.webkitRequestFullScreen()
  } catch {
    // refused: the page simply stays as it is
  }
}

export function leaveFullscreen(): void {
  const d = document as LegacyDocument
  try {
    if (d.exitFullscreen) quiet(d.exitFullscreen())
    else if (d.webkitExitFullscreen) d.webkitExitFullscreen()
  } catch {
    // not in fullscreen any more
  }
}

/** Old browsers return undefined where a promise is expected. */
export function quiet(p: Promise<unknown> | undefined | void): void {
  if (p && typeof p.then === 'function') p.then(undefined, () => undefined)
}

// ---- wake lock ------------------------------------------------------------------------------------

/** Keeps the screen on while something is shown. Only exists on https and localhost pages. */
export class WakeLock {
  private wanted = false
  private sentinel: { release(): Promise<void>; released?: boolean } | null = null
  private busy = false

  constructor() {
    document.addEventListener('visibilitychange', () => this.apply())
  }

  want(on: boolean): void {
    this.wanted = on
    this.apply()
  }

  private apply(): void {
    const api = (navigator as { wakeLock?: { request(type: 'screen'): Promise<NonNullable<WakeLock['sentinel']>> } }).wakeLock
    if (!api || this.busy) return
    const held = this.sentinel !== null && !this.sentinel.released
    if (this.wanted && !held && document.visibilityState === 'visible') {
      this.busy = true
      api.request('screen').then(
        s => {
          this.sentinel = s
          this.busy = false
          if (!this.wanted) this.apply()
        },
        () => {
          this.busy = false
        },
      )
    } else if (!this.wanted && held) {
      quiet(this.sentinel!.release())
      this.sentinel = null
    }
  }
}
