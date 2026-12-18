/** Validation of settings coming from disk or from a user interface. */
import { DEFAULT_SETTINGS } from '../../shared/model.ts'
import type { Settings } from '../../shared/model.ts'

type Check<T> = (value: unknown) => T | undefined

const bool: Check<boolean> = v => (typeof v === 'boolean' ? v : undefined)

const oneOf = <const T extends ReadonlyArray<string | number>>(...allowed: T): Check<T[number]> =>
  v => (allowed.includes(v as T[number]) ? (v as T[number]) : undefined)

export const MAX_DEVICE_NAME = 63

const deviceName: Check<string> = v => {
  if (typeof v !== 'string') return undefined
  // eslint-disable-next-line no-control-regex
  return [...v.replace(/[\u0000-\u001f\u007f]+/g, ' ').trim()].slice(0, MAX_DEVICE_NAME).join('').trim()
}

const MODIFIERS = new Set([
  'command', 'cmd', 'control', 'ctrl', 'commandorcontrol', 'cmdorctrl', 'alt', 'option', 'altgr', 'shift', 'super', 'meta',
])
const NAMED_KEYS = new Set([
  'plus', 'space', 'tab', 'backspace', 'delete', 'insert', 'return', 'enter', 'up', 'down', 'left', 'right', 'home', 'end',
  'pageup', 'pagedown', 'escape', 'esc', 'volumeup', 'volumedown', 'volumemute', 'medianexttrack', 'mediaprevioustrack',
  'mediastop', 'mediaplaypause', 'printscreen',
])

/**
 * True for an Electron accelerator that is safe to register system-wide: at least one modifier
 * besides Shift, unless it is a function or media key, so ordinary typing is never swallowed.
 */
export function isValidShortcut(accelerator: string): boolean {
  const parts = accelerator.split('+').map(p => p.trim().toLowerCase())
  const key = parts.pop()
  if (!key || parts.some(p => !MODIFIERS.has(p)) || new Set(parts).size !== parts.length) return false
  const functionKey = /^f([1-9]|1\d|2[0-4])$/.test(key)
  const keyOk = functionKey || NAMED_KEYS.has(key) || /^num(\d|dec|add|sub|mult|div)$/.test(key) || /^[!-*,-~]$/.test(key)
  if (!keyOk) return false
  return functionKey || key.startsWith('media') || parts.some(p => p !== 'shift')
}

const shortcut: Check<string> = v => {
  if (typeof v !== 'string') return undefined
  const s = v.trim()
  return s === '' || isValidShortcut(s) ? s : undefined
}

const CHECKS: { [K in keyof Settings]: Check<Settings[K]> } = {
  deviceName,
  quality: oneOf('auto', 'data-saver', 'balanced', 'sharp', 'max'),
  frameRate: oneOf(15, 30, 60),
  maxHeight: oneOf(0, 720, 1080, 1440, 2160),
  sendAudio: bool,
  muteLocalAudio: bool,
  underscanPercent: v => (typeof v === 'number' && Number.isFinite(v) ? Math.min(10, Math.max(0, Math.round(v * 10) / 10)) : undefined),
  preferMotion: bool,
  convertUnsupportedMedia: bool,
  surroundPassthrough: bool,
  launchAtLogin: bool,
  autoUpdate: bool,
  showNotifications: bool,
  keepAwake: bool,
  remoteEnabled: bool,
  remoteInputEnabled: bool,
  serverPort: v => (v === 0 || (Number.isInteger(v) && (v as number) >= 1024 && (v as number) <= 65535) ? (v as number) : undefined),
  enableCast: bool,
  enableDlna: bool,
  enableAirplay: bool,
  theme: oneOf('system', 'light', 'dark'),
  panelShortcut: shortcut,
  stopShortcut: shortcut,
}

const KEYS = Object.keys(CHECKS) as Array<keyof Settings>

/** Returns `base` with every valid entry of `patch` applied. Unknown keys and bad values are ignored. */
export function applySettings(base: Settings, patch: unknown): Settings {
  const next = { ...base } as Record<string, unknown>
  if (patch && typeof patch === 'object') {
    for (const key of KEYS) {
      if (!Object.hasOwn(patch, key)) continue
      const value = CHECKS[key]((patch as Record<string, unknown>)[key])
      if (value !== undefined) next[key] = value
    }
  }
  return next as unknown as Settings
}

/** Keys of `patch` that hold a value Farscreen cannot use. */
export function rejectedKeys(patch: unknown): Array<keyof Settings> {
  if (!patch || typeof patch !== 'object') return []
  return KEYS.filter(key => Object.hasOwn(patch, key) && CHECKS[key]((patch as Record<string, unknown>)[key]) === undefined)
}

export function normaliseSettings(raw: unknown): Settings {
  return applySettings(DEFAULT_SETTINGS, raw)
}

export function changedKeys(a: Settings, b: Settings): Array<keyof Settings> {
  return KEYS.filter(key => a[key] !== b[key])
}
