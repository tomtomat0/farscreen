/**
 * Play order of the queue: user order or a stable shuffled order, repeat modes, and where to
 * continue after the current item was removed. Pure bookkeeping over item ids.
 */
import { randomInt } from 'node:crypto'
import type { RepeatMode } from '../../shared/model.ts'

export class PlayOrder {
  /** Ids in the order the user arranged them. */
  ids: string[] = []
  current: string | null = null
  repeat: RepeatMode = 'off'
  private shuffled: string[] | null = null
  /** Set when the current item was removed: "next" continues with `id` (null: the end was reached). */
  private resume: { id: string | null } | null = null
  private readonly random: (max: number) => number

  constructor(random: (max: number) => number = max => randomInt(max)) {
    this.random = random
  }

  get shuffle(): boolean {
    return this.shuffled !== null
  }

  /** Ids in play order. */
  order(): string[] {
    return this.shuffled ?? this.ids
  }

  setShuffle(on: boolean): void {
    if (on === this.shuffle) return
    if (!on) {
      this.shuffled = null
      return
    }
    const rest = this.ids.filter(id => id !== this.current)
    this.shuffleInPlace(rest)
    this.shuffled = this.current && this.ids.includes(this.current) ? [this.current, ...rest] : rest
  }

  add(ids: string[]): void {
    this.ids.push(...ids)
    if (!this.shuffled) return
    // New items land somewhere after the current one, so they still get their turn.
    const after = this.current ? this.shuffled.indexOf(this.current) + 1 : 0
    for (const id of ids) {
      const at = after + this.random(this.shuffled.length - after + 1)
      this.shuffled.splice(at, 0, id)
    }
  }

  remove(id: string): void {
    const all = this.order()
    const following = all[all.indexOf(id) + 1] ?? null
    if (this.current === id) {
      this.resume = { id: following }
      this.current = null
    } else if (this.resume?.id === id) {
      this.resume = { id: following }
    }
    this.ids = this.ids.filter(x => x !== id)
    if (this.shuffled) this.shuffled = this.shuffled.filter(x => x !== id)
  }

  clear(): void {
    this.ids = []
    this.current = null
    this.resume = null
    if (this.shuffled) this.shuffled = []
  }

  move(id: string, toIndex: number): boolean {
    const from = this.ids.indexOf(id)
    if (from < 0) return false
    const to = Math.max(0, Math.min(this.ids.length - 1, Math.trunc(toIndex)))
    if (to === from) return false
    this.ids.splice(from, 1)
    this.ids.splice(to, 0, id)
    return true
  }

  setCurrent(id: string | null): void {
    this.current = id
    if (id !== null) this.resume = null
  }

  /** Next item honouring repeat and shuffle; `playable` filters out items that cannot play. */
  next(manual: boolean, playable: (id: string) => boolean = () => true): string | null {
    const all = this.order()
    const order = all.filter(playable)
    if (order.length === 0) return null
    const wrap = (): string | null => (this.repeat === 'off' ? null : order[0]!)
    const cur = this.current
    if (cur === null) {
      if (!this.resume) return order[0]!
      const anchor = this.resume.id
      if (anchor === null) return wrap()
      return all.slice(Math.max(0, all.indexOf(anchor))).find(playable) ?? wrap()
    }
    if (this.repeat === 'one' && !manual && playable(cur) && all.includes(cur)) return cur
    const at = all.indexOf(cur)
    if (at < 0) return order[0]!
    return all.slice(at + 1).find(playable) ?? wrap()
  }

  previous(playable: (id: string) => boolean = () => true): string | null {
    const all = this.order()
    const order = all.filter(playable)
    if (order.length === 0) return null
    const wrap = (): string | null => (this.repeat === 'off' ? null : order[order.length - 1]!)
    let at: number
    if (this.current !== null) at = all.indexOf(this.current)
    else if (this.resume) at = this.resume.id === null ? all.length : all.indexOf(this.resume.id)
    else return null
    if (at < 0) return null
    return all.slice(0, at).reverse().find(playable) ?? wrap()
  }

  private shuffleInPlace(list: string[]): void {
    for (let i = list.length - 1; i > 0; i--) {
      const j = this.random(i + 1)
      ;[list[i], list[j]] = [list[j]!, list[i]!]
    }
  }
}
