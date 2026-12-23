/**
 * The tray panel. It reads from top to bottom like a sentence: "Send <this> … to <there>".
 * While sending, an amber line runs from the preview down to every device that receives it.
 */
import type { JSX } from 'preact'
import { useEffect, useRef, useState } from 'preact/hooks'
import type { Receiver, Session } from '../shared/model.ts'
import {
  bluetoothNote, describeReceiver, describeSession, effectiveSource, findCapture, fitFor, groupReceivers, isSending, missingNote, playOnDrop, portalNote,
  sourcePhrase, targetPhrase,
} from './logic.ts'
import { Player, QueueSheet } from './media.tsx'
import { FirewallWarning, UpdateReady, Icon, IconButton, Mark, receiverIcon, Slider, Thumb, useApp } from './parts.tsx'
import { AddDeviceSheet, AuthDialog, RemoteSheet, SourceSheet } from './sheets.tsx'

type Page = 'source' | 'queue' | 'add' | 'remote'

export function Panel(): JSX.Element {
  const { state, run } = useApp()
  const [page, setPage] = useState<Page | null>(null)
  const close = (): void => setPage(null)
  const covered = page !== null || state.authPrompt !== null
  const lists = groupReceivers(state)
  const sending = isSending(state.sessions)
  const source = effectiveSource(state)
  const target = targetPhrase(lists)
  const bluetooth = bluetoothNote(state)

  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== 'Escape' || e.defaultPrevented) return
      // WebKitGTK passes a key that nobody handled on to its window, and when that is hidden by then
      // it swallows the first key after the panel is shown again.
      e.preventDefault()
      void run({ type: 'app.hidePanel' }, true)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [run])

  return (
    <FileDrop>
      <div class={sending ? 'panel sending' : 'panel'}>
        <div class="front" inert={covered}>
          <header class={state.panelPinned ? 'bar movable' : 'bar'}>
            <Mark />
            <span class="app-name">Farscreen</span>
            <IconButton
              class="untitled" icon="pin" size={18} label={state.panelPinned ? 'Close this panel when you click elsewhere' : 'Keep this panel open'} pressed={!!state.panelPinned}
              onClick={() => void run({ type: 'app.setPanelPinned', pinned: !state.panelPinned })}
            />
            <IconButton icon="settings" size={18} label="Settings" onClick={() => void run({ type: 'app.openSettings' })} />
            <IconButton class="untitled" icon="close" size={18} label="Close" onClick={() => void run({ type: 'app.hidePanel' })} />
          </header>

          <main class="flow">
            <Notices />
            <h1 class="phrase">
              <span>{sending ? 'Sending' : 'Send'}</span>
              <button type="button" class="pick" onClick={() => setPage('source')} aria-label={`${sourcePhrase(source, state)}. Choose something else`}>
                <span class="pick-name">{sourcePhrase(source, state)}</span>
                <Icon name="down" size={16} />
              </button>
            </h1>
            <What onChoose={() => setPage('source')} onOpenQueue={() => setPage('queue')} />

            <div class="to">
              <h2 class="phrase">
                to <span class={target ? undefined : 'muted'}>{target || 'a device'}</span>
              </h2>
              {state.sessions.length > 0 && (
                <button type="button" class="button quiet" onClick={() => void run({ type: 'sessions.stopAll' })}>
                  <Icon name="stop" size={14} /> {state.sessions.length > 1 ? 'Stop all' : 'Stop'}
                </button>
              )}
              <IconButton
                icon="refresh" size={18} label={state.scanning ? 'Searching for devices' : 'Search again'} disabled={state.scanning}
                class={state.scanning ? 'turning' : ''} onClick={() => void run({ type: 'discovery.rescan' })}
              />
            </div>

            {lists.connected.length > 0 && (
              <ul class="lit-list" aria-label="Connected devices">
                {lists.connected.map(c => <SessionRow key={c.session.id} {...c} />)}
              </ul>
            )}
            {lists.groups.map(g => (
              <section key={g.title} class="receiver-group" aria-label={g.title}>
                <h3>{g.title}</h3>
                <ul>{g.receivers.map(r => <ReceiverRow key={r.id} receiver={r} />)}</ul>
              </section>
            ))}
            {lists.groups.length === 0 && lists.connected.length === 0 && (
              <div class="blank">
                <p>{state.scanning ? 'Looking for TVs and speakers…' : 'No devices found.'}</p>
                <p class="muted">
                  They must be switched on and in the same network as this computer. Anything with a web browser works too: add it below.
                </p>
              </div>
            )}
            {bluetooth && <p class="muted list-note">{bluetooth}</p>}
          </main>

          <footer class="foot">
            <button type="button" class="button quiet" onClick={() => setPage('add')}><Icon name="add" size={18} /> Add a device</button>
            <button type="button" class="button quiet" onClick={() => setPage('remote')}>
              <Icon name="phone" size={18} /> Phone remote{state.remotes > 0 ? ` (${state.remotes})` : ''}
            </button>
          </footer>
        </div>

        <div class="cover" inert={state.authPrompt !== null}>
          {page === 'source' && <SourceSheet onClose={close} />}
          {page === 'queue' && <QueueSheet onClose={close} />}
          {page === 'add' && <AddDeviceSheet onClose={close} />}
          {page === 'remote' && <RemoteSheet onClose={close} />}
        </div>
        {state.authPrompt && <AuthDialog key={`${state.authPrompt.receiverId}:${state.authPrompt.kind}`} prompt={state.authPrompt} />}
      </div>
    </FileDrop>
  )
}

