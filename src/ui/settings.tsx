/** The settings window: one page per topic, changes apply at once. */
import type { ComponentChildren, JSX } from 'preact'
import { useEffect, useId, useRef, useState } from 'preact/hooks'
import { portalSource } from '../shared/model.ts'
import type { Settings, UpdateInfo } from '../shared/model.ts'
import { HeldKeys, lastChecked, linuxUpdateHelp, releasePage, REPO_URL, shortcutClash, shortcutFrom, shortcutLabel, showReachable } from './logic.ts'
import { CopyText, FirewallCommands, FirewallUnread, HelpLink, Icon, IconButton, Mark, receiverIcon, Slider, Switch, useApp } from './parts.tsx'
import type { IconName } from './parts.tsx'
import { Notices } from './panel.tsx'
import { AddByAddress, BrowserCard, ExtendedDisplay, RemoteCard, RemoteOptions } from './sheets.tsx'

type BooleanKey = { [K in keyof Settings]: Settings[K] extends boolean ? K : never }[keyof Settings]

const SECTIONS: Array<{ id: string; title: string; icon: IconName; page: () => JSX.Element }> = [
  { id: 'general', title: 'General', icon: 'settings', page: General },
  { id: 'picture', title: 'Picture and sound', icon: 'display', page: Picture },
  { id: 'files', title: 'Files', icon: 'file', page: Files },
  { id: 'devices', title: 'Devices', icon: 'tv', page: Devices },
  { id: 'remote', title: 'Phone remote', icon: 'phone', page: Remote },
  { id: 'display', title: 'Extra screen', icon: 'extend', page: Display },
  { id: 'network', title: 'Network', icon: 'wireless', page: Network },
  { id: 'about', title: 'About', icon: 'info', page: About },
]

const known = (id: string | null): string => (SECTIONS.some(s => s.id === id) ? (id as string) : 'general')

export function SettingsWindow(): JSX.Element {
  const [current, setCurrent] = useState(() => known(new URLSearchParams(location.search).get('section')))
  const content = useRef<HTMLElement>(null)
  useEffect(() => window.farscreen.onSignal(signal => {
    if (signal.type === 'section') setCurrent(known(signal.section))
  }), [])
  useEffect(() => content.current?.scrollTo(0, 0), [current])
  const section = SECTIONS.find(s => s.id === current) ?? SECTIONS[0]
  const Page = section.page
  return (
    <div class="settings">
      <nav aria-label="Settings">
        <p class="brand"><Mark /> Farscreen</p>
        {SECTIONS.map(s => (
          <button key={s.id} type="button" aria-current={s.id === current ? 'page' : undefined} onClick={() => setCurrent(s.id)}>
            <Icon name={s.icon} size={18} /> {s.title}
          </button>
        ))}
      </nav>
      <main ref={content}>
        <h1>{section.title}</h1>
        <Notices />
        <Page key={section.id} />
      </main>
    </div>
  )
}

// ---- rows -----------------------------------------------------------------------------------

function useUpdate(): (patch: Partial<Settings>) => Promise<boolean> {
  const { run } = useApp()
  return async patch => (await run({ type: 'settings.update', patch })).ok
}

function Row({ name, help, helpId, children }: { name: string; help?: ComponentChildren; helpId?: string; children?: ComponentChildren }): JSX.Element {
  return (
    <div class="setting">
      <div>
        <span class="setting-name">{name}</span>
        {help && <span class="setting-help" id={helpId}>{help}</span>}
      </div>
      {children}
    </div>
  )
}

function Toggle({ setting, name, help }: { setting: BooleanKey; name: string; help?: string }): JSX.Element {
  const { state } = useApp()
  const update = useUpdate()
  const id = useId()
  return (
    <Row name={name} help={help} helpId={id}>
      <Switch checked={state.settings[setting]} label={name} describedBy={help ? id : undefined} onChange={on => void update({ [setting]: on })} />
    </Row>
  )
}

