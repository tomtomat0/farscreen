/** The remote page: pairing and connection screens, the header, notices, the three views and the tab bar. */
import type { JSX } from 'preact'
import { useEffect, useRef } from 'preact/hooks'
import type { Notice } from '../../shared/model.ts'
import type { RemoteState } from '../../shared/web.ts'
import { ControlView } from './control.tsx'
import type { RemoteController, View } from './controller.ts'
import { FilesView } from './files.tsx'
import { isSending } from './logic.ts'
import { Button, Icon, IconButton, Mark, Provider, useBox, useRemote } from './parts.tsx'
import type { IconName } from './parts.tsx'
import { SendView } from './send.tsx'

type Tab = 'send' | 'files' | 'control'

const TAB_STORAGE = 'farscreen.remote.tab'

function savedTab(): Tab {
  try {
    const t = sessionStorage.getItem(TAB_STORAGE)
    if (t === 'send' || t === 'files' || t === 'control') return t
  } catch {
    // storage switched off
  }
  return 'send'
}

export function App(p: { ctl: RemoteController }): JSX.Element {
  const view = useBox<View>(p.ctl.current)
  useEffect(() => {
    // Effects run after paint: catch up with anything that changed before we listened.
    view.set(p.ctl.current)
    return p.ctl.subscribe(v => view.set(v))
  }, [p.ctl])
  const v = view.v
  return (
    <Provider value={{ view: v, ctl: p.ctl }}>
      {v.state && (v.phase === 'online' || v.phase === 'offline') ? <Main state={v.state} /> : <Gate />}
      <Toasts />
    </Provider>
  )
}

// ---- before the first welcome ---------------------------------------------------------------

function Gate(): JSX.Element {
  const r = useRemote()
  const view = r.view
  const code = useBox('')
  const error = useBox<string | null>(null)
  const input = useRef<HTMLInputElement>(null)
  const pairing = view.phase === 'pair'
  useEffect(() => {
    if (pairing) code.set('')
  }, [pairing, view.reason])

  let title = 'Connecting to the computer'
  let text: string | null = null
  if (view.phase === 'pair') {
    title = 'Connect this phone to Farscreen'
    text = 'Scan the code shown in Farscreen on your computer, or type the six-digit code shown there.'
  } else if (view.phase === 'reload') {
    title = 'This page is out of date'
    text = 'Farscreen on the computer was updated. Reload this page to keep going.'
  } else if (view.checkingCode) {
    title = 'Checking the code'
  } else if (view.attempts >= 2) {
    title = 'The computer is not answering'
    text = 'Check that Farscreen is running on the computer and that this phone is on the same Wi-Fi network.'
  }
  const digits = code.v.replace(/\D/g, '')

  return (
    <main class="gate">
      <div class="gate-card">
        <div class="gate-brand"><Mark size={28} /><span>Farscreen</span></div>
        <h1>{title}</h1>
        {text ? <p class="gate-text">{text}</p> : null}
        {view.phase === 'pair' && view.reason ? (
          <p class="callout" role="alert"><Icon name="warning" /><span>{view.reason}</span></p>
        ) : null}
        {view.phase === 'reload' ? (
          <Button class="primary wide" onClick={() => location.reload()}>Reload</Button>
        ) : view.phase === 'pair' ? (
          <form
            class="code-form"
            onSubmit={e => {
              e.preventDefault()
              error.set(r.ctl.submitCode(code.v))
              if (input.current) input.current.blur()
            }}
          >
            <label for="code" class="field-label">Six-digit code</label>
            <input
              id="code" ref={input} class="code-input" type="text" inputMode="numeric" pattern="[0-9 ]*" autocomplete="one-time-code"
              maxLength={7} value={code.v} placeholder="000000" aria-invalid={error.v ? 'true' : undefined}
              aria-describedby={error.v ? 'code-error' : undefined}
              onInput={e => {
                code.set(e.currentTarget.value.replace(/[^0-9 ]/g, '').slice(0, 7))
                error.set(null)
              }}
            />
            {error.v ? <p id="code-error" class="field-error">{error.v}</p> : null}
            <Button type="submit" class="primary wide" disabled={digits.length !== 6}>Connect</Button>
            {view.reason ? <Button class="quiet wide" onClick={() => r.ctl.retry()}>Try again</Button> : null}
          </form>
        ) : (
          <div class="gate-wait">
            <span class="spinner" aria-hidden="true" />
            <p role="status">{view.reason ?? (view.retryInMs !== null ? 'Trying again shortly' : 'One moment')}</p>
            {view.attempts >= 2 ? <Button class="quiet" onClick={() => r.ctl.retry()}>Try again now</Button> : null}
          </div>
        )}
      </div>
    </main>
  )
}

