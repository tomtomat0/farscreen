/**
 * Turns phone-remote input commands into events for the SendInput helper. Pure and testable.
 *
 * Conventions of the commands (src/shared/commands.ts):
 *  - input.pointerMove dx/dy: CSS pixels the finger moved on the remote's trackpad (right/down positive).
 *  - input.scroll dx/dy: like DOM WheelEvent.deltaX/deltaY in CSS pixels: dy > 0 scrolls the content
 *    down (towards the end of a page), dx > 0 scrolls to the right.
 */
import type { Command, RemoteKey } from '../../shared/commands.ts'

/** One line of the helper's stdin protocol (see input-helper.ts). */
export type HelperEvent =
  | { t: 'move'; dx: number; dy: number }
  | { t: 'button'; b: 'left' | 'right' | 'middle'; a: 'down' | 'up' | 'click' | 'double' }
  /** Windows wheel units (120 = one notch). v > 0 scrolls up, h > 0 scrolls right. */
  | { t: 'wheel'; v: number; h: number }
  | { t: 'text'; s: string }
  /** Chord: [virtual-key, extended] pairs pressed in order and released in reverse; the last is the key. */
  | { t: 'keys'; k: Array<[number, 0 | 1]> }
  | { t: 'ping' }

export type InputCommand = Extract<Command, { type: `input.${string}` }>

/** Virtual-key code and whether it is an "extended" key (needs KEYEVENTF_EXTENDEDKEY). */
export const KEY_CODES: Record<RemoteKey, [number, 0 | 1]> = {
  Enter: [0x0d, 0],
  Escape: [0x1b, 0],
  Backspace: [0x08, 0],
  Tab: [0x09, 0],
  Space: [0x20, 0],
  Delete: [0x2e, 1],
  ArrowUp: [0x26, 1],
  ArrowDown: [0x28, 1],
  ArrowLeft: [0x25, 1],
  ArrowRight: [0x27, 1],
  Home: [0x24, 1],
  End: [0x23, 1],
  PageUp: [0x21, 1],
  PageDown: [0x22, 1],
  MediaPlayPause: [0xb3, 1],
  MediaNextTrack: [0xb0, 1],
  MediaPreviousTrack: [0xb1, 1],
  VolumeUp: [0xaf, 1],
  VolumeDown: [0xae, 1],
  VolumeMute: [0xad, 1],
  F5: [0x74, 0],
  F11: [0x7a, 0],
}

/** Left-hand modifier keys. VK_LWIN is an extended key. */
export const MODIFIER_CODES: Record<'ctrl' | 'alt' | 'shift' | 'meta', [number, 0 | 1]> = {
  ctrl: [0xa2, 0],
  alt: [0xa4, 0],
  shift: [0xa0, 0],
  meta: [0x5b, 1],
}
const MODIFIER_ORDER = ['ctrl', 'alt', 'shift', 'meta'] as const

/** Longest text the helper accepts in one event (UTF-16 code units). */
export const MAX_TEXT_UNITS = 2000
/** Largest pointer step in one event (pixels). */
export const MAX_MOVE = 4000
/** Largest wheel amount in one event (20 notches). */
export const MAX_WHEEL = 2400

/** Pointer acceleration: slow strokes stay precise, quick flicks cross the screen. */
export class PointerAccel {
  private rx = 0
  private ry = 0
  static readonly BASE = 1.2
  static readonly SLOPE = 0.06
  static readonly MAX_SPEED = 50

  static gain(dx: number, dy: number): number {
    const speed = Math.min(Math.hypot(dx, dy), PointerAccel.MAX_SPEED)
    return PointerAccel.BASE + PointerAccel.SLOPE * speed
  }

  /** Returns whole pixels; fractions are carried to the next call so slow motion is not lost. */
  apply(dx: number, dy: number): [number, number] {
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) return [0, 0]
    const g = PointerAccel.gain(dx, dy)
    const fx = dx * g + this.rx
    const fy = dy * g + this.ry
    const ix = Math.trunc(fx)
    const iy = Math.trunc(fy)
    this.rx = fx - ix
    this.ry = fy - iy
    return [clamp(ix, MAX_MOVE), clamp(iy, MAX_MOVE)]
  }

  reset(): void {
    this.rx = 0
    this.ry = 0
  }
}

/** CSS pixels of scrolling per wheel notch. */
export const PX_PER_NOTCH = 40

/** Converts remote scroll deltas to wheel units, carrying fractions. */
export class WheelAccumulator {
  private rv = 0
  private rh = 0

  apply(dx: number, dy: number): [v: number, h: number] {
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) return [0, 0]
    // Content down (dy > 0) is a wheel turned towards the user: negative WHEEL delta.
    const fv = (-dy * 120) / PX_PER_NOTCH + this.rv
    const fh = (dx * 120) / PX_PER_NOTCH + this.rh
    const v = Math.trunc(fv)
    const h = Math.trunc(fh)
    this.rv = fv - v
    this.rh = fh - h
    return [clamp(v, MAX_WHEEL), clamp(h, MAX_WHEEL)]
  }

  reset(): void {
    this.rv = 0
    this.rh = 0
  }
}

const clamp = (n: number, limit: number): number => Math.max(-limit, Math.min(limit, n))

/** The discrete (non-motion) events for a command, or null for motion commands. */
export function discreteEvents(cmd: InputCommand): HelperEvent[] | null {
  switch (cmd.type) {
    case 'input.pointerButton':
      return [{ t: 'button', b: cmd.button, a: cmd.action }]
    case 'input.text': {
      // Never split a surrogate pair at the cut.
      let s = typeof cmd.text === 'string' ? cmd.text.slice(0, MAX_TEXT_UNITS) : ''
      if (s.length > 0 && /[\ud800-\udbff]$/.test(s)) s = s.slice(0, -1)
      return s ? [{ t: 'text', s }] : []
    }
    case 'input.key': {
      const key = KEY_CODES[cmd.key]
      if (!key) return []
      const mods = new Set(cmd.modifiers ?? [])
      const chord: Array<[number, 0 | 1]> = MODIFIER_ORDER.filter(m => mods.has(m)).map(m => MODIFIER_CODES[m])
      chord.push(key)
      return [{ t: 'keys', k: chord }]
    }
    default:
      return null
  }
}

/**
 * One JSON line, pure ASCII: everything outside printable ASCII is \\u-escaped, so the console code
 * page of the helper's stdin can never mangle text.
 */
export function encodeLine(event: HelperEvent & { i: number }): string {
  return JSON.stringify(event).replace(/[\u007f-￿]/g, c => `\\u${c.charCodeAt(0).toString(16).padStart(4, '0')}`) + '\n'
}
