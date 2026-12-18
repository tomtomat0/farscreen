/** What a paired phone may see of the app state: no file paths, addresses, protocol facts or secrets. */
import type { AppState, MediaItem, Notice, Receiver, Session } from '../../shared/model.ts'
import type { RemoteState } from '../../shared/web.ts'

/** Reduces absolute paths inside a sentence to the file name at their end. */
export function scrubPaths(text: string): string {
  return text
    .replace(/(^|[^A-Za-z])(?:[A-Za-z]:[\\/](?!\/)|\\\\)[^"'<>|\r\n]*[\\/]/g, '$1')
    .replace(/(^|[\s"'(])\/(?:home|Users|root|tmp|var|mnt|media|Volumes|opt|srv)\/(?:[^"'\r\n]*\/)?/g, '$1')
}

function receiver(r: Receiver): Receiver {
  return {
    id: r.id,
    family: r.family,
    name: r.name,
    kind: r.kind,
    ...(r.model === undefined ? {} : { model: r.model }),
    ...(r.manufacturer === undefined ? {} : { manufacturer: r.manufacturer }),
    host: '',
    port: 0,
    capabilities: { ...r.capabilities },
    auth: r.auth,
    ...(r.note === undefined ? {} : { note: scrubPaths(r.note) }),
    paired: r.paired,
    source: r.source,
    online: r.online,
    lastSeen: r.lastSeen,
    ...(r.pinned === undefined ? {} : { pinned: r.pinned }),
    meta: {},
  }
}

function session(s: Session): Session {
  return s.error === undefined ? { ...s } : { ...s, error: scrubPaths(s.error) }
}

function item(i: MediaItem): MediaItem {
  const { error, ...rest } = i
  return { ...rest, path: i.name, title: scrubPaths(i.title), ...(error === undefined ? {} : { error: scrubPaths(error) }) }
}

function notice(n: Notice): Notice {
  return { ...n, text: scrubPaths(n.text) }
}

export function projectState(state: AppState, hostName: string): RemoteState {
  const { playback, ...queue } = state.queue
  return {
    hostName,
    selectedSource: state.selectedSource,
    // Editors and file managers put full paths into their window titles.
    sources: state.sources.map(s => ({ ...s, name: scrubPaths(s.name) })),
    receivers: state.receivers.map(receiver),
    sessions: state.sessions.map(session),
    queue: {
      ...queue,
      items: queue.items.map(item),
      playback: playback.error === undefined ? playback : { ...playback, error: scrubPaths(playback.error) },
    },
    notices: state.notices.map(notice),
    settings: {
      remoteInputEnabled: state.settings.remoteInputEnabled,
      sendAudio: state.settings.sendAudio,
      quality: state.settings.quality,
    },
  }
}