function Choice<K extends 'quality' | 'frameRate' | 'maxHeight' | 'theme'>({ setting, name, help, options }: {
  setting: K
  name: string
  help?: string
  options: Array<[Settings[K], string]>
}): JSX.Element {
  const { state } = useApp()
  const update = useUpdate()
  return (
    <Row name={name} help={help}>
      <select
        aria-label={name} value={String(state.settings[setting])}
        onChange={e => {
          const option = options.find(([v]) => String(v) === e.currentTarget.value)
          if (option) void update({ [setting]: option[0] } as Partial<Settings>)
        }}
      >
        {options.map(([value, label]) => <option key={String(value)} value={String(value)}>{label}</option>)}
      </select>
    </Row>
  )
}

/** Text that is saved on Enter or when the field is left; Escape restores it. */
function TextSetting({ value, label, maxLength, numeric, placeholder, onSave }: {
  value: string
  label: string
  maxLength: number
  numeric?: boolean
  placeholder?: string
  onSave(value: string): Promise<boolean>
}): JSX.Element {
  const [draft, setDraft] = useState<string | null>(null)
  const save = async (): Promise<void> => {
    if (draft === null) return
    if (draft !== value) await onSave(draft)
    setDraft(null)
  }
  return (
    <input
      type="text" inputMode={numeric ? 'numeric' : undefined} aria-label={label} maxLength={maxLength} placeholder={placeholder} spellcheck={false}
      class={numeric ? 'short' : undefined} value={draft ?? value} onInput={e => setDraft(e.currentTarget.value)} onBlur={() => void save()}
      onKeyDown={e => {
        if (e.key === 'Enter') void save()
        if (e.key === 'Escape') setDraft(null)
      }}
    />
  )
}

function Shortcut({ setting, name, help }: { setting: 'panelShortcut' | 'stopShortcut'; name: string; help: string }): JSX.Element {
  const { state } = useApp()
  const update = useUpdate()
  const [recording, setRecording] = useState(false)
  const [problem, setProblem] = useState<string | null>(null)
  const held = useRef(new HeldKeys())
  const id = useId()
  const record = (on: boolean): void => {
    held.current.clear()
    setProblem(null)
    setRecording(on)
  }
  const value = state.settings[setting]
  const shown = value ? shortcutLabel(value, state.platform) : ''
  const idle = value && state.idleShortcuts?.includes(setting) ? 'These keys do not work now. Choose them again to try once more.' : null
  return (
    <Row name={name} help={<span role="status">{problem ?? idle ?? help}</span>} helpId={id}>
      <div class="field-row">
        <button
          type="button" aria-describedby={id} class={recording ? 'button recording' : 'button'} aria-label={`${name}: ${shown || 'none'}. Press to change`}
          onClick={() => record(true)} onBlur={() => record(false)} onKeyUp={e => held.current.up(e)}
          onKeyDown={e => {
            if (!recording || e.key === 'Tab') return
            e.preventDefault()
            if (e.key === 'Escape') {
              record(false)
              return
            }
            held.current.down(e)
            const result = shortcutFrom(held.current.with(e), state.platform)
            if (!result) return
            const problem = 'problem' in result ? result.problem : shortcutClash(result.accelerator, setting, state.settings)
            if ('problem' in result || problem) {
              setProblem(problem)
              return
            }
            record(false)
            void update({ [setting]: result.accelerator })
          }}
        >
          {recording ? 'Press Ctrl or Alt and a key' : shown || 'None'}
        </button>
        {value && !recording && <IconButton icon="close" size={14} label={`Remove shortcut: ${name}`} onClick={() => void update({ [setting]: '' })} />}
      </div>
    </Row>
  )
}

// ---- pages ----------------------------------------------------------------------------------

