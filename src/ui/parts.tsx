/** Shared pieces of both windows: app context, icons, buttons, sliders, sheets, QR codes. */
import { createContext, Fragment } from 'preact'
import type { ComponentChildren, JSX } from 'preact'
import { useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks'
import type { Command, CommandResult } from '../shared/commands.ts'
import type { AppState, CaptureSource, MediaKind, Receiver } from '../shared/model.ts'
import { encodeQr, qrSvgPath } from '../shared/qr.ts'
import { portalSource } from '../shared/model.ts'
import { addressParts, firewallCommands, releasePage } from './logic.ts'

// ---- context --------------------------------------------------------------------------------

export interface AppContext {
  state: AppState
  /** Sends a command; a failure is shown to the user unless `quiet`. */
  run(command: Command, quiet?: boolean): Promise<CommandResult>
  /** Thumbnail address of a display or window, '' when there is none. */
  thumb(source: CaptureSource): string
}

const Context = createContext<AppContext | null>(null)
export const AppProvider = Context.Provider

export function useApp(): AppContext {
  const value = useContext(Context)
  if (!value) throw new Error('AppProvider is missing')
  return value
}

// ---- icons ----------------------------------------------------------------------------------

/** 20 x 20 line icons drawn for Farscreen. */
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
  file: 'M5 2h6.5L15.5 6v12H5zM11 2v4.5h4.5',
  video: 'M3 4h14v12H3zM8.5 7.5v5l4-2.5z',
  audio: 'M7.5 14.5V4.5l8-1.5v10M7.5 14.5a2.25 2.25 0 1 1-4.5 0 2.25 2.25 0 0 1 4.5 0zM15.5 13a2.25 2.25 0 1 1-4.5 0 2.25 2.25 0 0 1 4.5 0z',
  image: 'M3 4h14v12H3zM3 13.5l4-4 3.5 3.5 2-2 4.5 4M13 7.5v.01',
  settings: 'M3 6h8M15 6h2M3 14h2M9 14h8M13 8a2 2 0 1 0 0-4 2 2 0 0 0 0 4zM7 16a2 2 0 1 0 0-4 2 2 0 0 0 0 4z',
  pin: 'M7 2.5h6l-.8 6 2.8 3H5l2.8-3zM10 11.5V18',
  close: 'M5 5l10 10M15 5L5 15',
  back: 'M12 4l-6 6 6 6',
  down: 'M5 8l5 5 5-5',
  refresh: 'M16 6.5A7 7 0 1 0 17 10M16.5 2.5v4h-4',
  play: 'M6 3.5v13l10.5-6.5z',
  pause: 'M6.5 4v12M13.5 4v12',
  stop: 'M5 5h10v10H5z',
  next: 'M4.5 4.5v11l8-5.5zM15.5 4.5v11',
  previous: 'M15.5 4.5v11l-8-5.5zM4.5 4.5v11',
  shuffle: 'M2.5 5.5H6l7 9h4.5M2.5 14.5H6l1.8-2.3M11.2 7.8L13 5.5h4.5M15.5 3.5l2 2-2 2M15.5 12.5l2 2-2 2',
  repeat: 'M3.5 9.5V8a3 3 0 0 1 3-3h9M13.5 3l2 2-2 2M16.5 10.5V12a3 3 0 0 1-3 3h-9M6.5 17l-2-2 2-2',
  volume: 'M3 7.5h3L10 4v12l-4-3.5H3zM13 7.5a3.5 3.5 0 0 1 0 5M15 5a7 7 0 0 1 0 10',
  muted: 'M3 7.5h3L10 4v12l-4-3.5H3zM13 8l4 4M17 8l-4 4',
  add: 'M10 4v12M4 10h12',
  remove: 'M4.5 5.5h11M8 5.5v-2h4v2M6 5.5l.7 11h6.6l.7-11',
  up: 'M5 12l5-5 5 5',
  grip: 'M7.5 5v.01M12.5 5v.01M7.5 10v.01M12.5 10v.01M7.5 15v.01M12.5 15v.01',
  warning: 'M10 3l8 14H2zM10 8.5v4M10 14.8v.01',
  info: 'M10 17.5a7.5 7.5 0 1 0 0-15 7.5 7.5 0 0 0 0 15zM10 9v5M10 6.3v.01',
  check: 'M4 10.5l4 4 8-9',
  copy: 'M7 7h10v10H7zM4.5 13H3V3h10v1.5',
  wireless: 'M4 7.5a9 9 0 0 1 12 0M6.5 10.5a5.2 5.2 0 0 1 7 0M10 14v.01',
  extend: 'M2 5h8.5v7H2zM12.5 5H18v7h-5.5M6 15h8M12 13l2 2-2 2',
  queue: 'M3 5h14M3 10h14M3 15h8',
} as const

