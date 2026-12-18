/** Plain-language names used by the tray and by notifications. */
import type { AppState, Receiver, Session, SourceSpec } from '../../shared/model.ts'

export function sourceName(source: SourceSpec | null, state: Pick<AppState, 'sources' | 'queue'>): string {
  if (!source) return 'nothing yet'
  switch (source.kind) {
    case 'audio':
      return 'computer sound'
    case 'media': {
      const item = state.queue.items.find(i => i.id === state.queue.currentId)
      return item ? item.title || item.name : 'files'
    }
    default:
      return state.sources.find(s => s.sourceId === source.sourceId)?.name ?? (source.kind === 'display' ? 'a screen' : 'a window')
  }
}

export function receiverName(id: string, receivers: Receiver[]): string {
  return receivers.find(r => r.id === id)?.name ?? 'a device'
}

/** Sessions that are sending or trying to. */
export function liveSessions(sessions: Session[]): Session[] {
  return sessions.filter(s => s.state !== 'error')
}

export function listNames(names: string[]): string {
  if (names.length <= 1) return names[0] ?? ''
  return `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`
}

const cut = (text: string, max: number): string => (text.length > max ? `${text.slice(0, max - 1)}…` : text)

/** Tray tooltip (Windows shows at most 127 characters). */
export function tooltip(state: AppState): string {
  const live = liveSessions(state.sessions)
  if (live.length === 0) return 'Farscreen'
  const to = listNames(live.map(s => cut(receiverName(s.receiverId, state.receivers), 40)))
  return cut(`Farscreen: sending ${cut(sourceName(live[0].source, state), 40)} to ${to}`, 127)
}
