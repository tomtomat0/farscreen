/** All known receivers with their bookkeeping: online state, ageing, pinning and use by sessions. */
import type { Receiver } from '../../shared/model.ts'
import { Emitter } from '../core/emitter.ts'
import type { ReceiverDraft, ReceiverRegistry, RegistryEvents, Store } from '../core/types.ts'

/** Offline receivers stay visible this long (they may just be restarting). */
export const DROP_AFTER_MS = 60_000
/**
 * Browser pages (source 'web') go much sooner: the browser driver reports them gone only after
 * its own grace period for reloads, and a closed tab does not come back by itself.
 */
export const WEB_DROP_AFTER_MS = 3_000

export class Registry extends Emitter<RegistryEvents> implements ReceiverRegistry {
  private entries = new Map<string, Receiver>()
  private inUse = new Set<string>()
  private pinned = new Set<string>()
  private dropTimers = new Map<string, ReturnType<typeof setTimeout>>()
  private readonly store: Pick<Store, 'getCredential'>
  private readonly dropAfterMs: number
  private readonly webDropAfterMs: number

  /** Set by discovery: receivers of a disabled family go as soon as nobody uses them. */
  onReleased: (id: string) => void = () => {}

  constructor(store: Pick<Store, 'getCredential'>, dropAfterMs = DROP_AFTER_MS, webDropAfterMs = WEB_DROP_AFTER_MS) {
    super()
    this.store = store
    this.dropAfterMs = dropAfterMs
    this.webDropAfterMs = Math.min(webDropAfterMs, dropAfterMs)
  }

  list(): Receiver[] {
    return [...this.entries.values()]
      .map(r => ({ ...r }))
      .sort((a, b) => a.name.localeCompare(b.name) || (a.id < b.id ? -1 : 1))
  }

  get(id: string): Receiver | undefined {
    const r = this.entries.get(id)
    return r && { ...r }
  }

  isInUse(id: string): boolean {
    return this.inUse.has(id)
  }

  upsert(draft: ReceiverDraft, source: Receiver['source']): Receiver {
    const previous = this.entries.get(draft.id)
    const next: Receiver = {
      ...draft,
      paired: this.hasCredential(draft.id),
      source,
      online: true,
      lastSeen: Date.now(),
      ...(this.pinned.has(draft.id) ? { pinned: true } : {}),
    }
    this.entries.set(draft.id, next)
    this.cancelDrop(draft.id)
    if (!previous || comparable(previous) !== comparable(next)) this.changed()
    if (!previous?.online) this.emit('online', { ...next })
    return { ...next }
  }

  /** A pinned receiver remembered from an earlier run: shown offline until it answers. */
  restore(receiver: Receiver): void {
    this.pinned.add(receiver.id)
    const known = this.entries.get(receiver.id)
    this.entries.set(receiver.id, {
      ...(known ?? { ...receiver, online: false, source: 'manual' }),
      pinned: true,
      paired: this.hasCredential(receiver.id),
    })
    this.cancelDrop(receiver.id)
    this.changed()
  }

  /** The receiver answered again without any news. */
  touch(id: string): void {
    const r = this.entries.get(id)
    if (r) r.lastSeen = Date.now()
  }

  markOffline(id: string): void {
    const r = this.entries.get(id)
    if (!r) return
    if (r.online) {
      this.entries.set(id, { ...r, online: false })
      this.changed()
      this.emit('offline', { ...r, online: false })
    }
    this.scheduleDrop(id)
  }

  remove(id: string): void {
    this.cancelDrop(id)
    const r = this.entries.get(id)
    if (!r) return
    this.entries.delete(id)
    this.changed()
    if (r.online) this.emit('offline', { ...r, online: false })
  }

  refreshPaired(id: string): void {
    const r = this.entries.get(id)
    const paired = this.hasCredential(id)
    if (!r || r.paired === paired) return
    this.entries.set(id, { ...r, paired })
    this.changed()
  }

  setInUse(id: string, inUse: boolean): void {
    if (inUse) {
      this.inUse.add(id)
      this.cancelDrop(id)
      return
    }
    if (!this.inUse.delete(id)) return
    if (this.entries.get(id)?.online === false) this.scheduleDrop(id)
    this.onReleased(id)
  }

  setPinned(id: string, pinned: boolean): void {
    if (pinned) this.pinned.add(id)
    else this.pinned.delete(id)
    const r = this.entries.get(id)
    if (!r || (r.pinned ?? false) === pinned) return
    const { pinned: _pinned, ...rest } = r
    this.entries.set(id, pinned ? { ...rest, pinned: true } : rest)
    if (pinned) this.cancelDrop(id)
    else if (!r.online) this.scheduleDrop(id)
    this.changed()
  }

  dispose(): void {
    for (const t of this.dropTimers.values()) clearTimeout(t)
    this.dropTimers.clear()
  }

  private hasCredential(id: string): boolean {
    const c = this.store.getCredential(id)
    return !!c && (c.password !== undefined || (c.pairing !== undefined && Object.keys(c.pairing).length > 0))
  }

  private scheduleDrop(id: string): void {
    if (this.dropTimers.has(id) || this.inUse.has(id) || this.pinned.has(id)) return
    const timer = setTimeout(() => {
      this.dropTimers.delete(id)
      if (!this.inUse.has(id) && !this.pinned.has(id) && this.entries.get(id)?.online === false) this.remove(id)
    }, this.entries.get(id)?.source === 'web' ? this.webDropAfterMs : this.dropAfterMs)
    timer.unref?.()
    this.dropTimers.set(id, timer)
  }

  private cancelDrop(id: string): void {
    clearTimeout(this.dropTimers.get(id))
    this.dropTimers.delete(id)
  }

  private changed(): void {
    this.emit('change', this.list())
  }
}

/** Everything users or drivers can notice, independent of property order. */
function comparable(r: Receiver): string {
  const { lastSeen: _lastSeen, meta, ...rest } = r
  const sorted = (o: object): unknown[] => Object.entries(o).sort(([a], [b]) => (a < b ? -1 : 1))
  return JSON.stringify([sorted(rest), sorted(meta)])
}
