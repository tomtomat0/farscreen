/** Where the panel goes: next to the tray icon, whichever screen edge the taskbar is on. */

export interface Rect {
  x: number
  y: number
  width: number
  height: number
}

export interface DisplayArea {
  bounds: Rect
  workArea: Rect
}

export type Edge = 'top' | 'bottom' | 'left' | 'right'

const clamp = (v: number, low: number, high: number): number => Math.max(low, Math.min(high, v))

export function contains(area: Rect, x: number, y: number): boolean {
  return x >= area.x && y >= area.y && x < area.x + area.width && y < area.y + area.height
}

/** Edge the taskbar occupies: the biggest strip missing from the work area, else the edge nearest to the tray icon. */
export function taskbarEdge(display: DisplayArea, tray: Rect | null): Edge {
  const { bounds: b, workArea: w } = display
  const strips: Array<[Edge, number]> = [
    ['bottom', b.y + b.height - (w.y + w.height)],
    ['top', w.y - b.y],
    ['left', w.x - b.x],
    ['right', b.x + b.width - (w.x + w.width)],
  ]
  // An application bar may reserve space on another edge, so prefer the strip the icon is in.
  if (tray) {
    const cx = tray.x + tray.width / 2
    const cy = tray.y + tray.height / 2
    if (contains(b, cx, cy)) {
      if (!contains(w, cx, cy)) {
        const inside: Record<Edge, boolean> = { bottom: cy >= w.y + w.height, top: cy < w.y, left: cx < w.x, right: cx >= w.x + w.width }
        const hit = strips.filter(([edge]) => inside[edge]).sort((p, q) => q[1] - p[1])[0]
        if (hit) return hit[0]
      }
      if (strips.every(([, size]) => size <= 0)) {
        // Auto-hidden taskbar: nothing is reserved.
        const distance: Array<[Edge, number]> = [
          ['bottom', b.y + b.height - cy], ['top', cy - b.y], ['left', cx - b.x], ['right', b.x + b.width - cx],
        ]
        return distance.sort((p, q) => p[1] - q[1])[0][0]
      }
    }
  }
  const [edge, size] = strips.sort((p, q) => q[1] - p[1])[0]
  return size > 0 ? edge : 'bottom'
}

/**
 * Panel bounds in device-independent pixels. `tray` may be null or bogus (icon in the overflow
 * flyout, not placed yet): then the corner where the notification area normally sits is used.
 */
export function panelBounds(tray: Rect | null, display: DisplayArea, size: { width: number; height: number }, margin = 12): Rect {
  const w = display.workArea
  const width = Math.round(Math.min(size.width, w.width - 2 * margin))
  const height = Math.round(Math.min(size.height, w.height - 2 * margin))
  const usable = tray && tray.width > 0 && tray.height > 0 && contains(display.bounds, tray.x + tray.width / 2, tray.y + tray.height / 2) ? tray : null
  const edge = taskbarEdge(display, usable)
  const left = w.x + margin
  const top = w.y + margin
  const right = w.x + w.width - margin - width
  const bottom = w.y + w.height - margin - height
  const centreX = usable ? usable.x + usable.width / 2 - width / 2 : right
  const centreY = usable ? usable.y + usable.height / 2 - height / 2 : bottom
  const x = edge === 'left' ? left : edge === 'right' ? right : clamp(centreX, left, right)
  const y = edge === 'top' ? top : edge === 'bottom' ? bottom : clamp(centreY, top, bottom)
  return { x: Math.round(x), y: Math.round(y), width, height }
}
