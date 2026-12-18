/**
 * Small building blocks of the remote page: state boxes, icons, the mark, buttons, a slider and a
 * picture. The web bundle targets Safari 14, for which esbuild cannot lower destructuring, so the
 * page's .tsx files use none: props are read as `p.x` and state through `useBox`.
 */
import { createContext } from 'preact'
import type { ComponentChildren, JSX } from 'preact'
import { useContext, useEffect, useRef, useState } from 'preact/hooks'
import type { MediaKind, Receiver } from '../../shared/model.ts'
import type { RemoteController, View } from './controller.ts'

// ---- state and context ----------------------------------------------------------------------

export interface Box<T> {
  v: T
  set(value: T): void
}

/** useState without array destructuring. */
export function useBox<T>(initial: T | (() => T)): Box<T> {
  const pair = useState<T>(initial)
  return { v: pair[0], set: pair[1] as (value: T) => void }
}

export interface Ctx {
  view: View
  ctl: RemoteController
}

const Context = createContext<Ctx | null>(null)
export const Provider = Context.Provider

export function useRemote(): Ctx {
  const value = useContext(Context)
  if (!value) throw new Error('Provider is missing')
  return value
}

// ---- icons (20 x 20 line drawings) ----------------------------------------------------------

const ICONS = {
  tv: 'M2.5 4h15v10h-15zM7 17h6',
  speaker: 'M5.5 2h9v16h-9zM10 14.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zM10 5.5v.01',
  group: 'M2.5 4h7v12h-7zM12 6h5.5v10H12zM6 12.5v.01M14.75 12.5v.01',
  computer: 'M4 4h12v8.5H4zM1.5 15.5h17',
  phone: 'M6 2h8v16H6zM9 15.5h2',
  browser: 'M2.5 3.5h15v13h-15zM2.5 7.5h15M5 5.5v.01M7.5 5.5v.01',
  display: 'M2 3.5h16v10.5H2zM10 14v3M6.5 17h7',
  window: 'M3 4h14v12H3zM3 7.5h14',
  sound: 'M3 8v4M6.5 5.5v9M10 3v14M13.5 6.5v7M17 8.5v3',
  files: 'M5 2h6.5L15.5 6v12H5zM11 2v4.5h4.5',
  video: 'M3 4h14v12H3zM8.5 7.5v5l4-2.5z',
  audio: 'M7.5 14.5V4.5l8-1.5v10M7.5 14.5a2.25 2.25 0 1 1-4.5 0 2.25 2.25 0 0 1 4.5 0zM15.5 13a2.25 2.25 0 1 1-4.5 0 2.25 2.25 0 0 1 4.5 0z',
  image: 'M3 4h14v12H3zM3 13.5l4-4 3.5 3.5 2-2 4.5 4M13 7.5v.01',
  close: 'M5 5l10 10M15 5L5 15',
  refresh: 'M16 6.5A7 7 0 1 0 17 10M16.5 2.5v4h-4',
  play: 'M6 3.5v13l10.5-6.5z',
  pause: 'M6.5 4v12M13.5 4v12',
  stop: 'M5 5h10v10H5z',
  next: 'M4.5 4.5v11l8-5.5zM15.5 4.5v11',
  previous: 'M15.5 4.5v11l-8-5.5zM4.5 4.5v11',
  shuffle: 'M2.5 5.5H6l7 9h4.5M2.5 14.5H6l1.8-2.3M11.2 7.8L13 5.5h4.5M15.5 3.5l2 2-2 2M15.5 12.5l2 2-2 2',
  repeat: 'M3.5 9.5V8a3 3 0 0 1 3-3h9M13.5 3l2 2-2 2M16.5 10.5V12a3 3 0 0 1-3 3h-9M6.5 17l-2-2 2-2',
  repeatOne: 'M3.5 9.5V8a3 3 0 0 1 3-3h9M13.5 3l2 2-2 2M16.5 10.5V12a3 3 0 0 1-3 3h-9M6.5 17l-2-2 2-2M9.5 9l1-.8v4',
  volume: 'M3 7.5h3L10 4v12l-4-3.5H3zM13 7.5a3.5 3.5 0 0 1 0 5M15 5a7 7 0 0 1 0 10',
  muted: 'M3 7.5h3L10 4v12l-4-3.5H3zM13 8l4 4M17 8l-4 4',
  remove: 'M4.5 5.5h11M8 5.5v-2h4v2M6 5.5l.7 11h6.6l.7-11',
  up: 'M5 12l5-5 5 5',
  down: 'M5 8l5 5 5-5',
  left: 'M12 5l-5 5 5 5',
  right: 'M8 5l5 5-5 5',
  warning: 'M10 3l8 14H2zM10 8.5v4M10 14.8v.01',
  info: 'M10 17.5a7.5 7.5 0 1 0 0-15 7.5 7.5 0 0 0 0 15zM10 9v5M10 6.3v.01',
  check: 'M4 10.5l4 4 8-9',
  send: 'M2 3.5h16v10.5H2zM10 17V8M7 11l3-3 3 3',
  trackpad: 'M3 3h14v14H3zM3 12.5h14M10 12.5V17',
  subtitles: 'M2.5 4h15v12h-15zM5.5 10.5h4M11.5 10.5h3M5.5 13h2M9.5 13h5',
} as const

