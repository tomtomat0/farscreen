/**
 * Trackpad of the phone remote, without the DOM: a gesture recognizer that turns touches into
 * pointer motion, clicks and scrolling, and a batcher that sends at most one motion and one scroll
 * command per animation frame.
 *
 * Gestures
 *   one finger moves        pointer moves (relative, CSS pixels of the trackpad)
 *   one finger taps         left click
 *   one finger holds still  right click (after LONG_PRESS_MS)
 *   two fingers move        scroll, content follows the fingers like on the phone itself
 *   two fingers tap         right click
 *
 * `input.scroll` carries wheel-style deltas: positive dy scrolls down (content moves up).
 */
import type { Command } from '../../shared/commands.ts'
import { MAX_DELTA, clamp, round2 } from './logic.ts'

export type InputCommand = Extract<Command, { type: `input.${string}` }>

export interface Timers {
  set(fn: () => void, ms: number): unknown
  clear(handle: unknown): void
}

export const browserTimers: Timers = {
  set: (fn, ms) => setTimeout(fn, ms),
  clear: handle => clearTimeout(handle as ReturnType<typeof setTimeout>),
}

export interface GestureOutput {
  move(dx: number, dy: number): void
  scroll(dx: number, dy: number): void
  click(button: 'left' | 'right'): void
  /** A long press turned into a right click (a good moment for a short vibration). */
  longPress?(): void
}

export interface GestureOptions {
  /** Movement below this many pixels still counts as a tap. */
  slopPx: number
  /** Touches longer than this are not taps. */
  tapMs: number
  longPressMs: number
}

export const DEFAULT_GESTURES: GestureOptions = { slopPx: 9, tapMs: 280, longPressMs: 550 }

interface Point {
  x: number
  y: number
}

export class TrackpadGestures {
  private readonly out: GestureOutput
  private readonly timers: Timers
  private readonly opts: GestureOptions
  private readonly points = new Map<number, Point>()
  private startAt = 0
  private start: Point = { x: 0, y: 0 }
  private last: Point = { x: 0, y: 0 }
  private fingers = 0
  private moved = false
  private pressed = false
  private timer: unknown = null

  constructor(out: GestureOutput, timers: Timers = browserTimers, opts: Partial<GestureOptions> = {}) {
    this.out = out
    this.timers = timers
    this.opts = { ...DEFAULT_GESTURES, ...opts }
  }

  /** Number of fingers on the pad. */
  get active(): number {
    return this.points.size
  }

  down(id: number, x: number, y: number, t: number): void {
    if (!Number.isFinite(x) || !Number.isFinite(y)) return
    if (this.points.size === 0) {
      this.startAt = t
      this.fingers = 0
      this.moved = false
      this.pressed = false
      this.armLongPress()
    } else {
      this.stopLongPress()
    }
    this.points.set(id, { x, y })
    this.fingers = Math.max(this.fingers, this.points.size)
    this.start = this.last = this.centre()
  }

  move(id: number, x: number, y: number, _t: number): void {
    const p = this.points.get(id)
    if (!p || !Number.isFinite(x) || !Number.isFinite(y)) return
    p.x = x
    p.y = y
    const c = this.centre()
    if (!this.moved) {
      if (Math.abs(c.x - this.start.x) <= this.opts.slopPx && Math.abs(c.y - this.start.y) <= this.opts.slopPx) return
      this.moved = true
      this.stopLongPress()
      // Motion below the slop is swallowed so that taps stay where they are.
      this.last = c
      return
    }
    const dx = c.x - this.last.x
    const dy = c.y - this.last.y
    this.last = c
    if (this.pressed) return
    if (this.fingers === 1) this.out.move(dx, dy)
    else if (this.fingers === 2 && this.points.size === 2) this.out.scroll(-dx, -dy)
  }

  up(id: number, t: number): void {
    if (!this.points.delete(id)) return
    if (this.points.size > 0) {
      // One finger of two lifted: keep measuring from the one that is left without a jump.
      this.start = this.last = this.centre()
      return
    }
    this.stopLongPress()
    if (this.moved || this.pressed || t - this.startAt > this.opts.tapMs) return
    if (this.fingers === 1) this.out.click('left')
    else if (this.fingers === 2) this.out.click('right')
  }

  /** The system took the touches away (incoming call, scroll takeover): no click. */
  cancel(): void {
    this.stopLongPress()
    this.points.clear()
    this.moved = true
  }

  private centre(): Point {
    let x = 0
    let y = 0
    for (const p of this.points.values()) {
      x += p.x
      y += p.y
    }
    const n = Math.max(1, this.points.size)
    return { x: x / n, y: y / n }
  }

  private armLongPress(): void {
    this.stopLongPress()
    this.timer = this.timers.set(() => {
      this.timer = null
      if (this.points.size !== 1 || this.moved || this.fingers !== 1) return
      this.pressed = true
      this.out.click('right')
      this.out.longPress?.()
    }, this.opts.longPressMs)
  }

  private stopLongPress(): void {
    if (this.timer !== null) this.timers.clear(this.timer)
    this.timer = null
  }
}

/**
 * Collects motion and scrolling and sends the sum once per frame. `send` returns false when the
 * connection is congested; the motion then stays collected for the next frame.
 */
export class InputBatcher {
  private readonly send: (command: InputCommand) => boolean
  private readonly schedule: (fn: () => void) => void
  private mx = 0
  private my = 0
  private sx = 0
  private sy = 0
  private queued = false
  private closed = false

  constructor(send: (command: InputCommand) => boolean, schedule: (fn: () => void) => void) {
    this.send = send
    this.schedule = schedule
  }

  move(dx: number, dy: number): void {
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) return
    this.mx += dx
    this.my += dy
    this.request()
  }

  scroll(dx: number, dy: number): void {
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) return
    this.sx += dx
    this.sy += dy
    this.request()
  }

  /** Clicks and keys go out at once, after any motion collected before them. */
  now(command: InputCommand): void {
    if (this.closed) return
    this.flush(true)
    this.send(command)
  }

  flush(force = false): void {
    this.queued = false
    if (this.closed) return
    if (this.mx !== 0 || this.my !== 0) {
      const dx = round2(clamp(this.mx, -MAX_DELTA, MAX_DELTA))
      const dy = round2(clamp(this.my, -MAX_DELTA, MAX_DELTA))
      if (dx === 0 && dy === 0) {
        // too small to matter yet
      } else if (this.send({ type: 'input.pointerMove', dx, dy })) {
        this.mx -= dx
        this.my -= dy
      } else if (!force) {
        this.request()
      }
    }
    if (this.sx !== 0 || this.sy !== 0) {
      const dx = round2(clamp(this.sx, -MAX_DELTA, MAX_DELTA))
      const dy = round2(clamp(this.sy, -MAX_DELTA, MAX_DELTA))
      if (dx === 0 && dy === 0) {
        // too small to matter yet
      } else if (this.send({ type: 'input.scroll', dx, dy })) {
        this.sx -= dx
        this.sy -= dy
      } else if (!force) {
        this.request()
      }
    }
    if (Math.abs(this.mx) >= 0.01 || Math.abs(this.my) >= 0.01 || Math.abs(this.sx) >= 0.01 || Math.abs(this.sy) >= 0.01) {
      if (!force) this.request()
    }
  }

  /** Forget collected motion (connection lost, trackpad hidden). */
  reset(): void {
    this.mx = this.my = this.sx = this.sy = 0
  }

  close(): void {
    this.closed = true
    this.reset()
  }

  private request(): void {
    if (this.queued || this.closed) return
    this.queued = true
    this.schedule(() => this.flush())
  }
}