function General(): JSX.Element {
  const { state } = useApp()
  const update = useUpdate()
  const linux = state.platform === 'linux'
  const wayland = state.sources.some(s => portalSource(s))
  return (
    <>
      <Row name="Name of this computer" help="Shown on the devices you send to.">
        <TextSetting label="Name of this computer" value={state.settings.deviceName} maxLength={63} onSave={deviceName => update({ deviceName })} />
      </Row>
      <Choice setting="theme" name="Appearance" options={[['system', linux ? 'Same as the desktop' : 'Same as Windows'], ['light', 'Light'], ['dark', 'Dark']]} />
      <Toggle setting="launchAtLogin" name="Start when I sign in" help={linux ? 'Farscreen then runs in the background.' : 'Farscreen then waits next to the clock.'} />
      <Toggle setting="showNotifications" name="Show notifications" help="When sending starts or fails while the panel is closed." />
      <Toggle setting="keepAwake" name="Keep the computer awake while sending" />
      <Shortcut
        setting="panelShortcut" name="Shortcut to open Farscreen"
        help={wayland ? 'Works in every app where your desktop offers this. It may ask you first.' : 'Works in every app.'}
      />
      <Shortcut setting="stopShortcut" name="Shortcut to stop sending" help="Stops on all devices at once." />
    </>
  )
}

function Picture(): JSX.Element {
  const { state } = useApp()
  const update = useUpdate()
  const [preview, setPreview] = useState<number | null>(null)
  const underscan = preview ?? state.settings.underscanPercent
  return (
    <>
      <Choice
        setting="quality" name="Quality" help="Higher quality needs a faster network."
        options={[['auto', 'Automatic'], ['data-saver', 'Save data'], ['balanced', 'Balanced'], ['sharp', 'Sharp'], ['max', 'Highest']]}
      />
      <Choice
        setting="maxHeight" name="Largest picture" help="Smaller pictures start faster and stutter less."
        options={[[0, 'Follow the quality'], [720, '720p'], [1080, '1080p'], [1440, '1440p'], [2160, '4K']]}
      />
      <Choice setting="frameRate" name="Frames per second" options={[[15, '15'], [30, '30'], [60, '60']]} />
      <Toggle setting="preferMotion" name="Favour smooth motion" help="Better for video and games. Off keeps small text sharper." />
      <Row name="Shrink the picture" help="For TVs that cut off the edges.">
        <div class="field-row ranged">
          <Slider
            label="Shrink the picture" value={state.settings.underscanPercent} max={10} step={1} valueText={`${underscan} percent`}
            onPreview={setPreview} onCommit={underscanPercent => void update({ underscanPercent })}
          />
          <span class="time">{underscan} %</span>
        </div>
      </Row>
      <h2>Sound</h2>
      <Toggle setting="sendAudio" name="Send sound with screens and windows" help="Includes the sound of every app, even when you send one window." />
      <Toggle setting="muteLocalAudio" name="Silence this computer while sending sound" />
    </>
  )
}

function Files(): JSX.Element {
  const { state } = useApp()
  const { ffmpegPath, ffmpegVersion } = state.tools
  return (
    <>
      <Toggle setting="convertUnsupportedMedia" name="Convert files a device cannot play" help="Uses ffmpeg on this computer while the file plays." />
      <Toggle setting="surroundPassthrough" name="Keep surround sound" help="Sends 5.1 tracks unchanged to devices that can play them." />
      <h2>ffmpeg</h2>
      <div class="card">
        {ffmpegPath ? (
          <p>Found{ffmpegVersion ? `, version ${ffmpegVersion}` : ''}.<br /><span class="muted path">{ffmpegPath}</span></p>
        ) : (
          <>
            <p>Not found. Without it, files play only on devices that support their format.</p>
            {state.platform === 'linux'
              ? <p>Install the package <code>ffmpeg</code> with the package manager of your system.</p>
              : <HelpLink url="https://ffmpeg.org/download.html">Get ffmpeg</HelpLink>}
            <p class="muted">After installing it, close this window and open it again.</p>
          </>
        )}
      </div>
    </>
  )
}

