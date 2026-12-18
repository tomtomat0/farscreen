import type { Notice, NoticeLevel } from '../../shared/model.ts'
import { randomId } from './ids.ts'
import type { Notices } from './types.ts'

const INFO_TTL_MS = 8000
const MAX_NOTICES = 6

/** In-app messages shown at the top of the panel. `onChange` fires after every mutation. */
export class NoticeBoard implements Notices {
  private notices: Notice[] = []
  private timers = new Map<string, ReturnType<typeof setTimeout>>()
  private readonly onChange: () => void

  constructor(onChange: () => void) {
    this.onChange = onChange
  }

  add(level: NoticeLevel, text: string, receiverId?: string): string {
    const existing = this.notices.find(n => n.text === text && n.receiverId === receiverId)
    if (existing) {
      existing.at = Date.now()
      existing.level = level
      this.arm(existing)
      this.onChange()
      return existing.id
    }
    const notice: Notice = { id: randomId(8), level, text, receiverId, at: Date.now() }
    this.notices.push(notice)
    while (this.notices.length > MAX_NOTICES) {
      const dropped = this.notices.shift()
      if (dropped) this.clearTimer(dropped.id)
    }
    this.arm(notice)
    this.onChange()
    return notice.id
  }

  dismiss(id: string): void {
    const before = this.notices.length
    this.notices = this.notices.filter(n => n.id !== id)
    this.clearTimer(id)
    if (this.notices.length !== before) this.onChange()
  }

  list(): Notice[] {
    return this.notices.map(n => ({ ...n }))
  }

  dispose(): void {
    for (const t of this.timers.values()) clearTimeout(t)
    this.timers.clear()
  }

  private arm(notice: Notice): void {
    this.clearTimer(notice.id)
    if (notice.level !== 'info') return
    const timer = setTimeout(() => this.dismiss(notice.id), INFO_TTL_MS)
    timer.unref?.()
    this.timers.set(notice.id, timer)
  }

  private clearTimer(id: string): void {
    const t = this.timers.get(id)
    if (t) clearTimeout(t)
    this.timers.delete(id)
  }
}