export type IconName = keyof typeof ICONS

const SOLID = new Set<IconName>(['play', 'stop'])

export function Icon({ name, size = 20 }: { name: IconName; size?: number }): JSX.Element {
  return (
    <svg class={SOLID.has(name) ? 'icon solid' : 'icon'} width={size} height={size} viewBox="0 0 20 20" aria-hidden="true" focusable="false">
      <path d={ICONS[name]} />
    </svg>
  )
}

/** The Farscreen mark: a screen with a beam leaving its corner. */
export function Mark(): JSX.Element {
  return (
    <svg class="mark" width="18" height="18" viewBox="0 0 20 20" aria-hidden="true">
      <path class="mark-screen" d="M9.5 6H4a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2h9a2 2 0 0 0 2-2v-4.5" />
      <path class="mark-beam" d="M11.5 2.5a6 6 0 0 1 6 6" />
      <circle class="mark-dot" cx="12" cy="8" r="2" />
    </svg>
  )
}

export function receiverIcon(receiver: Receiver | undefined): IconName {
  const kind = receiver?.kind ?? 'unknown'
  return kind === 'unknown' ? 'tv' : kind
}

export const MEDIA_ICON: Record<MediaKind, IconName> = { video: 'video', audio: 'audio', image: 'image' }

// ---- controls -------------------------------------------------------------------------------

type ButtonProps = Omit<JSX.IntrinsicElements['button'], 'icon' | 'label'>

export function IconButton({ icon, label, pressed, size, class: extra, ...rest }: ButtonProps & {
  icon: IconName
  label: string
  pressed?: boolean
  size?: number
  class?: string
}): JSX.Element {
  return (
    <button type="button" class={`icon-button ${extra ?? ''}`} aria-label={label} title={label} aria-pressed={pressed} {...rest}>
      <Icon name={icon} size={size} />
    </button>
  )
}

export function Switch({ checked, onChange, label, describedBy, disabled }: {
  checked: boolean
  onChange(checked: boolean): void
  label: string
  describedBy?: string
  disabled?: boolean
}): JSX.Element {
  return (
    <input
      type="checkbox" role="switch" class="switch" aria-label={label} aria-describedby={describedBy} checked={checked} disabled={disabled}
      onChange={e => onChange(e.currentTarget.checked)}
    />
  )
}

/**
 * Slider that follows `value` but stays where the user puts it until the app has caught up.
 * `live` sends changes while dragging (at most ten per second), otherwise only on release.
 */
export function Slider({ value, max, step, label, valueText, live, disabled, onCommit, onPreview }: {
  value: number
  max: number
  step: number
  label: string
  valueText: string
  live?: boolean
  disabled?: boolean
  onCommit(value: number): void
  onPreview?(value: number | null): void
}): JSX.Element {
  const [held, setHeld] = useState<number | null>(null)
  const release = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const pending = useRef<{ value: number; timer: ReturnType<typeof setTimeout> } | null>(null)
  const commit = useRef(onCommit)
  commit.current = onCommit

  const hold = (v: number): void => {
    setHeld(v)
    onPreview?.(v)
    clearTimeout(release.current)
  }
  const letGo = (): void => {
    clearTimeout(release.current)
    release.current = setTimeout(() => {
      setHeld(null)
      onPreview?.(null)
    }, 1200)
  }
  useEffect(() => () => {
    clearTimeout(release.current)
    if (pending.current) clearTimeout(pending.current.timer)
  }, [])

  const shown = Math.min(max, held ?? value)
  return (
    <input
      type="range" class="slider" min={0} max={max} step={step} value={shown} disabled={disabled}
      aria-label={label} aria-valuetext={valueText}
      style={{ '--fill': `${max > 0 ? (shown / max) * 100 : 0}%` }}
      onInput={e => {
        const v = Number(e.currentTarget.value)
        hold(v)
        if (!live) return
        if (pending.current) {
          pending.current.value = v
          return
        }
        commit.current(v)
        const entry = {
          value: v,
          timer: setTimeout(() => {
            pending.current = null
            if (entry.value !== v) commit.current(entry.value)
          }, 100),
        }
        pending.current = entry
      }}
      onChange={e => {
        const v = Number(e.currentTarget.value)
        if (pending.current) clearTimeout(pending.current.timer)
        pending.current = null
        commit.current(v)
        hold(v)
        letGo()
      }}
    />
  )
}

