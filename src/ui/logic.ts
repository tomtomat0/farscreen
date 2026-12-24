/** Everything the windows work out from the app state, kept free of the DOM so it can be tested. */
import { portalSource, sameSource } from '../shared/model.ts'
import { portalChoice } from '../shared/sources.ts'
import type {
  AppState, CaptureSource, MediaItem, MediaQueueState, PlaybackStatus, Receiver, Session, SourceSpec, UpdateInfo, VirtualDisplayInfo,
} from '../shared/model.ts'

// ---- time and numbers -----------------------------------------------------------------------

export function formatTime(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) return '–:––'
  const s = Math.floor(seconds)
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  const ss = String(s % 60).padStart(2, '0')
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`
}

export function formatSize(bytes: number): string {
  if (bytes < 1e6) return `${Math.max(1, Math.round(bytes / 1e3))} KB`
  if (bytes < 1e9) return `${Math.round(bytes / 1e6)} MB`
  return `${(bytes / 1e9).toFixed(1)} GB`
}

/** Playback position right now: the last report carried forward while playing. */
export function positionAt(playback: PlaybackStatus, now: number): number {
  const passed = playback.state === 'playing' && playback.at > 0 ? Math.max(0, (now - playback.at) / 1000) : 0
  const position = Math.max(0, playback.positionSec + passed)
  return playback.durationSec === null ? position : Math.min(position, playback.durationSec)
}

// ---- sources --------------------------------------------------------------------------------

/** What would be sent: the chosen source, or the main display before anything was chosen. */
export function effectiveSource(state: AppState): SourceSpec | null {
  if (state.selectedSource) return state.selectedSource
  const displays = state.sources.filter(s => s.kind === 'display')
  const first = displays.find(s => s.primary) ?? displays[0]
  return first ? specOf(first) : null
}

export function findCapture(source: SourceSpec | null, sources: CaptureSource[]): CaptureSource | undefined {
  return source && (source.kind === 'display' || source.kind === 'window') ? sources.find(s => s.sourceId === source.sourceId) : undefined
}

/** The display id goes along so main can tell when another monitor took this one's position. */
export function specOf(source: CaptureSource): SourceSpec {
  if (source.kind === 'display' && source.displayId) return { kind: 'display', sourceId: source.sourceId, displayId: source.displayId }
  return { kind: source.kind, sourceId: source.sourceId }
}

export function currentItem(queue: MediaQueueState): MediaItem | undefined {
  return queue.items.find(i => i.id === queue.currentId) ?? queue.items[0]
}

/** Completes the sentence "Send …". */
export function sourcePhrase(source: SourceSpec | null, state: Pick<AppState, 'sources' | 'queue'>): string {
  if (!source) return 'nothing yet'
  if (source.kind === 'audio') return 'computer sound'
  if (source.kind === 'media') {
    const count = state.queue.items.length
    return count === 0 ? 'files' : count === 1 ? '1 file' : `${count} files`
  }
  const portal = portalSource(source)
  if (portal) return portal === 'virtual' ? 'an extra screen' : `a ${portalChoice(state.sources)}`
  return findCapture(source, state.sources)?.name ?? (source.kind === 'display' ? 'a screen' : 'a window')
}

/**
 * What stands in place of the picture's size for a source that the desktop's own dialog picks;
 * null for every other source. "The one you chose last time" is only said while there is one,
 * which is when the entry for choosing another is listed.
 */
export function portalNote(source: SourceSpec | null, state: Pick<AppState, 'sources' | 'sessions'>): string | null {
  const portal = portalSource(source)
  if (!portal) return null
  if (portal === 'virtual') return 'A screen that exists only on the device you send to'
  const live = state.sessions.some(s => (s.state === 'active' || s.state === 'paused') && portalSource(s.source) === portal)
  if (live) return 'What you chose in your desktop’s dialog'
  const again = portal === 'chosen' && state.sources.some(s => portalSource(s) === 'new')
  return again ? 'The one you chose last time' : 'Your desktop asks which one when sending starts'
}

/** What stands in place of the picture when the chosen screen or window is not listed. */
export function missingNote(source: SourceSpec | null, state: Pick<AppState, 'platform' | 'sessions'>): string {
  if (!source) return 'Choose a screen, a window, sound or files.'
  if (state.platform === 'linux' && source.kind === 'window') {
    // Minimised windows and those on other workspaces are not listed. Whether there are still pictures of
    // them is up to the window manager: some take such a window away, others only cover it.
    const sent = state.sessions.some(s => s.state !== 'error' && sameSource(s.source, source))
    return sent
      ? 'This window is minimised or on another workspace. Devices keep its last picture or still show it live.'
      : 'This window is closed, minimised or on another workspace. Bring it back or choose something else.'
  }
  return 'This window or screen is gone. Choose something else.'
}

/** What it means when phones may control the computer. Not every Wayland desktop lets a program do that. */
export function remoteInputHelp(state: Pick<AppState, 'sources'>): string {
  const help = 'Anyone with a paired phone can then control this computer.'
  if (!state.sources.some(s => portalSource(s))) return help
  return `${help} If your desktop offers this, it asks first, when a phone does it: allow remote control or interaction there.`
}

// ---- extra screen ---------------------------------------------------------------------------

/** Second line of the "Extra screen" row. The compact row has no room for driver instructions. */
export function extendedDisplayNote(v: VirtualDisplayInfo, platform: AppState['platform'], full: boolean): string {
  if (platform === 'linux') {
    if (v.active) return 'Your desktop sees one more screen. Move windows onto it.'
    return v.hint ?? 'Adds a screen that exists only on the device you send to. This needs Wayland and a desktop that offers it.'
  }
  const own = v.active
    ? 'Windows sees one more screen. Choose it above and move windows onto it.'
    : v.driverInstalled
      ? 'Adds a screen that exists only on the device you send to.'
      : 'Use a TV as an extra screen instead of a copy. This needs a virtual display driver.'
  // On Windows without a driver the hint is the install instruction; the settings page shows it once, the panel not at all.
  if (platform === 'win32' && !v.driverInstalled && !full) return own
  return v.hint ?? own
}

/**
 * Switching the extra screen adds or removes a display of the system, which ends or restarts sending
 * a screen or a window. Returns the question to ask first, or null when nothing would be disturbed.
 */
export function extendedDisplayWarning(
  state: Pick<AppState, 'sessions' | 'receivers'>, enabling: boolean, platform: AppState['platform'] = 'win32',
): string | null {
  const affected = state.sessions.filter(s => s.state !== 'error' && (s.source.kind === 'display' || s.source.kind === 'window'))
  if (affected.length === 0) return null
  const names = affected.map(s => state.receivers.find(r => r.id === s.receiverId)?.name ?? 'a device')
  const target = names.length === 1 ? names[0] : `${names.length} devices`
  const system = platform === 'linux' ? 'Your desktop' : 'Windows'
  return enabling
    ? `${system} adds a screen and rearranges the others, so sending to ${target} may restart. Continue?`
    : `${system} removes a screen, so sending to ${target} may stop. Continue?`
}

// ---- firewall -------------------------------------------------------------------------------

export interface FirewallCommand {
  /** The firewall the command is for. */
  tool: string
  command: string
}

/** Commands that open the port in use, for the two firewalls Linux systems come with, or for the one that is on. Empty while the server is not running. */
export function firewallCommands(port: number, only?: string): FirewallCommand[] {
  if (!Number.isInteger(port) || port < 1 || port > 65535) return []
  const both = [
    { tool: 'ufw (Ubuntu, Debian, Mint)', command: `sudo ufw allow ${port}/tcp` },
    { tool: 'firewalld (Fedora, openSUSE)', command: `sudo firewall-cmd --permanent --add-port=${port}/tcp && sudo firewall-cmd --reload` },
  ]
  return only ? both.filter(c => c.tool.startsWith(only)) : both
}

// ---- updates --------------------------------------------------------------------------------

export const REPO_URL = 'https://github.com/tomtomat0/farscreen'

export function lastChecked(update: UpdateInfo): string | null {
  return update.checkedAt ? new Date(update.checkedAt).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }) : null
}

/** What the settings page of the Linux version says about updates. `ready` means there: nothing is downloaded. */
export function linuxUpdateHelp(update: UpdateInfo, automatic: boolean): string {
  if (update.restart) return 'The new version is installed. Restart Farscreen to use it.'
  const checked = lastChecked(update)
  switch (update.status) {
    case 'unavailable':
      return 'This copy does not look for new versions. You find them on GitHub.'
    case 'checking':
    case 'downloading':
      return 'Looking for a new version…'
    case 'ready':
      return `Farscreen ${update.version} is available. Download it from the release page and install it over this version.`
    case 'error':
      return update.error ?? 'Farscreen could not look for a new version.'
    default:
      return checked ? `Farscreen is up to date. Last checked ${checked}.`
        : automatic ? 'Farscreen looks for new versions on GitHub.'
        : 'Farscreen does not look for new versions by itself. Use Check now.'
  }
}

/** Release page of a version. The version comes from the network, so anything odd gets the list of releases. */
export function releasePage(version: string | undefined): string {
  return version && /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version) ? `${REPO_URL}/releases/tag/v${version}` : `${REPO_URL}/releases`
}

// ---- addresses ------------------------------------------------------------------------------

/** Pieces of a web address between which a line may break, so host and port stay together. */
export function addressParts(address: string): string[] {
  return address.split(/(?<=:\/\/)|(?<=[^/]\/)(?=[^/])|(?=[?#])/).filter(Boolean)
}

/** Whether to say that other devices can reach the server: never while it is not running, and not on Linux, where most firewalls cannot be read. */
export function showReachable(server: Pick<AppState['server'], 'port' | 'firewallBlocked'>, platform?: AppState['platform']): boolean {
  return platform !== 'linux' && server.port > 0 && !server.firewallBlocked
}

// ---- receivers ------------------------------------------------------------------------------

const FAMILY: Record<Receiver['family'], string> = { browser: 'Browser', cast: 'Google Cast', dlna: 'DLNA', airplay: 'AirPlay' }

export interface Fit {
  ok: boolean
  /** Limits or the reason it cannot be used; plain sentence or short phrase. */
  note?: string
}

/** Whether `receiver` can take `source`. */
export function fitFor(receiver: Receiver, source: SourceSpec | null, queue: MediaQueueState): Fit {
  if (receiver.auth === 'unsupported') return { ok: false, note: receiver.note ?? 'Only accepts senders approved by its maker' }
  const c = receiver.capabilities
  if (!source) return { ok: true }
  if (source.kind === 'display' || source.kind === 'window') {
    if (c.liveVideo) return { ok: true }
    return c.liveAudio ? { ok: true, note: 'Sound only' } : { ok: false, note: 'Plays files only, not a live screen' }
  }
  if (source.kind === 'audio') return c.liveAudio ? { ok: true } : { ok: false, note: 'Cannot play live computer sound' }
  const item = currentItem(queue)
  if (!item) return { ok: true }
  if (item.kind === 'image') return c.images ? { ok: true } : { ok: false, note: 'Cannot show pictures' }
  if (item.kind === 'audio') return c.mediaAudio || c.liveAudio ? { ok: true } : { ok: false, note: 'Cannot play music' }
  if (c.mediaVideo || c.liveVideo) return { ok: true }
  return c.mediaAudio || c.liveAudio ? { ok: true, note: 'Sound only' } : { ok: false, note: 'Cannot play video' }
}

/** Second line of a receiver row. */
export function describeReceiver(receiver: Receiver, fit: Fit, source: SourceSpec | null): string {
  if (!receiver.online) return 'Not reachable right now'
  const parts = [receiver.family === 'browser' ? 'Browser' : receiver.model && receiver.model !== receiver.name ? receiver.model : FAMILY[receiver.family]]
  if (fit.note) parts.push(fit.note)
  else if (receiver.note) parts.push(receiver.note)
  // Needing a code matters more than the delay, and the line is short.
  if (!receiver.paired && receiver.auth === 'pin') parts.push('Asks for a code')
  else if (!receiver.paired && receiver.auth === 'password') parts.push('Asks for a password')
  else if (parts.length === 1 && fit.ok && source?.kind !== 'media' && receiver.source !== 'bluetooth') {
    parts.push(receiver.capabilities.liveLatency === 'realtime' ? 'No noticeable delay' : 'A few seconds behind')
  }
  // Only Bluetooth knows it, so it may vanish when this computer moves away; mDNS or an address replaces the label.
  if (receiver.source === 'bluetooth') parts.push('Found over Bluetooth')
  return parts.join(' · ')
}

/** Said under the device list while Bluetooth, which finds Apple TVs on other networks, is off. */
export function bluetoothNote(state: Pick<AppState, 'bluetooth' | 'settings'>): string | null {
  return state.bluetooth === 'off' && state.settings.enableAirplay ? "Bluetooth is off, so Apple TVs on other networks nearby can't be found." : null
}

export interface ReceiverGroup {
  title: string
  receivers: Receiver[]
}

export interface ReceiverLists {
  /** In the order the sessions were started. */
  connected: Array<{ session: Session; receiver: Receiver | undefined }>
  groups: ReceiverGroup[]
}

function isSpeaker(r: Receiver): boolean {
  return r.kind === 'speaker' || (r.kind === 'group' && !r.capabilities.liveVideo && !r.capabilities.mediaVideo)
}

export function groupReceivers(state: Pick<AppState, 'receivers' | 'sessions'>): ReceiverLists {
  const busy = new Set(state.sessions.map(s => s.receiverId))
  const byName = (a: Receiver, b: Receiver): number => a.name.localeCompare(b.name, undefined, { numeric: true }) || a.id.localeCompare(b.id)
  const free = state.receivers.filter(r => !busy.has(r.id)).sort(byName)
  const usable = free.filter(r => r.online)
  return {
    connected: [...state.sessions]
      .sort((a, b) => a.startedAt - b.startedAt || a.id.localeCompare(b.id))
      .map(session => ({ session, receiver: state.receivers.find(r => r.id === session.receiverId) })),
    groups: [
      { title: 'Screens', receivers: usable.filter(r => !isSpeaker(r)) },
      { title: 'Speakers', receivers: usable.filter(isSpeaker) },
      { title: 'Not reachable', receivers: free.filter(r => !r.online) },
    ].filter(g => g.receivers.length > 0),
  }
}

// ---- sessions -------------------------------------------------------------------------------

/** Content is reaching at least one receiver. */
export function isSending(sessions: Session[]): boolean {
  return sessions.some(s => s.state === 'active')
}

export function describeSession(session: Session): string {
  switch (session.state) {
    case 'connecting':
      // The desktop's dialog is open now, or opens in a moment; it may be behind another window.
      return portalSource(session.source) ? 'Connecting… Your desktop may ask first.' : 'Connecting…'
    case 'reconnecting':
      return session.error ? `Reconnecting. ${session.error}` : 'Connection lost, trying again…'
    case 'error':
      return session.error ?? 'Something went wrong.'
    case 'paused':
      return 'Paused'
    default: {
      const s = session.stats
      const parts = [session.source.kind === 'audio' || session.transport === 'pcm' ? 'Playing sound' : 'Sending']
      if (s?.height) parts.push(`${Math.round(s.height)}p`)
      if (s?.fps) parts.push(`${Math.round(s.fps)} fps`)
      if (s?.bitrateKbps) parts.push(s.bitrateKbps >= 1000 ? `${(s.bitrateKbps / 1000).toFixed(1)} Mbit/s` : `${Math.round(s.bitrateKbps)} kbit/s`)
      return parts.join(' · ')
    }
  }
}

/** Heading after "to". */
export function targetPhrase(lists: ReceiverLists): string {
  const live = lists.connected.filter(c => c.session.state !== 'error')
  if (live.length === 0) return ''
  if (live.length === 1) return live[0].receiver?.name ?? 'a device'
  return `${live.length} devices`
}

/** Dropped files start right away when somebody is watching and nothing from the queue is on. */
export function playOnDrop(state: Pick<AppState, 'sessions' | 'queue' | 'selectedSource'>): boolean {
  const { state: playback } = state.queue.playback
  const idle = playback === 'idle' || playback === 'ended' || playback === 'error'
  return state.sessions.some(s => s.state !== 'error') && (idle || !sameSource(state.selectedSource, { kind: 'media' }))
}

// ---- keyboard shortcuts -----------------------------------------------------------------------

const KEY_NAMES: Record<string, string> = {
  ' ': 'Space', ArrowUp: 'Up', ArrowDown: 'Down', ArrowLeft: 'Left', ArrowRight: 'Right', '+': 'Plus',
  Insert: 'Insert', Delete: 'Delete', Home: 'Home', End: 'End', PageUp: 'PageUp', PageDown: 'PageDown', Enter: 'Enter',
  Backspace: 'Backspace', PrintScreen: 'PrintScreen',
}
/** Keys that only do something together with another one. */
const HELD_KEYS = new Set(['Control', 'Shift', 'Alt', 'AltGraph', 'Meta', 'OS', 'Super', 'Hyper'])

export interface KeyPress {
  key: string
  code: string
  ctrlKey: boolean
  altKey: boolean
  shiftKey: boolean
  metaKey: boolean
  /** Held besides those; WebKitGTK does not name it in the events of other keys. */
  altGraph?: boolean
  /** On Windows its own number of the key. */
  keyCode?: number
  /** Where a character needs Alt Gr, Windows names that and not the Ctrl and Alt that were held. */
  getModifierState?(key: string): boolean
}

/** The letter or digit that the system knows a key by, which is what it looks for at the next press. */
function characterOf({ key, code, keyCode = 0 }: KeyPress, platform: AppState['platform']): string | undefined {
  const [, letter, digit] = /^(?:Key([A-Z])|Digit(\d))$/.exec(code) ?? []
  if (platform !== 'linux') {
    // The number goes with the letter that is printed on the key, whatever Shift, Alt Gr or a dead key make of it.
    if ((keyCode >= 48 && keyCode <= 57) || (keyCode >= 65 && keyCode <= 90)) return String.fromCharCode(keyCode)
    // Not known, or kept back by an input method.
    return keyCode === 0 || keyCode === 229 ? letter ?? digit : undefined
  }
  // Y and Z change places between layouts, and so do others.
  if (/^[a-z\d]$/i.test(key)) return key.toUpperCase()
  // The Turkish key of the i, with Shift or Caps Lock.
  if (key === 'İ') return 'I'
  // Shift turns "5" into "%", and French keyboards need Shift for "5".
  if (digit) return digit
  // Desktops go by the place where the layout has no Latin letters, such as Greek and Russian ones.
  return /^\p{L}$/u.test(key) && !/\p{Script=Latin}/u.test(key) ? letter : undefined
}

/**
 * Electron accelerator for a key press, or why there is none, for the user. Null while only keys that
 * are held with another one are down.
 */
export function shortcutFrom(e: KeyPress, platform: AppState['platform'] = 'win32'): { accelerator: string } | { problem: string } | null {
  if (HELD_KEYS.has(e.key)) return null
  // A shortcut must not have fewer keys than were pressed. Windows takes Ctrl and Alt for Alt Gr.
  if (e.altGraph && (platform === 'linux' || !(e.ctrlKey && e.altKey))) return { problem: 'Alt Gr cannot be part of a shortcut.' }
  // They are keys of their own. Only Windows takes Home and the like for those of the main block.
  if (e.code.startsWith('Numpad') && (platform === 'linux' || e.key.length === 1)) {
    return { problem: 'Keys of the numeric pad cannot be part of a shortcut.' }
  }
  const key = characterOf(e, platform) ?? (/^F([1-9]|1\d|2[0-4])$/.test(e.key) ? e.key : KEY_NAMES[e.key])
  if (!key) {
    const name = [...e.key].length === 1 ? `The key ${e.key}` : 'This key'
    return { problem: `${name} cannot be part of a shortcut. Use a letter, a digit or a key such as F9 or Home.` }
  }
  const isFunction = /^F\d+$/.test(key)
  if (!isFunction && !e.ctrlKey && !e.altKey && !e.metaKey) {
    return { problem: `Hold Ctrl, Alt or ${platform === 'linux' ? 'Super' : 'the Windows key'} as well.` }
  }
  const parts = [e.ctrlKey && 'CommandOrControl', e.altKey && 'Alt', e.shiftKey && 'Shift', e.metaKey && 'Super', key]
  return { accelerator: parts.filter(Boolean).join('+') }
}

/** What the other shortcut already does with these keys, for the user. */
export function shortcutClash(accelerator: string, setting: 'panelShortcut' | 'stopShortcut', settings: AppState['settings']): string | null {
  const other = setting === 'panelShortcut' ? 'stopShortcut' : 'panelShortcut'
  if (accelerator !== settings[other]) return null
  return `These keys already ${other === 'panelShortcut' ? 'open Farscreen' : 'stop sending'}.`
}

/**
 * Follows Super and Alt Gr by their own key presses. WebKitGTK does not say in the event of another
 * key that they are held.
 */
export class HeldKeys {
  private readonly held = new Map<string, 'metaKey' | 'altGraph'>()

  down(e: Pick<KeyPress, 'key' | 'code'>): void {
    if (/^(?:Meta|OS|Super)(?:Left|Right)?$/.test(e.code) || /^(?:Meta|OS|Super)$/.test(e.key)) this.held.set(e.code, 'metaKey')
    if (e.key === 'AltGraph') this.held.set(e.code, 'altGraph')
  }

  up(e: Pick<KeyPress, 'code'>): void {
    this.held.delete(e.code)
  }

  /** What was let go while the window had no keyboard is not known. */
  clear(): void {
    this.held.clear()
  }

  /** The key press with everything that was held. */
  with(e: KeyPress): KeyPress {
    const held = new Set(this.held.values())
    const { key, code, keyCode, ctrlKey, altKey, shiftKey } = e
    const altGraph = e.altGraph || held.has('altGraph') || e.getModifierState?.('AltGraph')
    return { key, code, keyCode, ctrlKey, altKey, shiftKey, metaKey: e.metaKey || held.has('metaKey'), altGraph }
  }
}

export function shortcutLabel(accelerator: string, platform: AppState['platform'] = 'win32'): string {
  const superKey = platform === 'linux' ? 'Super' : 'Windows'
  return accelerator.split('+').map(p => (p === 'CommandOrControl' ? 'Ctrl' : p === 'Super' ? superKey : p === 'Plus' ? '+' : p)).join(' + ')
}
