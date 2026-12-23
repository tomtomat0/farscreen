/** "Send" view: what to send (with pictures), where to send it, and the controls of each session. */
import type { JSX } from 'preact'
import { useEffect } from 'preact/hooks'
import type { Command } from '../../shared/commands.ts'
import { portalSource } from '../../shared/model.ts'
import type { CaptureSource, Receiver, Session, SourceSpec } from '../../shared/model.ts'
import type { RemoteState } from '../../shared/web.ts'
import {
  canConnect, choosesOnComputer, describeReceiver, displayLabel, effectiveSource, fitFor, hasPicture, isSelected, isSending, pictureUrl, plural,
  previewIds, sessionFor, sortReceivers, sourcePhrase, specOf,
} from './logic.ts'
import { Button, Icon, IconButton, Picture, Slider, receiverIcon, useBox, useRemote } from './parts.tsx'
import type { IconName } from './parts.tsx'

const WINDOWS_SHOWN = 6

export function SendView(p: { state: RemoteState }): JSX.Element {
  const ctl = useRemote().ctl
  const previews = previewIds(p.state).join('\n')
  // Live pictures only while this view is on screen.
  useEffect(() => {
    ctl.setPreviews(previews ? previews.split('\n') : [])
  }, [previews])
  useEffect(() => () => ctl.setPreviews([]), [])
  return (
    <div class="view-body">
      <SendingCard state={p.state} />
      <Sources state={p.state} />
      <Receivers state={p.state} />
    </div>
  )
}

/** Runs a command and keeps a busy flag while it is underway. */
function useAction(): { busy: boolean; run(command: Command): void } {
  const ctl = useRemote().ctl
  const busy = useBox(false)
  return {
    busy: busy.v,
    run(command) {
      busy.set(true)
      void ctl.run(command).then(() => busy.set(false))
    },
  }
}

function SendingCard(p: { state: RemoteState }): JSX.Element | null {
  const stop = useAction()
  const state = p.state
  if (state.sessions.length === 0) return null
  const sending = isSending(state)
  const phrase = sourcePhrase(effectiveSource(state), state)
  return (
    <section class={`card sending-card ${sending ? 'is-live' : ''}`} aria-live="polite">
      <div class="sending-text">
        <span class="live-dot" aria-hidden="true" />
        <p>
          <strong>{sending ? 'Sending now' : 'Paused'}</strong>
          <span>{phrase} to {plural(state.sessions.length, 'screen', 'screens')}</span>
        </p>
      </div>
      <Button icon="stop" class="danger" disabled={stop.busy} onClick={() => stop.run({ type: 'sessions.stopAll' })}>
        Stop all
      </Button>
    </section>
  )
}

// ---- sources --------------------------------------------------------------------------------