export type IconName = keyof typeof ICONS

const SOLID: ReadonlySet<IconName> = new Set<IconName>(['play', 'stop', 'next', 'previous'])

export function Icon(p: { name: IconName; size?: number }): JSX.Element {
  const size = p.size ?? 20
  return (
    <svg class={SOLID.has(p.name) ? 'icon solid' : 'icon'} width={size} height={size} viewBox="0 0 20 20" aria-hidden="true" focusable="false">
      <path d={ICONS[p.name]} />
    </svg>
  )
}

/** The Farscreen mark: a screen with a beam leaving its corner. */
export function Mark(p: { size?: number }): JSX.Element {
  const size = p.size ?? 22
  return (
    <svg class="mark" width={size} height={size} viewBox="0 0 20 20" aria-hidden="true" focusable="false">
      <path class="mark-screen" d="M9.5 6H4a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2h9a2 2 0 0 0 2-2v-4.5" />
      <path class="mark-beam" d="M11.5 2.5a6 6 0 0 1 6 6" />
      <circle class="mark-dot" cx="12" cy="8" r="2" />
    </svg>
  )
}

export function receiverIcon(receiver: Receiver): IconName {
  return receiver.kind === 'unknown' ? 'tv' : receiver.kind
}

export const MEDIA_ICON: Record<MediaKind, IconName> = { video: 'video', audio: 'audio', image: 'image' }

// ---- controls -------------------------------------------------------------------------------

interface CommonButton {
  class?: string
  disabled?: boolean
  pressed?: boolean
  onClick?(): void
}

export function IconButton(p: CommonButton & { icon: IconName; label: string; size?: number }): JSX.Element {
  return (
    <button
      type="button" class={`icon-button ${p.class ?? ''}`} aria-label={p.label} title={p.label} aria-pressed={p.pressed}
      disabled={p.disabled} onClick={p.onClick}
    >
      <Icon name={p.icon} size={p.size} />
    </button>
  )
}

export function Button(p: CommonButton & { icon?: IconName; type?: 'button' | 'submit'; children: ComponentChildren }): JSX.Element {
  return (
    <button type={p.type ?? 'button'} class={`button ${p.class ?? ''}`} aria-pressed={p.pressed} disabled={p.disabled} onClick={p.onClick}>
      {p.icon ? <Icon name={p.icon} /> : null}
      <span>{p.children}</span>
    </button>
  )
}

/**
 * Range slider that stays where the finger puts it until the computer has caught up.
 * `onPreview` fires while dragging, `onCommit` when the finger lets go.
 */
export function Slider(p: {
  value: number
  max: number
  step: number
  label: string
  valueText?: string
  disabled?: boolean
  onCommit(value: number): void
  onPreview?(value: number): void
  class?: string
}): JSX.Element {
  const draft = useBox<number | null>(null)
  const settle = useRef<ReturnType<typeof setTimeout> | null>(null)
  useEffect(() => () => {
    if (settle.current) clearTimeout(settle.current)
  }, [])
  const shown = draft.v ?? p.value
  const percent = p.max > 0 ? Math.max(0, Math.min(100, (shown / p.max) * 100)) : 0
  return (
    <input
      type="range" class={`slider ${p.class ?? ''}`} min={0} max={p.max} step={p.step} value={shown} disabled={p.disabled}
      aria-label={p.label} aria-valuetext={p.valueText}
      style={{ '--fill': `${percent}%` }}
      onInput={e => {
        const v = Number(e.currentTarget.value)
        if (!Number.isFinite(v)) return
        if (settle.current) clearTimeout(settle.current)
        settle.current = null
        draft.set(v)
        if (p.onPreview) p.onPreview(v)
      }}
      onChange={e => {
        const v = Number(e.currentTarget.value)
        if (!Number.isFinite(v)) return
        p.onCommit(v)
        // Keep the thumb where it was dropped until the next report comes in.
        if (settle.current) clearTimeout(settle.current)
        settle.current = setTimeout(() => draft.set(null), 1500)
      }}
    />
  )
}

/** Picture that swaps to a new address only once it has loaded (no flashing while previews update). */
export function Picture(p: { src: string; fallback?: string; alt: string }): JSX.Element {
  const shown = useBox('')
  const shownRef = useRef('')
  shownRef.current = shown.v
  useEffect(() => {
    if (!p.src) return
    let live = true
    const img = new Image()
    img.onload = () => {
      if (live) shown.set(p.src)
    }
    img.onerror = () => {
      // A preview that is gone: fall back to the still thumbnail.
      const fallback = p.fallback
      if (!live || !fallback || fallback === p.src || shownRef.current === fallback) return
      const back = new Image()
      back.onload = () => {
        if (live) shown.set(fallback)
      }
      back.src = fallback
    }
    img.src = p.src
    return () => {
      live = false
      img.onload = img.onerror = null
    }
  }, [p.src])
  if (!shown.v) return <span class="picture-empty" aria-hidden="true" />
  return <img class="picture" src={shown.v} alt={p.alt} draggable={false} />
}