function Devices(): JSX.Element {
  const { state, run } = useApp()
  const saved = state.receivers.filter(r => r.pinned || r.paired)
  return (
    <>
      <p class="muted">Kinds of devices Farscreen looks for. Browsers can always connect.</p>
      <Toggle setting="enableCast" name="Google Cast" help="Chromecast, Google TV, Nest speakers and displays." />
      <Toggle setting="enableDlna" name="DLNA" help="Most smart TVs, receivers and media players." />
      <Toggle setting="enableAirplay" name="AirPlay" help="Apple TV, HomePod, AirPlay TVs and speakers." />
      {/* The real-time Cast experiment has no driver behind it yet, so it is not offered. */}
      <h2>Saved devices</h2>
      {saved.length === 0 ? (
        <p class="muted">Devices you paired or added by address are listed here.</p>
      ) : (
        <ul class="saved">
          {saved.map(r => (
            <li key={r.id}>
              <Icon name={receiverIcon(r)} size={22} />
              <span class="row-text">
                <span class="row-name">{r.name}</span>
                <span class="row-note">{[r.host, r.paired && 'paired', r.pinned && 'added by address'].filter(Boolean).join(' · ')}</span>
              </span>
              <button type="button" class="button" aria-label={`Forget ${r.name}`} onClick={() => void run({ type: 'receiver.forget', receiverId: r.id })}>Forget</button>
            </li>
          ))}
        </ul>
      )}
      <h2>Add a device by its address</h2>
      <AddByAddress />
    </>
  )
}

function Remote(): JSX.Element {
  const { state } = useApp()
  return (
    <>
      <Toggle setting="remoteEnabled" name="Allow phones to control Farscreen" help="Only phones you pair with the code below." />
      {state.settings.remoteEnabled && (
        <>
          <RemoteCard />
          <RemoteOptions />
        </>
      )}
    </>
  )
}

function Display(): JSX.Element {
  const { state } = useApp()
  const v = state.virtualDisplay
  return (
    <>
      <p>
        {state.platform === 'linux' ? 'On Wayland, some desktops' : 'Windows'} can have a screen that exists only on the device you send to, so you can
        move windows there and keep working here.
      </p>
      <div class="card"><ExtendedDisplay full /></div>
      {v.driverName && <p class="muted">Driver: {v.driverName}</p>}
      {!v.driverInstalled && state.platform === 'win32' && (
        <div class="card">
          {/* The hint above already says that a driver is needed and how to install it. */}
          <p>{v.hint ? 'After installing it, choose “Check again”.' : 'This needs a free driver that Farscreen does not include. Install it, then choose “Check again”.'}</p>
          <HelpLink url="https://github.com/VirtualDrivers/Virtual-Display-Driver">Virtual Display Driver on GitHub</HelpLink>
        </div>
      )}
    </>
  )
}

function Network(): JSX.Element {
  const { state } = useApp()
  const update = useUpdate()
  const { server, settings } = state
  return (
    <>
      <FirewallStatus />
      <Row
        name="Port" help={server.port ? `In use now: ${server.port}. 0 picks a free port. Changing it stops sending.` : 'Not running. Choose another port, or 0 for automatic.'}
      >
        <TextSetting
          label="Port" numeric value={String(settings.serverPort)} maxLength={5}
          onSave={text => update({ serverPort: /^\d+$/.test(text.trim()) ? Number(text.trim()) : text.trim() === '' ? 0 : -1 })}
        />
      </Row>
      {state.platform === 'linux' && server.port > 0 && !server.firewallBlocked && !server.firewallUnread && (
        <>
          <h2>If devices cannot connect</h2>
          <div class="card">
            {/* Without the warning above: Farscreen cannot always see what the firewall does. */}
            <p>A firewall on this computer may be in the way. Allow port {server.port} with the command for yours:</p>
            <FirewallCommands />
          </div>
        </>
      )}
      <h2>Receiver page</h2>
      <BrowserCard />
      {server.baseUrls.length > 1 && (
        <>
          <h2>All addresses of this computer</h2>
          {server.baseUrls.map(url => <CopyText key={url} text={`${url}/`} what="address" />)}
        </>
      )}
    </>
  )
}

function FirewallStatus(): JSX.Element {
  const { state } = useApp()
  // The warning itself is already shown above by Notices; while the server is not running nothing can reach it.
  if (showReachable(state.server, state.platform)) return <p class="muted">Other devices can reach Farscreen as far as it can tell.</p>
  return <FirewallUnread />
}

