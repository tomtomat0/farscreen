/** Pages that slide over the panel: choosing a source, adding devices, pairing, and the code prompt. */
import type { JSX } from 'preact'
import { useEffect, useRef, useState } from 'preact/hooks'
import { portalSource, sameSource } from '../shared/model.ts'
import { portalChoice } from '../shared/sources.ts'
import type { AuthPrompt, CaptureSource, SourceSpec } from '../shared/model.ts'
import { effectiveSource, extendedDisplayNote, extendedDisplayWarning, remoteInputHelp, specOf } from './logic.ts'
import { NoticeList } from './panel.tsx'
import { CopyText, FirewallUnread, FirewallWarning, Icon, IconButton, Qr, Sheet, Switch, Thumb, useApp } from './parts.tsx'

// ---- what to send ---------------------------------------------------------------------------

export function SourceSheet({ onClose }: { onClose(): void }): JSX.Element {
  const { state, run } = useApp()
  const chosen = effectiveSource(state)
  const displays = state.sources.filter(s => s.kind === 'display')
  const windows = state.sources.filter(s => s.kind === 'window')
  // On Wayland the desktop's own dialog picks: there is no list to show.
  const asks = displays.some(s => portalSource(s))

  const choose = async (source: SourceSpec): Promise<void> => {
    if ((await run({ type: 'source.select', source })).ok) onClose()
  }
  const tile = (s: CaptureSource): JSX.Element => {
    const selected = sameSource(specOf(s), chosen)
    return (
      <li key={s.sourceId}>
        <button type="button" class="tile" aria-pressed={selected} data-autofocus={selected || undefined} title={s.name} onClick={() => void choose(specOf(s))}>
          <Thumb source={s} />
          <span class={portalSource(s) ? 'tile-name whole' : 'tile-name'}>{s.name}</span>
        </button>
      </li>
    )
  }

  return (
    <Sheet
      title="What do you want to send?" onClose={onClose}
      action={<IconButton icon="refresh" label="Update the list" onClick={() => void run({ type: 'sources.refresh' })} />}
    >
      <ul class="choices">
        <li>
          <button type="button" class="choice" aria-pressed={chosen?.kind === 'audio'} onClick={() => void choose({ kind: 'audio' })}>
            <Icon name="sound" size={24} />
            <span class="row-text">
              <span class="row-name">Computer sound</span>
              <span class="row-note">Everything you hear, no picture</span>
            </span>
          </button>
        </li>
        <li>
          <button type="button" class="choice" aria-pressed={chosen?.kind === 'media'} onClick={() => void choose({ kind: 'media' })}>
            <Icon name="file" size={24} />
            <span class="row-text">
              <span class="row-name">Files</span>
              <span class="row-note">Video, music and pictures</span>
            </span>
          </button>
        </li>
      </ul>

      <h3>{asks && portalChoice(displays) !== 'screen' ? 'Screens and windows' : 'Screens'}</h3>
      {asks && <p class="muted">Your desktop asks which {portalChoice(displays)} to share when sending starts.</p>}
      {displays.length > 0 ? <ul class="tiles">{displays.map(tile)}</ul> : <p class="muted">No screens were found.</p>}
      {!displays.some(s => portalSource(s) === 'virtual') && <ExtendedDisplay />}

      {!asks && <h3>Windows</h3>}
      {windows.length > 0
        ? <ul class="tiles">{windows.map(tile)}</ul>
        : !asks && <p class="muted">No open windows. Minimised windows are not listed; restore the one you want, then update the list.</p>}
    </Sheet>
  )
}

/** Extra desktop that exists only on the receiver. */
export function ExtendedDisplay({ full }: { full?: boolean }): JSX.Element {
  const { state, run } = useApp()
  const [busy, setBusy] = useState(false)
  // Switching the screen while something is sent waits for a yes.
  const [asking, setAsking] = useState<{ on: boolean; question: string } | null>(null)
  const v = state.virtualDisplay
  const act = async (type: 'virtualDisplay.enable' | 'virtualDisplay.disable' | 'virtualDisplay.refresh'): Promise<void> => {
    setAsking(null)
    setBusy(true)
    const result = await run({ type })
    if (result.ok && type !== 'virtualDisplay.refresh') await run({ type: 'sources.refresh' }, true)
    setBusy(false)
  }
  const toggle = (on: boolean): void => {
    const question = extendedDisplayWarning(state, on, state.platform)
    if (question) setAsking({ on, question })
    else void act(on ? 'virtualDisplay.enable' : 'virtualDisplay.disable')
  }
  const text = asking?.question ?? extendedDisplayNote(v, state.platform, full === true)
  return (
    <div class="extend">
      <Icon name="extend" size={24} />
      <div class="row-text">
        <span class="row-name">Extra screen</span>
        <span class="row-note" role={asking ? 'alert' : undefined}>{text}</span>
      </div>
      {v.controllable && asking ? (
        <div class="field-row">
          <button type="button" class="button" onClick={() => setAsking(null)}>Cancel</button>
          <button type="button" class="button primary" onClick={() => void act(asking.on ? 'virtualDisplay.enable' : 'virtualDisplay.disable')}>
            {asking.on ? 'Add it' : 'Remove it'}
          </button>
        </div>
      ) : v.controllable ? (
        <Switch checked={v.active} disabled={busy} label="Extra screen" onChange={toggle} />
      ) : state.platform === 'linux' && !full ? null : full || v.driverInstalled ? (
        <button type="button" class="button quiet" disabled={busy} onClick={() => void act('virtualDisplay.refresh')}>Check again</button>
      ) : (
        <button type="button" class="button quiet" onClick={() => void run({ type: 'app.openSettings', section: 'display' })}>Set up</button>
      )}
    </div>
  )
}

