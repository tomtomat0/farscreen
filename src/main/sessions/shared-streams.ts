/** Lets receivers that need exactly the same live stream share one encoder. */
import type { LiveStream, LiveStreamRequest, LiveStreamService } from '../core/types.ts'
import type { LivePlan } from './plan.ts'
import { sameShape } from './plan.ts'

export interface StreamHolder {
  /** Key of the plan this holder wants right now (it may not have got around to it yet). */
  wantedKey(): string | null
}

interface Entry {
  key: string
  plan: LivePlan
  stream: LiveStream | null
  starting: Promise<LiveStream>
  /** One token per acquire: a holder may hold (or still wait for) more than one lease. */
  holders: Set<Token>
  paused: boolean
  stopped: boolean
}

interface Token {
  holder: StreamHolder
}

export interface Lease {
  readonly stream: LiveStream
  /** True when nobody else uses the stream. */
  readonly sole: boolean
  /**
   * Switch the stream to another plan without a new one. Possible when the format stays the same
   * and everybody who uses the stream wants the same change. Returns false when it is not.
   */
  retarget(plan: LivePlan): boolean
  /** Only for sole users. */
  setPaused(paused: boolean): void
  release(): void
}

export class SharedStreams {
  private entries = new Set<Entry>()
  private readonly live: LiveStreamService

  constructor(live: LiveStreamService) {
    this.live = live
  }

  async acquire(plan: LivePlan, holder: StreamHolder): Promise<Lease> {
    const { format } = plan
    if (format.transport !== 'live-http' && format.transport !== 'hls') throw new Error('not a stream format')
    // Every receiver that gets a file re-captured controls its own player.
    const shareable = plan.input.kind !== 'player'
    let entry = [...this.entries].find(e => shareable && e.key === plan.key && !e.paused && !e.stopped)
    if (!entry) {
      const request: LiveStreamRequest = { format, input: plan.input, video: plan.video, audio: plan.audio }
      const created: Entry = {
        key: plan.key, plan, stream: null, starting: this.live.create(request), holders: new Set(), paused: false, stopped: false,
      }
      entry = created
      this.entries.add(created)
      created.starting.then(
        stream => {
          created.stream = stream
          stream.once('ended', () => this.drop(created))
          if (created.holders.size === 0) this.drop(created)
        },
        () => this.drop(created),
      )
    }
    const token: Token = { holder }
    entry.holders.add(token)
    try {
      const stream = await entry.starting
      return this.lease(entry, stream, token)
    } catch (err) {
      entry.holders.delete(token)
      throw err
    }
  }

  private lease(entry: Entry, stream: LiveStream, token: Token): Lease {
    const { holder } = token
    let released = false
    return {
      stream,
      get sole() {
        return [...entry.holders].every(t => t.holder === holder)
      },
      retarget: plan => {
        if (released || entry.stopped) return false
        if (entry.key === plan.key) return true
        if (!sameShape(entry.plan, plan)) return false
        for (const t of entry.holders) if (t.holder !== holder && t.holder.wantedKey() !== plan.key) return false
        if (plan.input.kind !== 'player' && [...this.entries].some(e => e !== entry && e.key === plan.key && !e.stopped)) return false
        entry.key = plan.key
        entry.plan = plan
        stream.update({ input: plan.input, video: plan.video, audio: plan.audio })
        return true
      },
      setPaused: paused => {
        if (released || entry.stopped) return
        entry.paused = paused
        stream.setPaused(paused)
      },
      release: () => {
        if (released) return
        released = true
        entry.holders.delete(token)
        if (entry.holders.size === 0) this.drop(entry)
      },
    }
  }

  private drop(entry: Entry): void {
    if (entry.stopped) return
    entry.stopped = true
    this.entries.delete(entry)
    entry.stream?.stop()
  }
}
