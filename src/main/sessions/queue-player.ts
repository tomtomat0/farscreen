/** Shared transport of the media queue: one item, played by any number of receivers. */
import { IDLE_PLAYBACK } from '../../shared/model.ts'
import type { MediaItem, PlaybackState, PlaybackStatus } from '../../shared/model.ts'
import type { MediaLibrary } from '../core/types.ts'
import { currentPosition } from './session.ts'
import type { CurrentMedia, ReceiverSession } from './session.ts'

/** Whose state represents all receivers when they differ. */
const PRIORITY: PlaybackState[] = ['playing', 'buffering', 'loading', 'paused', 'ended', 'error', 'idle']

export class QueuePlayer {
  private item: MediaItem | null = null
  private serial = 0
  private paused = false
  /** Where receivers start that have nobody to synchronise with. */
  private startSec = 0
  /** The item began because the previous one ended. */
  private automatic = false
  private failures = 0
  private readonly media: MediaLibrary
  /** Sessions that are supposed to play the queue. */
  private readonly members: () => ReceiverSession[]
  private readonly start: () => void

  constructor(options: { media: MediaLibrary; members: () => ReceiverSession[]; start: () => void }) {
    this.media = options.media
    this.members = options.members
    this.start = options.start
  }

  get current(): CurrentMedia | null {
    return this.item && { item: this.item, serial: this.serial, paused: this.paused }
  }

  get isPaused(): boolean {
    return this.paused
  }

  /** Makes `item` the current one; members pick it up when they are told to show the queue. */
  set(item: MediaItem | null, automatic = false): void {
    this.item = item
    this.serial++
    this.paused = false
    this.startSec = 0
    this.automatic = automatic
    if (!automatic) this.failures = 0
    this.media.setCurrent(item?.id ?? null)
  }

  setPaused(paused: boolean): void {
    this.paused = paused
  }

  setStart(positionSec: number): void {
    this.startSec = positionSec
  }

  private active(): ReceiverSession[] {
    return this.members().filter(s => s.media?.serial === this.serial)
  }

  position(): number {
    if (this.item?.kind === 'image') return 0
    const leader = this.active().find(s => s.media!.outcome === 'running' && s.media!.status.state !== 'loading')
    return leader ? currentPosition(leader.media!.status) : this.startSec
  }

  /** A receiver leaves: the next one to join continues where it was. */
  left(session: ReceiverSession): void {
    const m = session.media
    if (m?.serial === this.serial && m.outcome === 'running') this.startSec = currentPosition(m.status)
    this.progress()
  }

  status(): PlaybackStatus {
    const { item } = this
    if (!item) return { ...IDLE_PLAYBACK }
    const list = this.active().map(s => s.media!.status)
    for (const state of PRIORITY) {
      const found = list.find(s => s.state === state)
      if (found) return { ...found }
    }
    const waiting = this.members().some(s => !s.failed)
    return { state: waiting ? 'loading' : 'idle', positionSec: this.startSec, durationSec: item.durationSec ?? null, at: Date.now() }
  }

  /** Moves on once every receiver is through with the current item. */
  progress(): void {
    const { item, serial } = this
    // Receivers without a connection must not hold up the others.
    const members = this.members().filter(s => s.connected)
    if (!item || members.length === 0) return
    if (members.some(s => s.media?.serial !== serial || s.media.outcome === 'running')) return
    const outcomes = members.map(s => s.media!.outcome)
    if (outcomes.every(o => o === 'stopped')) {
      // Somebody pressed stop on the receiver itself.
      this.set(null)
      this.start()
      return
    }
    if (outcomes.includes('finished')) this.failures = 0
    else {
      // An item the user picked stays visible with its error; in a running queue it is skipped,
      // but not forever when nothing in the queue can be played.
      if (!this.automatic || ++this.failures >= this.media.items.length) return
    }
    this.startSec = 0
    const next = this.media.nextItem(false)
    if (!next) return
    this.set(next, true)
    this.start()
  }
}