// ---- what -----------------------------------------------------------------------------------

function What({ onChoose, onOpenQueue }: { onChoose(): void; onOpenQueue(): void }): JSX.Element {
  const { state, run } = useApp()
  const source = effectiveSource(state)
  if (source?.kind === 'media') return <Player onOpenQueue={onOpenQueue} />

  const capture = findCapture(source, state.sources)
  const withSound = state.settings.sendAudio
  // Receivers that show the picture without its sound (never claim sound they do not get).
  const silentOn = withSound
    ? state.sessions.filter(s => s.withSound === false).map(s => state.receivers.find(r => r.id === s.receiverId)?.name ?? 'a receiver')
    : []
  const soundLabel = !withSound ? 'Without sound' : silentOn.length ? `No sound on ${silentOn.join(', ')}` : 'With sound'
  let picture: JSX.Element
  let detail: string
  if (source?.kind === 'audio') {
    picture = <span class="thumb large"><SoundBars /></span>
    detail = state.settings.muteLocalAudio ? 'Speakers here are silent while sending' : 'Everything this computer plays'
  } else if (capture) {
    picture = <Thumb source={capture} large />
    detail =
      portalNote(source, state)
      ?? (capture.width && capture.height ? `${capture.width} × ${capture.height}` : capture.kind === 'display' ? 'Whole screen' : 'One window')
  } else {
    picture = <span class="thumb large"><span class="thumb-text">{missingNote(source, state)}</span></span>
    detail = ''
  }
  return (
    <>
      <button type="button" class="preview" onClick={onChoose} aria-label="Choose what to send">
        {picture}
        <span class="preview-change">Change</span>
      </button>
      <div class="what-detail">
        <span>{detail}</span>
        {source && source.kind !== 'audio' && (
          <button
            type="button" class="button quiet" aria-pressed={withSound}
            onClick={() => void run({ type: 'settings.update', patch: { sendAudio: !withSound } })}
          >
            <Icon name={withSound && !silentOn.length ? 'volume' : 'muted'} size={16} /> {soundLabel}
          </button>
        )}
      </div>
    </>
  )
}

function SoundBars(): JSX.Element {
  const heights = [10, 22, 38, 26, 54, 72, 48, 84, 60, 92, 66, 40, 78, 50, 30, 44, 24, 12]
  return (
    <svg class="sound-bars" viewBox="0 0 180 100" aria-hidden="true">
      {heights.map((h, i) => <rect key={i} x={i * 10 + 2.5} y={50 - h / 2} width="5" height={h} rx="2.5" />)}
    </svg>
  )
}

// ---- where ----------------------------------------------------------------------------------

function ReceiverRow({ receiver }: { receiver: Receiver }): JSX.Element {
  const { state, run } = useApp()
  const [busy, setBusy] = useState(false)
  const source = effectiveSource(state)
  const fit = fitFor(receiver, source, state.queue)
  const usable = fit.ok && receiver.online && !busy
  return (
    <li class={receiver.online ? 'receiver' : 'receiver offline'}>
      <button
        type="button" class="row" aria-disabled={!usable}
        onClick={async () => {
          if (!usable) return
          setBusy(true)
          // Before the first choice the main display is shown as the source, so send exactly that.
          await run({ type: 'receiver.connect', receiverId: receiver.id, ...(state.selectedSource || !source ? {} : { source }) })
          setBusy(false)
        }}
      >
        <Icon name={receiverIcon(receiver)} size={22} />
        <span class="row-text">
          <span class="row-name">{receiver.name}</span>
          <span class="row-note">{describeReceiver(receiver, fit, source)}</span>
        </span>
        {usable && <span class="row-action">Send</span>}
      </button>
      {!receiver.online && (receiver.pinned || receiver.source === 'manual') && (
        <IconButton icon="remove" size={16} label={`Forget ${receiver.name}`} onClick={() => void run({ type: 'receiver.forget', receiverId: receiver.id })} />
      )}
    </li>
  )
}

