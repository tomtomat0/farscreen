/** Small pieces of the composition root that can be tested on their own. */
import type { AppState, Session, Settings } from '../../shared/model.ts'
import type { PlatformService, SourcesService, StateHub, Store } from '../core/types.ts'

/**
 * `SourcesService.setWatching` takes one boolean, but both the panel and the phone remotes want
 * a say. Each gets its own view; sources are watched while any of them asks for it.
 */
export function shareWatching(sources: SourcesService): () => SourcesService {
  const watching = new Set<object>()
  return () => {
    const self = {}
    return {
      on: (event, listener) => sources.on(event, listener),
      once: (event, listener) => sources.once(event, listener),
      off: (event, listener) => sources.off(event, listener),
      list: () => sources.list(),
      refresh: () => sources.refresh(),
      getThumbnail: id => sources.getThumbnail(id),
      setWatching(on) {
        const before = watching.size > 0
        if (on) watching.add(self)
        else watching.delete(self)
        const after = watching.size > 0
        if (before !== after) sources.setWatching(after)
      },
    }
  }
}

/**
 * Switching the virtual display asks for administrator permission, and the UAC prompt takes the
 * focus. Every switch, from whichever window or command, then runs inside `hold`, which keeps the
 * panel from hiding itself meanwhile.
 */
export function holdDuringElevation(
  platform: Pick<PlatformService, 'setVirtualDisplay'>,
  hold: <T>(work: () => Promise<T>) => Promise<T>,
): void {
  const setVirtualDisplay = platform.setVirtualDisplay.bind(platform)
  platform.setVirtualDisplay = enabled => hold(() => setVirtualDisplay(enabled))
}

/** Saves the user's pin choice for the panel; a pin for this run only (`remember` false) is not saved. */
export function savePinned(
  store: Pick<Store, 'setValue'>,
  state: Pick<StateHub, 'invalidate'>,
  key: string,
): (pinned: boolean, remember: boolean) => void {
  return (pinned, remember) => {
    if (remember) store.setValue(key, pinned)
    state.invalidate()
  }
}

export interface PowerBlocker {
  start(type: 'prevent-display-sleep' | 'prevent-app-suspension'): number
  stop(id: number): void
}

/** Keeps the computer awake only while something is being sent and the setting allows it. */
export class KeepAwake {
  private active: { id: number; type: string } | null = null
  private readonly blocker: PowerBlocker

  constructor(blocker: PowerBlocker) {
    this.blocker = blocker
  }

  update(sessions: Session[], settings: Pick<Settings, 'keepAwake'>): void {
    const live = settings.keepAwake ? sessions.filter(s => s.state !== 'error') : []
    // A sleeping display stops screen capture; sound and files only need the computer itself.
    const type = live.length === 0 ? null : live.some(s => s.source.kind === 'display' || s.source.kind === 'window') ? 'prevent-display-sleep' : 'prevent-app-suspension'
    if (this.active?.type === type) return
    const previous = this.active
    this.active = type ? { id: this.blocker.start(type), type } : null
    if (previous) this.blocker.stop(previous.id)
  }

  dispose(): void {
    if (this.active) this.blocker.stop(this.active.id)
    this.active = null
  }
}

export function buildServerInfo(input: {
  port: number
  addresses: string[]
  pairing: { url: string; code: string }
  localKey: string
  firewallBlocked: boolean
}): AppState['server'] {
  const running = input.port > 0
  const baseUrls = running ? input.addresses.map(a => `http://${a.includes(':') ? `[${a}]` : a}:${input.port}`) : []
  return {
    port: input.port,
    baseUrls,
    receiverUrl: baseUrls.length > 0 ? `${baseUrls[0]}/` : '',
    remoteUrl: running ? input.pairing.url : '',
    remoteCode: input.pairing.code,
    localKey: input.localKey,
    firewallBlocked: running && input.firewallBlocked,
  }
}

/** Command-line words Windows should start us with at sign-in. */
export function loginArgs(packaged: boolean, appDir: string): string[] {
  return packaged ? ['--hidden'] : [`"${appDir}"`, '--hidden']
}

/** Runs shutdown steps in order; a step that fails or hangs never blocks the next one. */
export async function runSteps(
  steps: Array<{ name: string; ms: number; run: () => unknown }>,
  report: (name: string, err: unknown) => void,
): Promise<void> {
  for (const step of steps) {
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      const work = Promise.resolve(step.run())
      // Still observed after a timeout, so a late rejection is not reported as unhandled.
      work.catch(() => undefined)
      await Promise.race([
        work,
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error(`timed out after ${step.ms} ms`)), step.ms)
        }),
      ])
    } catch (err) {
      report(step.name, err)
    } finally {
      clearTimeout(timer)
    }
  }
}