/** Re-renders every `ms` while `active`. */
export function useTicker(active: boolean, ms: number): number {
  const [now, setNow] = useState(Date.now)
  useEffect(() => {
    if (!active) return
    const timer = setInterval(() => setNow(Date.now()), ms)
    return () => clearInterval(timer)
  }, [active, ms])
  return active ? Math.max(now, Date.now()) : now
}

// ---- thumbnails -----------------------------------------------------------------------------

/** Live picture of a display or window; falls back to an icon until (or unless) one is available. */
export function Thumb({ source, large }: { source: CaptureSource; large?: boolean }): JSX.Element {
  const { thumb } = useApp()
  // Asking for a picture of these would find none: the desktop's dialog decides what they show.
  const url = portalSource(source) ? '' : thumb(source)
  const [failed, setFailed] = useState('')
  const usable = url !== '' && failed !== url
  return (
    <span class={large ? 'thumb large' : 'thumb'}>
      {usable ? (
        <img src={url} alt="" draggable={false} decoding="async" onError={() => setFailed(url)} />
      ) : (
        <Icon name={source.kind === 'display' ? 'display' : 'window'} size={large ? 40 : 26} />
      )}
    </span>
  )
}

// ---- sheets ---------------------------------------------------------------------------------

/** A page that slides over the panel. Escape and the back button close it; focus returns where it was. */
export function Sheet({ title, onClose, action, children }: {
  title: string
  onClose(): void
  action?: ComponentChildren
  children: ComponentChildren
}): JSX.Element {
  const ref = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    const before = document.activeElement as HTMLElement | null
    const target = ref.current?.querySelector<HTMLElement>('[data-autofocus]') ?? ref.current?.querySelector<HTMLElement>('.sheet-head button')
    target?.focus({ preventScroll: true })
    return () => {
      // The rest of the panel is inert until this commit is done.
      setTimeout(() => {
        if (before?.isConnected) before.focus({ preventScroll: true })
      })
    }
  }, [])
  return (
    <section
      ref={ref} class="sheet" role="dialog" aria-modal="true" aria-label={title}
      onKeyDown={e => {
        if (e.key !== 'Escape') return
        e.stopPropagation()
        onClose()
      }}
    >
      <header class="sheet-head">
        <IconButton icon="back" label="Back" onClick={onClose} />
        <h2>{title}</h2>
        {action}
      </header>
      <div class="sheet-body">{children}</div>
    </section>
  )
}

// ---- QR codes and addresses --------------------------------------------------------------------

export function Qr({ text, label }: { text: string; label: string }): JSX.Element | null {
  const code = useMemo(() => {
    try {
      const qr = encodeQr(text)
      return { path: qrSvgPath(qr), size: qr.size + 8 }
    } catch {
      return null // too long: the address is always shown as text as well
    }
  }, [text])
  if (!code || !text) return null
  return (
    <svg class="qr" viewBox={`0 0 ${code.size} ${code.size}`} role="img" aria-label={label} shape-rendering="crispEdges">
      <rect width={code.size} height={code.size} fill="#fff" />
      <path d={code.path} fill="#141a3a" />
    </svg>
  )
}

/** Copies `text`; false when the page may not. WebKitGTK offers `navigator.clipboard` to some pages only. */
async function copyToClipboard(text: string): Promise<boolean> {
  if (navigator.clipboard) return navigator.clipboard.writeText(text).then(() => true, () => false)
  const before = document.activeElement as HTMLElement | null
  const field = document.createElement('textarea')
  field.value = text
  field.className = 'offscreen'
  document.body.append(field)
  field.select()
  const done = document.execCommand('copy')
  field.remove()
  before?.focus({ preventScroll: true })
  return done
}