// ---- connected ------------------------------------------------------------------------------

function Main(p: { state: RemoteState }): JSX.Element {
  const view = useRemote().view
  const state = p.state
  const inputAllowed = state.settings.remoteInputEnabled
  const tab = useBox<Tab>(savedTab)
  const shown: Tab = tab.v === 'control' && !inputAllowed ? 'send' : tab.v
  const choose = (t: Tab): void => {
    tab.set(t)
    try {
      sessionStorage.setItem(TAB_STORAGE, t)
    } catch {
      // storage switched off
    }
    window.scrollTo(0, 0)
  }
  const offline = view.phase === 'offline'
  const playingFiles = state.selectedSource !== null && state.selectedSource.kind === 'media' && state.queue.playback.state === 'playing'
  return (
    <div class={`shell tab-${shown} ${offline ? 'is-offline' : ''}`}>
      <Header state={state} />
      {offline ? (
        <div class="offline-bar" role="status">
          <span class="spinner small" aria-hidden="true" />
          <span>{view.reason ? `${view.reason} Reconnecting.` : 'Connection lost. Reconnecting.'}</span>
        </div>
      ) : null}
      <Notices notices={state.notices} />
      <main class="content" aria-busy={offline}>
        {shown === 'send' ? <SendView state={state} /> : shown === 'files' ? <FilesView state={state} /> : <ControlView platform={state.platform} />}
      </main>
      <nav class="tabs" aria-label="Sections">
        <TabButton tab="send" current={shown} icon="send" label="Send" onChoose={choose} dot={isSending(state)} />
        <TabButton tab="files" current={shown} icon="files" label="Files" onChoose={choose} dot={playingFiles} />
        {inputAllowed ? <TabButton tab="control" current={shown} icon="trackpad" label="Control" onChoose={choose} /> : null}
      </nav>
    </div>
  )
}

function Header(p: { state: RemoteState }): JSX.Element {
  const view = useRemote().view
  const sending = isSending(p.state)
  const offline = view.phase === 'offline'
  return (
    <header class="top">
      <Mark />
      <div class="top-text">
        <span class="top-brand">Farscreen</span>
        <span class="top-host">{p.state.hostName || 'Computer'}</span>
      </div>
      <span class={`status-pill ${offline ? 'is-offline' : sending ? 'is-live' : ''}`}>
        <span class="status-dot" aria-hidden="true" />
        {offline ? 'Offline' : sending ? 'Sending' : 'Connected'}
      </span>
    </header>
  )
}

function TabButton(p: {
  tab: Tab
  current: Tab
  icon: IconName
  label: string
  onChoose(tab: Tab): void
  dot?: boolean
}): JSX.Element {
  const active = p.tab === p.current
  return (
    <button type="button" class={`tab ${active ? 'is-active' : ''}`} aria-current={active ? 'page' : undefined} onClick={() => p.onChoose(p.tab)}>
      <span class="tab-icon">
        <Icon name={p.icon} size={22} />
        {p.dot ? <span class="tab-dot" aria-hidden="true" /> : null}
      </span>
      <span>{p.label}</span>
    </button>
  )
}

const NOTICE_ICON: Record<Notice['level'], IconName> = { info: 'info', warning: 'warning', error: 'warning' }

function Notices(p: { notices: Notice[] }): JSX.Element | null {
  const r = useRemote()
  const shown = p.notices
    .filter(n => r.view.dismissed.indexOf(n.id) < 0)
    .sort((a, b) => b.at - a.at)
    .slice(0, 3)
  if (shown.length === 0) return null
  return (
    <div class="notices" aria-live="polite">
      {shown.map(n => (
        <div key={n.id} class={`notice level-${n.level}`} role={n.level === 'error' ? 'alert' : 'status'}>
          <Icon name={NOTICE_ICON[n.level]} />
          <p>{n.text}</p>
          <IconButton icon="close" label="Hide this message" class="notice-close" onClick={() => r.ctl.dismissNotice(n.id)} />
        </div>
      ))}
    </div>
  )
}

function Toasts(): JSX.Element {
  const r = useRemote()
  return (
    <div class="toasts" aria-live="assertive">
      {r.view.toasts.map(t => (
        <div key={t.id} class="toast" role="alert" onClick={() => r.ctl.closeToast(t.id)}>
          {t.text}
        </div>
      ))}
    </div>
  )
}