function Sources(p: { state: RemoteState }): JSX.Element {
  const ctl = useRemote().ctl
  const allWindows = useBox(false)
  const refresh = useAction()
  const state = p.state
  const displays = state.sources.filter(s => s.kind === 'display')
  const windows = state.sources.filter(s => s.kind === 'window')
  const chosenWindow = windows.findIndex(w => isSelected(state, specOf(w)))
  let shownWindows = allWindows.v ? windows : windows.slice(0, WINDOWS_SHOWN)
  if (!allWindows.v && chosenWindow >= WINDOWS_SHOWN) shownWindows = shownWindows.concat(windows[chosenWindow])
  const select = (source: SourceSpec): void => {
    void ctl.run({ type: 'source.select', source })
  }
  const items = state.queue.items.length
  const sending = isSending(state)
  return (
    <section class="section" aria-labelledby="what-title">
      <div class="section-head">
        <h2 id="what-title">What to send</h2>
        <IconButton
          icon="refresh" label="Refresh the list" class={refresh.busy ? 'spin' : ''} disabled={refresh.busy}
          onClick={() => refresh.run({ type: 'sources.refresh' })}
        />
      </div>
      {choosesOnComputer(state)
        ? <p class="source-hint">The computer asks which screen or window to share when sending starts. Someone has to choose it there, not on this phone.</p>
        : null}
      <div class="source-grid">
        {displays.map((s, i) => (
          <SourceCard key={s.sourceId} source={s} label={displayLabel(s, i, displays.length)} state={state} onSelect={select} />
        ))}
      </div>
      <div class="chip-row">
        <SourceChip
          icon="sound" label="Sound" detail="No picture"
          selected={isSelected(state, { kind: 'audio' })} live={sending} onClick={() => select({ kind: 'audio' })}
        />
        <SourceChip
          icon="files" label="Files" detail={items === 0 ? 'None added yet' : plural(items, 'file', 'files')}
          selected={isSelected(state, { kind: 'media' })} live={sending} onClick={() => select({ kind: 'media' })}
        />
      </div>
      {windows.length > 0 ? (
        <div>
          <h3 class="sub-head">Windows</h3>
          <div class="source-grid windows">
            {shownWindows.map(s => <SourceCard key={s.sourceId} source={s} label={s.name || 'Window'} state={state} onSelect={select} />)}
          </div>
          {windows.length > WINDOWS_SHOWN ? (
            <button type="button" class="link-button" onClick={() => allWindows.set(!allWindows.v)}>
              {allWindows.v ? 'Show fewer windows' : `Show all ${windows.length} windows`}
            </button>
          ) : null}
        </div>
      ) : null}
    </section>
  )
}

function SourceCard(p: {
  source: CaptureSource
  label: string
  state: RemoteState
  onSelect(source: SourceSpec): void
}): JSX.Element {
  const view = useRemote().view
  const source = p.source
  const spec = specOf(source)
  const selected = isSelected(p.state, spec)
  const live = selected && isSending(p.state)
  const thumb = portalSource(source) ? '' : pictureUrl('thumb', source.sourceId, view.key, source.thumbVersion)
  const version = view.previews[source.sourceId]
  const src = version !== undefined ? pictureUrl('preview', source.sourceId, view.key, version) : thumb
  return (
    <button
      type="button" class={`source-card ${selected ? 'is-selected' : ''} ${live ? 'is-live' : ''}`} aria-pressed={selected}
      onClick={() => p.onSelect(spec)}
    >
      <span class="source-picture">
        {hasPicture(p.state, source) ? <Picture src={src} fallback={thumb} alt="" /> : <span class="picture-empty" aria-hidden="true" />}
        <span class="source-kind"><Icon name={source.kind === 'display' ? 'display' : 'window'} size={16} /></span>
        {live ? <span class="badge live">Sending</span> : selected ? <span class="badge"><Icon name="check" size={14} />Chosen</span> : null}
      </span>
      <span class={portalSource(source) ? 'source-name whole' : 'source-name'}>{p.label}</span>
    </button>
  )
}

function SourceChip(p: {
  icon: IconName
  label: string
  detail?: string
  selected: boolean
  live: boolean
  onClick(): void
}): JSX.Element {
  const live = p.selected && p.live
  return (
    <button type="button" class={`source-chip ${p.selected ? 'is-selected' : ''} ${live ? 'is-live' : ''}`} aria-pressed={p.selected} onClick={p.onClick}>
      <Icon name={p.icon} />
      <span class="chip-text">
        <span>{p.label}</span>
        {p.detail ? <small>{p.detail}</small> : null}
      </span>
      {live ? <span class="badge live chip-badge">Sending</span> : p.selected ? <span class="chip-check"><Icon name="check" size={16} /></span> : null}
    </button>
  )
}

// ---- receivers ------------------------------------------------------------------------------

