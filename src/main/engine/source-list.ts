/** Builds the list of capture sources from raw enumeration results. Pure. */
import type { CaptureSource } from '../../shared/model.ts'

export interface RawSource {
  /** `screen:<n>:<m>` or `window:<hwnd>:<n>` */
  id: string
  name: string
  display_id: string
  jpeg: Buffer | null
  /** Size of the thumbnail as delivered: fitted into the requested box, keeping the source's aspect ratio. */
  thumbSize?: { width: number; height: number }
}

export interface RawDisplay {
  id: number
  label: string
  size: { width: number; height: number }
  scaleFactor: number
  internal: boolean
}

export interface Thumbnail {
  jpeg: Buffer
  version: number
}

export interface BuildOptions {
  displays: RawDisplay[]
  primaryId: number
  /** Media source ids of our own windows. */
  ownIds: string[]
  isVirtual(name: string): boolean
  /** Updated in place: a version only moves when the picture changed. */
  thumbnails: Map<string, Thumbnail>
}

const handleOf = (id: string): string => id.split(':').slice(0, 2).join(':')

/** Thumbnails are small and rounded to whole pixels: a 32:9 screen in a 320x200 box is 320x90. */
const ASPECT_TOLERANCE = 0.04

/**
 * On Windows, Electron (seen on 45.8.1) gives screen sources an empty `display_id`, so they cannot be
 * told apart by display. This fills it in from `displays` (screen.getAllDisplays()), and only when
 * the match is beyond doubt, since a wrong one is worse than none: it would make a capture of one
 * monitor stand for another, and be refused once that other monitor is unplugged.
 *
 * The pairing is by enumeration order: the i-th screen source is the i-th display. The `n` in
 * `screen:<n>:0` is not used as an index: it is the capturer's own device number, which is believed
 * to be the EnumDisplayDevices index of an active display (so numbers can be skipped), while
 * getAllDisplays() lists monitors via EnumDisplayMonitors. Both usually come in the same order, but
 * that was only seen on a single monitor, so every pair must also agree in aspect ratio: the
 * thumbnail is the screen scaled into the requested box, so its shape is the screen's shape in
 * physical pixels. The mapping is skipped entirely when:
 *  - any screen source already has a real `display_id` (those always win; mixing both is unsafe),
 *  - the number of screen sources differs from the number of displays,
 *  - any non-empty thumbnail disagrees in aspect ratio with its display (empty ones do not veto).
 * Pure: returns a new list, or `raw` itself when nothing is filled in.
 */
export function fillDisplayIds(raw: RawSource[], displays: RawDisplay[]): RawSource[] {
  const screens: RawSource[] = []
  const seen = new Set<string>()
  for (const source of raw) {
    if (!source.id.startsWith('screen:') || seen.has(source.id)) continue
    seen.add(source.id)
    screens.push(source)
  }
  if (screens.length === 0 || screens.some(s => s.display_id)) return raw
  if (screens.length !== displays.length) return raw
  const mapped = new Map<string, string>()
  for (const [i, source] of screens.entries()) {
    const display = displays[i]!
    if (!sameShape(source.thumbSize, display)) return raw
    mapped.set(source.id, String(display.id))
  }
  return raw.map(source => {
    const id = mapped.get(source.id)
    return id === undefined ? source : { ...source, display_id: id }
  })
}

function sameShape(thumb: RawSource['thumbSize'], display: RawDisplay): boolean {
  if (!thumb || thumb.width <= 0 || thumb.height <= 0) return true
  const width = Math.round(display.size.width * display.scaleFactor)
  const height = Math.round(display.size.height * display.scaleFactor)
  if (width <= 0 || height <= 0) return false
  const expected = width / height
  return Math.abs(thumb.width / thumb.height - expected) / expected <= ASPECT_TOLERANCE
}

export function buildSources(raw: RawSource[], options: BuildOptions): CaptureSource[] {
  // The last part of a window id can differ between enumeration and getMediaSourceId().
  const own = new Set(options.ownIds.map(handleOf))
  const byId = new Map(options.displays.map(d => [String(d.id), d]))
  const displays: CaptureSource[] = []
  const windows: CaptureSource[] = []
  const seen = new Set<string>()

  for (const source of raw) {
    if (seen.has(source.id) || own.has(handleOf(source.id))) continue
    seen.add(source.id)
    const thumbVersion = keepThumbnail(options.thumbnails, source)
    if (!source.id.startsWith('screen:')) {
      const name = source.name.trim()
      if (name) windows.push({ kind: 'window', sourceId: source.id, name, thumbVersion })
      continue
    }
    const display = byId.get(source.display_id)
    const label = display?.label.trim() ?? ''
    // Laptop panels only report a part number.
    const entry: CaptureSource = {
      kind: 'display',
      sourceId: source.id,
      name: display?.internal ? 'Built-in display' : label || source.name,
      thumbVersion,
    }
    if (source.display_id) entry.displayId = source.display_id
    if (display) {
      entry.width = Math.round(display.size.width * display.scaleFactor)
      entry.height = Math.round(display.size.height * display.scaleFactor)
      entry.primary = display.id === options.primaryId
      if (label && options.isVirtual(label)) entry.virtual = true
    }
    displays.push(entry)
  }
  for (const id of [...options.thumbnails.keys()]) if (!seen.has(id)) options.thumbnails.delete(id)

  displays.sort((a, b) => Number(b.primary ?? false) - Number(a.primary ?? false))
  numberDuplicates(displays)
  return [...displays, ...windows]
}

/** Two identical monitors share a name; tell them apart. */
function numberDuplicates(displays: CaptureSource[]): void {
  const names = displays.map(d => d.name)
  const used = new Map<string, number>()
  for (const display of displays) {
    const { name } = display
    if (names.filter(n => n === name).length < 2) continue
    const n = (used.get(name) ?? 0) + 1
    used.set(name, n)
    display.name = `${name} (${n})`
  }
}

function keepThumbnail(thumbnails: Map<string, Thumbnail>, source: RawSource): number {
  const old = thumbnails.get(source.id)
  // Protected content and some full-screen apps give no picture: keep showing the last one.
  if (!source.jpeg || source.jpeg.length === 0) return old?.version ?? 0
  if (old?.jpeg.equals(source.jpeg)) return old.version
  const version = (old?.version ?? 0) + 1
  thumbnails.set(source.id, { jpeg: source.jpeg, version })
  return version
}