function Updates(): JSX.Element {
  const { state, run } = useApp()
  const update = state.update ?? { status: 'unavailable' }
  if (state.platform === 'linux') return <LinuxUpdates update={update} />
  if (update.status === 'unavailable') {
    return (
      <Row name="Updates" help="This copy cannot update itself. Install Farscreen with the installer from GitHub to get updates.">
        <HelpLink url={`${REPO_URL}/releases`}>Releases</HelpLink>
      </Row>
    )
  }
  const checked = lastChecked(update)
  const help =
    update.status === 'checking' ? 'Looking for a new version…'
    : update.status === 'downloading' ? `Downloading Farscreen ${update.version}… ${update.percent ?? 0}%`
    : update.status === 'ready' ? `Farscreen ${update.version} is ready. It installs when you quit Farscreen.`
    : update.status === 'error' ? update.error
    : checked ? `Farscreen is up to date. Last checked ${checked}.`
    : state.settings.autoUpdate ? 'Farscreen looks for new versions on GitHub.'
    : 'Automatic updates are off. Use Check now, or run a newer installer from GitHub over this version.'
  return (
    <>
      <Row name="Updates" help={help}>
        {update.status === 'ready' ? (
          <button type="button" class="button" onClick={() => void run({ type: 'app.installUpdate' })}>Restart to update</button>
        ) : (
          <button
            type="button" class="button" disabled={update.status === 'checking' || update.status === 'downloading'}
            onClick={() => void run({ type: 'app.checkForUpdates' })}
          >
            Check now
          </button>
        )}
      </Row>
      <Toggle setting="autoUpdate" name="Download updates automatically" help="New versions download in the background and install when you quit Farscreen." />
    </>
  )
}

/** On Linux Farscreen only looks: the package manager, or the person, installs a new version. */
function LinuxUpdates({ update }: { update: UpdateInfo }): JSX.Element {
  const { state, run } = useApp()
  const found = update.status === 'ready'
  const looking = update.status === 'checking' || update.status === 'downloading'
  return (
    <>
      <Row name="Updates" help={linuxUpdateHelp(update, state.settings.autoUpdate)}>
        {update.restart ? (
          <button type="button" class="button" onClick={() => void run({ type: 'app.installUpdate' })}>Restart Farscreen</button>
        ) : found || update.status === 'unavailable' ? (
          <HelpLink url={releasePage(update.version)}>{found ? 'Open the release page' : 'Releases'}</HelpLink>
        ) : (
          <button type="button" class="button" disabled={looking} onClick={() => void run({ type: 'app.checkForUpdates' })}>Check now</button>
        )}
      </Row>
      {update.status !== 'unavailable' && (
        <Toggle setting="autoUpdate" name="Look for updates automatically" help="Tells you when there is a new version. Farscreen does not install it itself." />
      )}
    </>
  )
}

function About(): JSX.Element {
  const { state, run } = useApp()
  const [asking, setAsking] = useState(false)
  return (
    <>
      <p>Farscreen {state.appVersion}</p>
      <p class="muted">Your screen, sound and files go straight to the devices in your network.</p>
      <Updates />
      <Row name="Source code" help="Farscreen is free software under the GNU General Public License, version 3 or later.">
        <HelpLink url={REPO_URL}>Open on GitHub</HelpLink>
      </Row>
      <Row name="Reset all settings" help="Paired and saved devices, the network port, the phone remote switch and starting at sign-in are kept.">
        {asking ? (
          <div class="field-row">
            <button type="button" class="button" onClick={() => setAsking(false)}>Cancel</button>
            <button
              type="button" class="button danger"
              onClick={() => {
                setAsking(false)
                void run({ type: 'settings.reset' })
              }}
            >
              Reset
            </button>
          </div>
        ) : (
          <button type="button" class="button" onClick={() => setAsking(true)}>Reset…</button>
        )}
      </Row>
      <Row name="Quit Farscreen" help="Stops sending on all devices.">
        <button type="button" class="button" onClick={() => void run({ type: 'app.quit' })}>Quit</button>
      </Row>
    </>
  )
}