function Receivers(p: { state: RemoteState }): JSX.Element {
  const scan = useAction()
  const receivers = sortReceivers(p.state)
  return (
    <section class="section" aria-labelledby="where-title">
      <div class="section-head">
        <h2 id="where-title">Screens and speakers</h2>
        <IconButton
          icon="refresh" label="Look for screens again" class={scan.busy ? 'spin' : ''} disabled={scan.busy}
          onClick={() => scan.run({ type: 'discovery.rescan' })}
        />
      </div>
      {receivers.length === 0 ? (
        <p class="empty">
          No screens found yet. Open the Farscreen receiver page on a TV or computer, or switch on a TV or speaker on the same network.
        </p>
      ) : (
        <ul class="receiver-list">
          {receivers.map(r => <ReceiverRow key={r.id} receiver={r} session={sessionFor(p.state, r.id)} state={p.state} />)}
        </ul>
      )}
    </section>
  )
}

function ReceiverRow(p: { receiver: Receiver; session: Session | undefined; state: RemoteState }): JSX.Element {
  const action = useAction()
  const receiver = p.receiver
  const session = p.session
  const fit = fitFor(receiver, effectiveSource(p.state), p.state.queue)
  const line = describeReceiver(receiver, session, fit)
  const live = session !== undefined && session.state === 'active'
  const controls = session !== undefined && (session.state === 'active' || session.state === 'paused')
  return (
    <li class={`receiver ${session ? 'has-session' : ''} ${live ? 'is-live' : ''} ${!receiver.online && !session ? 'is-off' : ''}`}>
      <div class="receiver-main">
        <span class="receiver-icon"><Icon name={receiverIcon(receiver)} /></span>
        <div class="receiver-text">
          <p class="receiver-name">{receiver.name}</p>
          <p class={`receiver-line tone-${line.tone}`}>{line.text}</p>
        </div>
        {session ? (
          <Button class="quiet" disabled={action.busy} onClick={() => action.run({ type: 'receiver.disconnect', receiverId: receiver.id })}>
            Stop
          </Button>
        ) : (
          <Button
            class="primary" disabled={action.busy || !canConnect(receiver, fit)}
            onClick={() => action.run({ type: 'receiver.connect', receiverId: receiver.id })}
          >
            {action.busy ? 'Connecting' : 'Connect'}
          </Button>
        )}
      </div>
      {controls && session ? <SessionControls receiver={receiver} session={session} /> : null}
    </li>
  )
}

function SessionControls(p: { receiver: Receiver; session: Session }): JSX.Element {
  const ctl = useRemote().ctl
  const receiver = p.receiver
  const session = p.session
  const paused = session.state === 'paused'
  const hasVolume = session.volume !== null && receiver.capabilities.volume
  const level = Math.round((session.volume ?? 0) * 100)
  const setLevel = (v: number): void =>
    ctl.runLatest(`volume:${receiver.id}`, { type: 'receiver.setVolume', receiverId: receiver.id, level: Math.max(0, Math.min(1, v / 100)) })
  return (
    <div class="session-controls">
      <IconButton
        icon={paused ? 'play' : 'pause'} label={paused ? `Resume ${receiver.name}` : `Pause ${receiver.name}`}
        onClick={() => void ctl.run({ type: paused ? 'session.resume' : 'session.pause', receiverId: receiver.id })}
      />
      {hasVolume ? (
        <div class="volume-row">
          <IconButton
            icon={session.muted ? 'muted' : 'volume'} pressed={session.muted}
            label={session.muted ? `Turn sound on for ${receiver.name}` : `Mute ${receiver.name}`}
            onClick={() => void ctl.run({ type: 'receiver.setMuted', receiverId: receiver.id, muted: !session.muted })}
          />
          <Slider
            class="volume" value={level} max={100} step={1} label={`Volume of ${receiver.name}`} valueText={`${level} percent`}
            onPreview={setLevel} onCommit={setLevel}
          />
        </div>
      ) : (
        <span class="session-note">{paused ? 'The screen keeps the last picture' : 'Volume is set on the device'}</span>
      )}
    </div>
  )
}
