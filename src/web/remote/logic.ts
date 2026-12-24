/** What the remote page works out from the state it receives. Pure and DOM-free so it can be tested. */
import type { Command, RemoteKey } from '../../shared/commands.ts'
import { portalSource } from '../../shared/model.ts'
import type {
  CaptureSource, MediaItem, MediaKind, MediaQueueState, PlaybackStatus, Receiver, RepeatMode, Session, SourceSpec,
} from '../../shared/model.ts'
import { portalChoice } from '../../shared/sources.ts'
import type { RemoteState } from '../../shared/web.ts'

/** Limits the computer enforces on remote commands (src/main/server/validate.ts). */
export const MAX_DELTA = 5000
export const MAX_TEXT = 2000
export const MAX_PREVIEWS = 12

// ---- time -----------------------------------------------------------------------------------

export function formatTime(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) return '-:--'
  const s = Math.floor(seconds)
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  const ss = String(s % 60).padStart(2, '0')
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`
}

/**
 * Playback position now. `seenAt` is this phone's clock when the status arrived: the computer's
 * `at` comes from another clock and cannot be compared with ours.
 */
export function positionAt(playback: PlaybackStatus, seenAt: number, now: number): number {
  const passed = playback.state === 'playing' ? Math.max(0, (now - seenAt) / 1000) : 0
  const position = Math.max(0, playback.positionSec + passed)
  return playback.durationSec === null ? position : Math.min(position, playback.durationSec)
}

/** Identity of a playback report, to notice when a new one arrived. */
export function playbackStamp(p: PlaybackStatus): string {
  return `${p.state}|${p.positionSec}|${p.durationSec}|${p.at}`
}

// ---- numbers and text -----------------------------------------------------------------------

export function clamp(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min
  return value < min ? min : value > max ? max : value
}

/** Rounds to two decimals: plenty for pixels, short in JSON. */
export function round2(value: number): number {
  return Math.round(value * 100) / 100
}

/** Splits text into pieces the computer accepts (whole code points, at most MAX_TEXT UTF-16 units). */
export function splitText(text: string, max = MAX_TEXT): string[] {
  const parts: string[] = []
  let current = ''
  for (const ch of Array.from(text)) {
    if (current.length + ch.length > max) {
      parts.push(current)
      current = ''
    }
    current += ch
  }
  if (current) parts.push(current)
  return parts
}

export function plural(n: number, one: string, many: string): string {
  return `${n} ${n === 1 ? one : many}`
}

// ---- sources --------------------------------------------------------------------------------

/** The display id goes along so the computer can tell when another monitor took this one's position. */
export function specOf(source: CaptureSource): SourceSpec {
  if (source.kind === 'display' && source.displayId) return { kind: 'display', sourceId: source.sourceId, displayId: source.displayId }
  return { kind: source.kind, sourceId: source.sourceId }
}

/** What would be sent: the chosen source, or the main display before anything was chosen. */
export function effectiveSource(state: RemoteState): SourceSpec | null {
  if (state.selectedSource) return state.selectedSource
  const displays = state.sources.filter(s => s.kind === 'display')
  const first = displays.find(s => s.primary) ?? displays[0]
  return first ? specOf(first) : null
}

export function findCapture(source: SourceSpec | null, sources: CaptureSource[]): CaptureSource | undefined {
  if (!source || (source.kind !== 'display' && source.kind !== 'window')) return undefined
  const id = source.sourceId
  return sources.find(s => s.sourceId === id)
}

export function isSelected(state: RemoteState, candidate: SourceSpec): boolean {
  const current = effectiveSource(state)
  if (!current || current.kind !== candidate.kind) return false
  if ((current.kind === 'display' || current.kind === 'window') && (candidate.kind === 'display' || candidate.kind === 'window')) {
    return current.sourceId === candidate.sourceId
  }
  return true
}

/** Completes the sentence "Sending …". */
export function sourcePhrase(source: SourceSpec | null, state: RemoteState): string {
  if (!source) return 'nothing yet'
  if (source.kind === 'audio') return 'computer sound'
  if (source.kind === 'media') {
    const item = currentItem(state.queue)
    return item ? item.title || item.name : 'files'
  }
  const portal = portalSource(source)
  if (portal) return portal === 'virtual' ? 'an extra screen' : `a ${portalChoice(state.sources)}`
  return findCapture(source, state.sources)?.name ?? (source.kind === 'display' ? 'a screen' : 'a window')
}

/** Short label of a display, e.g. "Screen 1" or "Main screen". */
export function displayLabel(source: CaptureSource, index: number, total: number): string {
  if (source.virtual) return 'Extra screen'
  if (portalSource(source)) return source.name
  if (total === 1) return 'Whole screen'
  return source.primary ? `Main screen` : `Screen ${index + 1}`
}

/** Said where the computer's own dialog picks what to share, which nobody can answer from a phone; else null. */
export function dialogHint(state: RemoteState): string | null {
  if (!state.sources.some(s => portalSource(s))) return null
  return `The computer asks which ${portalChoice(state.sources)} to share when sending starts. Someone has to choose it there, not on this phone.`
}

/**
 * Whether a live picture of `source` may be asked for. Of what the computer's dialog picks there
 * is one only while it is being sent.
 */
export function hasPicture(state: RemoteState, source: CaptureSource): boolean {
  const portal = portalSource(source)
  return !portal || state.sessions.some(s => (s.state === 'active' || s.state === 'paused') && portalSource(s.source) === portal)
}

/** Sources whose live pictures are worth asking for: displays first, then the chosen window. */
export function previewIds(state: RemoteState): string[] {
  const ids: string[] = []
  const chosen = findCapture(effectiveSource(state), state.sources)
  if (chosen && hasPicture(state, chosen)) ids.push(chosen.sourceId)
  for (const s of state.sources) {
    if (s.kind === 'display' && hasPicture(state, s) && ids.indexOf(s.sourceId) < 0) ids.push(s.sourceId)
  }
  return ids.slice(0, MAX_PREVIEWS)
}

export function pictureUrl(kind: 'thumb' | 'preview', sourceId: string, key: string, version: number): string {
  return `/api/${kind}/${encodeURIComponent(sourceId)}?k=${encodeURIComponent(key)}&v=${version}`
}

// ---- receivers and sessions -----------------------------------------------------------------

export function sessionFor(state: RemoteState, receiverId: string): Session | undefined {
  return state.sessions.find(s => s.receiverId === receiverId)
}

function isStarting(session: Session): boolean {
  return session.state === 'connecting' || session.state === 'reconnecting'
}

/** Not what the computer's dialog picks before it is there: the dialog may still be open, and nothing is sent. */
export function isSending(state: RemoteState): boolean {
  return state.sessions.some(s => s.state === 'active' || (isStarting(s) && !portalSource(s.source)))
}

/** Heads the line that says what goes to how many screens. */
export function sendingTitle(state: RemoteState): string {
  if (isSending(state)) return 'Sending now'
  return state.sessions.some(isStarting) ? 'Connecting' : 'Paused'
}

/** Sessions first (in start order), then reachable receivers by name, then the rest. */
export function sortReceivers(state: RemoteState): Receiver[] {
  const started = new Map<string, number>()
  for (const s of state.sessions) started.set(s.receiverId, s.startedAt)
  return state.receivers.slice().sort((a, b) => {
    const sa = started.get(a.id)
    const sb = started.get(b.id)
    if (sa !== undefined || sb !== undefined) {
      if (sa === undefined) return 1
      if (sb === undefined) return -1
      return sa - sb
    }
    if (a.online !== b.online) return a.online ? -1 : 1
    return a.name.localeCompare(b.name)
  })
}

export interface Fit {
  ok: boolean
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

const FAMILY: Record<Receiver['family'], string> = { browser: 'Browser', cast: 'Google Cast', dlna: 'DLNA', airplay: 'AirPlay' }

export type Tone = 'sending' | 'muted' | 'problem' | 'normal'

/** Second line of a receiver row and how it should look. */
export function describeReceiver(receiver: Receiver, session: Session | undefined, fit: Fit): { text: string; tone: Tone } {
  if (session) {
    switch (session.state) {
      case 'connecting':
        return { text: portalSource(session.source) ? 'Connecting. If the computer asks what to share, choose it there.' : 'Connecting', tone: 'normal' }
      case 'active':
        return { text: session.latency === 'seconds' ? 'Sending, a few seconds behind' : 'Sending now', tone: 'sending' }
      case 'paused':
        return { text: 'Paused', tone: 'muted' }
      case 'reconnecting':
        return { text: session.error ? `Reconnecting. ${session.error}` : 'Reconnecting', tone: 'problem' }
      case 'error':
        return { text: session.error ?? 'Something went wrong.', tone: 'problem' }
    }
  }
  if (!receiver.online) return { text: 'Not reachable right now', tone: 'muted' }
  if (!fit.ok) return { text: fit.note ?? 'Cannot play this', tone: 'muted' }
  const parts = [receiver.family === 'browser' ? 'Browser' : receiver.model && receiver.model !== receiver.name ? receiver.model : FAMILY[receiver.family]]
  if (fit.note) parts.push(fit.note)
  if (!receiver.paired && (receiver.auth === 'pin' || receiver.auth === 'password')) {
    parts.push('Finish pairing on the computer')
  }
  return { text: parts.join(' · '), tone: 'normal' }
}

/** A receiver can be connected from the phone (codes and passwords are typed on the computer). */
export function canConnect(receiver: Receiver, fit: Fit): boolean {
  return receiver.online && fit.ok
}

// ---- media queue ----------------------------------------------------------------------------

export function currentItem(queue: MediaQueueState): MediaItem | undefined {
  return queue.items.find(i => i.id === queue.currentId)
}

export function nextRepeat(mode: RepeatMode): RepeatMode {
  return mode === 'off' ? 'all' : mode === 'all' ? 'one' : 'off'
}

export const REPEAT_LABEL: Record<RepeatMode, string> = { off: 'Repeat off', all: 'Repeat all', one: 'Repeat one' }

export function isPlaying(p: PlaybackStatus): boolean {
  return p.state === 'playing' || p.state === 'buffering' || p.state === 'loading'
}

export const PLAYBACK_LABEL: Record<PlaybackStatus['state'], string> = {
  idle: 'Not playing',
  loading: 'Loading',
  playing: 'Playing',
  paused: 'Paused',
  buffering: 'Loading',
  ended: 'Finished',
  error: 'Could not play',
}

export function kindLabel(kind: MediaKind): string {
  return kind === 'video' ? 'Video' : kind === 'audio' ? 'Music' : 'Picture'
}

/** Command that moves an item one place up (-1) or down (+1), or null at the ends. */
export function moveCommand(queue: MediaQueueState, itemId: string, step: -1 | 1): Command | null {
  const index = queue.items.findIndex(i => i.id === itemId)
  const to = index + step
  if (index < 0 || to < 0 || to >= queue.items.length) return null
  return { type: 'media.move', itemId, toIndex: to }
}

// ---- keyboard -------------------------------------------------------------------------------

export const KEY_LABEL: Record<RemoteKey, string> = {
  Enter: 'Enter',
  Escape: 'Esc',
  Backspace: 'Backspace',
  Tab: 'Tab',
  Space: 'Space',
  Delete: 'Delete',
  ArrowUp: 'Up',
  ArrowDown: 'Down',
  ArrowLeft: 'Left',
  ArrowRight: 'Right',
  Home: 'Home',
  End: 'End',
  PageUp: 'Page up',
  PageDown: 'Page down',
  MediaPlayPause: 'Play or pause',
  MediaNextTrack: 'Next track',
  MediaPreviousTrack: 'Previous track',
  VolumeUp: 'Volume up',
  VolumeDown: 'Volume down',
  VolumeMute: 'Mute',
  F5: 'Reload (F5)',
  F11: 'Full screen (F11)',
}

export type Modifier = 'ctrl' | 'alt' | 'shift' | 'meta'
const MODIFIER_LABEL: Record<Modifier, string> = { ctrl: 'Ctrl', alt: 'Alt', shift: 'Shift', meta: 'Win' }

/** What stands on the key of the computer's keyboard. */
export function modifierLabel(modifier: Modifier, platform: RemoteState['platform']): string {
  return modifier === 'meta' && platform === 'linux' ? 'Super' : MODIFIER_LABEL[modifier]
}