// ---- where it goes --------------------------------------------------------------------------

export function BrowserCard(): JSX.Element {
  const { state, run } = useApp()
  const { receiverUrl, baseUrls } = state.server
  if (!receiverUrl) {
    return (
      <div class="blank">
        <p>This computer has no network connection other devices could use.</p>
        <p class="muted">Connect to the same network as the device you want to send to.</p>
      </div>
    )
  }
  return (
    <div class="card qr-card">
      <Qr text={receiverUrl} label="QR code of the receiver page" />
      <div>
        <p>Open this address on a TV, tablet, phone or computer in the same network. It then appears in your list of devices.</p>
        <CopyText text={receiverUrl} what="address" />
        {baseUrls.length > 1 && <p class="muted">If that does not load, try {baseUrls.slice(1, 4).map(u => `${u}/`).join(' or ')}</p>}
        <button type="button" class="link" onClick={() => void run({ type: 'app.openReceiverPage' })}>Try it on this computer</button>
      </div>
    </div>
  )
}

export function AddDeviceSheet({ onClose }: { onClose(): void }): JSX.Element {
  const { state, run } = useApp()
  return (
    <Sheet title="Add a device" onClose={onClose}>
      <FirewallWarning />
      <FirewallUnread />
      <h3>Any device with a browser</h3>
      <BrowserCard />
      <h3>By its address</h3>
      <AddByAddress onAdded={onClose} />
      {state.platform !== 'linux' && (
        <>
          <h3>Wireless display (Miracast)</h3>
          <div class="card">
            <p>Windows connects to these screens by itself. Farscreen can open the Windows list for you.</p>
            <button type="button" class="button" onClick={() => void run({ type: 'app.openSystemCast' })}>
              <Icon name="wireless" size={18} /> Open the Windows list
            </button>
          </div>
        </>
      )}
    </Sheet>
  )
}

export function AddByAddress({ onAdded }: { onAdded?(): void }): JSX.Element {
  const { run } = useApp()
  const [address, setAddress] = useState('')
  const [state, setState] = useState<{ busy: boolean; error?: string }>({ busy: false })
  return (
    <form
      class="card"
      onSubmit={async e => {
        e.preventDefault()
        const value = address.trim()
        if (!value || state.busy) return
        setState({ busy: true })
        const result = await run({ type: 'receiver.addByAddress', address: value }, true)
        setState({ busy: false, error: result.ok ? undefined : (result.error ?? 'Nothing was found at this address.') })
        if (!result.ok) return
        setAddress('')
        onAdded?.()
      }}
    >
      <label for="address">If a TV or speaker does not show up by itself, type its IP address. You find it in the network settings of the device.</label>
      <div class="field-row">
        <input
          id="address" type="text" placeholder="192.168.1.50" value={address} autocomplete="off" spellcheck={false} maxLength={253}
          aria-invalid={state.error ? 'true' : undefined} aria-describedby={state.error ? 'address-error' : undefined}
          onInput={e => setAddress(e.currentTarget.value)}
        />
        <button type="submit" class="button primary" disabled={state.busy || !address.trim()}>{state.busy ? 'Looking…' : 'Add'}</button>
      </div>
      {state.error && <p id="address-error" class="bad" role="alert">{state.error}</p>}
    </form>
  )
}

// ---- phone remote ---------------------------------------------------------------------------