/** Text with a copy button. An address may break after its slashes, a command only where it has spaces. */
export function CopyText({ text, what, command }: { text: string; what: string; command?: boolean }): JSX.Element {
  const [copied, setCopied] = useState(false)
  useEffect(() => {
    if (!copied) return
    const timer = setTimeout(() => setCopied(false), 2000)
    return () => clearTimeout(timer)
  }, [copied])
  return (
    <div class="copy-text">
      {command
        ? <code class="address">{text}</code>
        : <span class="address">{addressParts(text).map((part, i) => <Fragment key={i}>{i > 0 && <wbr />}{part}</Fragment>)}</span>}
      <button
        type="button" class="button quiet"
        onClick={() => void copyToClipboard(text).then(done => done && setCopied(true))}
        aria-label={`Copy ${what}`}
      >
        <Icon name={copied ? 'check' : 'copy'} size={16} />
        <span aria-live="polite">{copied ? 'Copied' : 'Copy'}</span>
      </button>
    </div>
  )
}

/** Link-like button that opens a help page in the browser. */
export function HelpLink({ url, children }: { url: string; children: ComponentChildren }): JSX.Element {
  const { run } = useApp()
  return (
    <button type="button" class="link" onClick={() => void run({ type: 'app.openExternal', url })}>
      {children}
    </button>
  )
}

export const FIREWALL_HELP = 'https://support.microsoft.com/en-us/search/results?query=allow+an+app+through+windows+firewall'

/** Shown once a new version has downloaded; on Linux, where Farscreen does not install it, once there is one. */
export function UpdateReady(): JSX.Element | null {
  const { state, run } = useApp()
  const update = state.update
  if (update?.restart) {
    return (
      <div class="notice info" role="status">
        <Icon name="info" />
        <div>
          <p>
            <strong>The new version is installed.</strong> Restart Farscreen to use it
            {state.sessions.length > 0 ? ', which stops sending.' : '.'}
          </p>
          <button type="button" class="link" onClick={() => void run({ type: 'app.installUpdate' })}>Restart Farscreen</button>
        </div>
      </div>
    )
  }
  if (update?.status !== 'ready') return null
  if (state.platform === 'linux') {
    return (
      <div class="notice info" role="status">
        <Icon name="info" />
        <div>
          <p><strong>Farscreen {update.version} is available.</strong> Download it from the release page and install it over this version.</p>
          <HelpLink url={releasePage(update.version)}>Open the release page</HelpLink>
        </div>
      </div>
    )
  }
  return (
    <div class="notice info" role="status">
      <Icon name="info" />
      <div>
        <p>
          <strong>Farscreen {update.version} is ready.</strong> It installs when you quit Farscreen
          {state.sessions.length > 0 ? ', or now, which stops sending for a moment.' : '.'}
        </p>
        <button type="button" class="link" onClick={() => void run({ type: 'app.installUpdate' })}>Restart to update</button>
      </div>
    </div>
  )
}

/** The commands that open the port in use, one per firewall, or the one for a firewall that is known to be on. */
export function FirewallCommands(): JSX.Element {
  const { state } = useApp()
  return (
    <>
      {firewallCommands(state.server.port, state.server.firewallUnread).map(({ tool, command }) => (
        <div key={tool} class="command">
          <span class="muted">{tool}</span>
          <CopyText text={command} what={`command for ${tool}`} command />
        </div>
      ))}
    </>
  )
}

/** Linux: a firewall is on, and only an administrator may read what it lets in. */
export function FirewallUnread(): JSX.Element | null {
  const { state } = useApp()
  const { firewallUnread, firewallBlocked, port } = state.server
  if (!firewallUnread || firewallBlocked || port === 0) return null
  return (
    <div class="card">
      <p>
        <strong>The firewall {firewallUnread} is on.</strong> Farscreen cannot see what it lets in. If you have not done so yet, allow port{' '}
        {port}, or other devices may not be able to connect:
      </p>
      <FirewallCommands />
    </div>
  )
}

export function FirewallWarning(): JSX.Element | null {
  const { state } = useApp()
  if (!state.server.firewallBlocked) return null
  if (state.platform === 'linux') {
    return (
      <div class="notice warning" role="status">
        <Icon name="warning" />
        <div>
          <p>
            <strong>The firewall of this computer seems to block Farscreen.</strong> Other devices cannot load what you send. Allow port{' '}
            {state.server.port} with the command for your firewall:
          </p>
          <FirewallCommands />
        </div>
      </div>
    )
  }
  return (
    <div class="notice warning" role="status">
      <Icon name="warning" />
      <div>
        <p>
          <strong>Windows Firewall seems to block Farscreen.</strong> Other devices cannot load what you send. Allow Farscreen on private
          networks.
        </p>
        <HelpLink url={FIREWALL_HELP}>How to allow an app</HelpLink>
      </div>
    </div>
  )
}