function SessionRow({ session, receiver }: { session: Session; receiver: Receiver | undefined }): JSX.Element {
  const { run } = useApp()
  const { receiverId } = session
  const name = receiver?.name ?? 'Device'
  const failed = session.state === 'error'
  const up = session.state === 'active' || session.state === 'paused'
  const paused = session.state === 'paused'
  const [preview, setPreview] = useState<number | null>(null)
  const percent = Math.round((preview ?? session.volume ?? 0) * 100)
  return (
    <li class={`lit ${session.state}`}>
      <div class="lit-head">
        <Icon name={failed ? 'warning' : receiverIcon(receiver)} size={22} />
        <span class="row-text">
          <span class="row-name">{name}</span>
          <span class="row-note" role="status">{describeSession(session)}</span>
        </span>
        {failed && (
          <button type="button" class="button" onClick={() => void run({ type: 'receiver.connect', receiverId })}>Try again</button>
        )}
        {up && session.source.kind !== 'media' && (
          <IconButton
            icon={paused ? 'play' : 'pause'} size={18} label={paused ? `Resume on ${name}` : `Pause on ${name}`}
            onClick={() => void run({ type: paused ? 'session.resume' : 'session.pause', receiverId })}
          />
        )}
        <IconButton
          icon={failed ? 'close' : 'stop'} size={18} label={failed ? `Dismiss ${name}` : `Stop sending to ${name}`}
          onClick={() => void run({ type: 'receiver.disconnect', receiverId })}
        />
      </div>
      {up && session.volume !== null && (
        <div class="volume">
          <IconButton
            icon={session.muted ? 'muted' : 'volume'} size={18} pressed={session.muted} label={session.muted ? `Unmute ${name}` : `Mute ${name}`}
            onClick={() => void run({ type: 'receiver.setMuted', receiverId, muted: !session.muted })}
          />
          <Slider
            value={session.volume} max={1} step={0.01} live label={`Volume of ${name}`} valueText={`${percent} percent`} onPreview={setPreview}
            onCommit={level => void run({ type: 'receiver.setVolume', receiverId, level }, true)}
          />
          <span class="time">{percent}</span>
        </div>
      )}
    </li>
  )
}

// ---- messages and dropped files ---------------------------------------------------------------

export function Notices(): JSX.Element {
  return (
    <div class="notices" aria-live="polite">
      <FirewallWarning />
      <UpdateReady />
      <NoticeList />
    </div>
  )
}

export function NoticeList(): JSX.Element {
  const { state, run } = useApp()
  return (
    <>
      {state.notices.map(n => {
        const from = n.receiverId ? state.receivers.find(r => r.id === n.receiverId)?.name : undefined
        return (
          <div key={n.id} class={`notice ${n.level}`}>
            <Icon name={n.level === 'info' ? 'info' : 'warning'} />
            <p>{from && !n.text.includes(from) ? <strong>{from}: </strong> : null}{n.text}</p>
            <IconButton icon="close" size={14} label="Dismiss" onClick={() => void run({ type: 'notice.dismiss', noticeId: n.id }, true)} />
          </div>
        )
      })}
    </>
  )
}

const hasFiles = (e: DragEvent): boolean => !!e.dataTransfer && [...e.dataTransfer.types].includes('Files')

/** Accepts files dropped anywhere on the window. */
export function FileDrop({ children }: { children: JSX.Element }): JSX.Element {
  const { state, run } = useApp()
  const [over, setOver] = useState(false)
  const latest = useRef({ state, run })
  latest.current = { state, run }

  useEffect(() => {
    const onOver = (e: DragEvent): void => {
      if (!hasFiles(e)) return
      e.preventDefault()
      if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy'
      setOver(true)
    }
    const onLeave = (e: DragEvent): void => {
      if (!e.relatedTarget) setOver(false)
    }
    const onDrop = async (e: DragEvent): Promise<void> => {
      if (!hasFiles(e)) return
      e.preventDefault()
      setOver(false)
      const { state, run } = latest.current
      const paths = [...(e.dataTransfer?.files ?? [])].map(f => window.farscreen.pathForFile(f)).filter(Boolean)
      if (paths.length === 0) return
      const play = playOnDrop(state)
      const added = await run({ type: 'media.add', paths, play })
      if (added.ok && !play && state.selectedSource?.kind !== 'media') await run({ type: 'source.select', source: { kind: 'media' } })
    }
    window.addEventListener('dragover', onOver)
    window.addEventListener('dragleave', onLeave)
    window.addEventListener('drop', onDrop)
    return () => {
      window.removeEventListener('dragover', onOver)
      window.removeEventListener('dragleave', onLeave)
      window.removeEventListener('drop', onDrop)
    }
  }, [])

  return (
    <>
      {children}
      {over && <div class="drop-hint"><Icon name="file" size={32} /><p>Drop to add to your files</p></div>}
    </>
  )
}