export function RemoteCard(): JSX.Element {
  const { state, run } = useApp()
  const { remoteUrl, remoteCode } = state.server
  const showing = state.settings.remoteEnabled && !!remoteUrl
  // Typed codes are only taken while someone can see this card (and for a while after).
  useEffect(() => {
    if (!showing) return undefined
    const tell = (): void => void run({ type: 'remote.setCodeEntryOpen', open: document.visibilityState === 'visible' })
    tell()
    // The panel is hidden rather than closed, which leaves this card mounted.
    document.addEventListener('visibilitychange', tell)
    return () => {
      document.removeEventListener('visibilitychange', tell)
      void run({ type: 'remote.setCodeEntryOpen', open: false })
    }
  }, [showing])
  if (!state.settings.remoteEnabled) {
    return (
      <div class="blank">
        <p>The phone remote is switched off.</p>
        <button type="button" class="button primary" onClick={() => void run({ type: 'settings.update', patch: { remoteEnabled: true } })}>Switch it on</button>
      </div>
    )
  }
  if (!remoteUrl) return <div class="blank"><p>This computer has no network connection your phone could use.</p></div>
  // The QR code carries the pairing key; the address to type by hand does not need it.
  const plain = remoteUrl.split(/[?#]/)[0].replace('http://', '')
  return (
    <div class="card qr-card">
      <Qr text={remoteUrl} label="QR code that pairs your phone" />
      <div>
        <p>Scan this with your phone’s camera. The phone must be in the same network.</p>
        <p class="muted">Or open {plain} and type this code:</p>
        <p class="code" aria-label={`Code ${[...remoteCode].join(' ')}`}>{remoteCode.replace(/^(\d{3})(\d{3})$/, '$1 $2')}</p>
      </div>
    </div>
  )
}

export function RemoteSheet({ onClose }: { onClose(): void }): JSX.Element {
  const { state } = useApp()
  return (
    <Sheet title="Phone remote" onClose={onClose}>
      <FirewallWarning />
      <FirewallUnread />
      <p class="muted">Choose what to send and where, and control playback from your phone.</p>
      <RemoteCard />
      {state.settings.remoteEnabled && <RemoteOptions />}
      {/* What the desktop says to the switch above. */}
      {state.sources.some(s => portalSource(s)) && <div class="notices" aria-live="polite"><NoticeList /></div>}
    </Sheet>
  )
}

export function RemoteOptions(): JSX.Element {
  const { state, run } = useApp()
  return (
    <>
      <div class="setting">
        <div>
          <span class="setting-name">Let phones move the pointer and type</span>
          <span class="setting-help" id="remote-input-help">{remoteInputHelp(state)}</span>
        </div>
        <Switch
          checked={state.settings.remoteInputEnabled} label="Let phones move the pointer and type" describedBy="remote-input-help"
          onChange={remoteInputEnabled => void run({ type: 'settings.update', patch: { remoteInputEnabled } })}
        />
      </div>
      <div class="setting">
        <div>
          <span class="setting-name">{state.remotes === 0 ? 'No phone connected' : state.remotes === 1 ? '1 phone connected' : `${state.remotes} phones connected`}</span>
          <span class="setting-help">A new code disconnects every phone.</span>
        </div>
        <button type="button" class="button" onClick={() => void run({ type: 'remote.resetPairing' })}>New code</button>
      </div>
    </>
  )
}

// ---- code or password -----------------------------------------------------------------------

const PIN_INPUT = { type: 'text', inputMode: 'numeric' } as const
const PASSWORD_INPUT = { type: 'password' } as const

export function AuthDialog({ prompt }: { prompt: AuthPrompt }): JSX.Element {
  const { state, run } = useApp()
  const [secret, setSecret] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | undefined>()
  const name = state.receivers.find(r => r.id === prompt.receiverId)?.name ?? 'The device'
  const pin = prompt.kind === 'pin'
  const problem = busy ? undefined : (error ?? prompt.error)
  const input = useRef<HTMLInputElement>(null)
  useEffect(() => {
    if (!busy) input.current?.focus()
  }, [busy])
  const cancel = (): void => void run({ type: 'receiver.cancelAuth', receiverId: prompt.receiverId }, true)

  return (
    <div class="veil" role="dialog" aria-modal="true" aria-labelledby="auth-title">
      <form
        class="dialog"
        onKeyDown={e => {
          if (e.key !== 'Escape') return
          e.stopPropagation()
          cancel()
        }}
        onSubmit={async e => {
          e.preventDefault()
          const value = pin ? secret.replace(/\s/g, '') : secret
          if (!value || busy) return
          setBusy(true)
          setError(undefined)
          const result = await run({ type: 'receiver.submitAuth', receiverId: prompt.receiverId, secret: value }, true)
          setBusy(false)
          if (!result.ok) setError(result.error)
          setSecret('')
        }}
      >
        <h2 id="auth-title">{pin ? `Type the code shown on ${name}` : `Password for ${name}`}</h2>
        <p class="muted">{pin ? 'You only need to do this once.' : 'Farscreen keeps it encrypted on this computer.'}</p>
        <input
          ref={input}
          class={pin ? 'pin' : undefined} {...(pin ? PIN_INPUT : PASSWORD_INPUT)} autocomplete="off"
          maxLength={pin ? 12 : 128} value={secret} aria-label={pin ? 'Code' : 'Password'}
          aria-invalid={problem ? 'true' : undefined} aria-describedby={problem ? 'auth-error' : undefined}
          onInput={e => setSecret(e.currentTarget.value)}
        />
        {problem && <p id="auth-error" class="bad" role="alert">{problem}</p>}
        <div class="dialog-buttons">
          <button type="button" class="button" onClick={cancel}>Cancel</button>
          <button type="submit" class="button primary" disabled={busy || !secret.trim()}>{busy ? 'Checking…' : 'Connect'}</button>
        </div>
      </form>
    </div>
  )
}
