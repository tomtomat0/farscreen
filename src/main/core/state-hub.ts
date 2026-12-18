import { Emitter } from './emitter.ts'
import type { AppState } from '../../shared/model.ts'
import { DEFAULT_SETTINGS, IDLE_PLAYBACK } from '../../shared/model.ts'
import type { StateHub, StateHubEvents } from './types.ts'

/** Minimum gap between two pushes of the state to windows and remotes. */
const PUSH_INTERVAL_MS = 66

export function emptyAppState(): AppState {
  return {
    appVersion: '0.0.0',
    platform: 'win32',
    settings: { ...DEFAULT_SETTINGS },
    selectedSource: null,
    sources: [],
    receivers: [],
    sessions: [],
    queue: { items: [], currentId: null, repeat: 'off', shuffle: false, subtitleId: null, playback: { ...IDLE_PLAYBACK } },
    server: { port: 0, baseUrls: [], receiverUrl: '', remoteUrl: '', remoteCode: '', localKey: '', firewallBlocked: false },
    virtualDisplay: { driverInstalled: false, controllable: false, active: false },
    tools: { ffmpegPath: null, ffmpegVersion: null, ffprobePath: null },
    notices: [],
    authPrompt: null,
    remotes: 0,
    scanning: false,
  }
}

/**
 * Collects state slices from their owners and publishes coalesced snapshots.
 * A getter that throws keeps the previous value of its slice.
 */
export class AppStateHub extends Emitter<StateHubEvents> implements StateHub {
  private getters = new Map<keyof AppState, () => unknown>()
  private last: AppState = emptyAppState()
  private timer: ReturnType<typeof setTimeout> | null = null
  private lastPush = 0

  provide<K extends keyof AppState>(key: K, getter: () => AppState[K]): void {
    this.getters.set(key, getter)
    this.invalidate()
  }

  invalidate(): void {
    if (this.timer) return
    const wait = Math.max(0, PUSH_INTERVAL_MS - (Date.now() - this.lastPush))
    this.timer = setTimeout(() => {
      this.timer = null
      this.lastPush = Date.now()
      this.emit('state', this.snapshot())
    }, wait)
  }

  snapshot(): AppState {
    const next = { ...this.last } as Record<string, unknown>
    for (const [key, getter] of this.getters) {
      try {
        next[key] = getter()
      } catch (err) {
        // eslint-disable-next-line no-console
        console.error(`[state] getter for "${key}" threw`, err)
      }
    }
    this.last = next as unknown as AppState
    return this.last
  }

  dispose(): void {
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    this.removeAllListeners()
  }
}
