/** Decides which changes of the app state deserve a system notification. */
import type { AppState } from '../../shared/model.ts'
import { receiverName, sourceName } from './wording.ts'

export interface Toast {
  title: string
  body: string
}

/**
 * Feed every state snapshot to `next()`; it returns the notifications for what is new since the
 * previous one. Pass `visible` while the panel is on screen: changes are then noted silently,
 * because the panel shows them itself.
 */
export class ToastFeed {
  private sending = new Set<string>()
  private notices = new Set<string>()
  private prompt: string | null = null
  private primed = false

  next(state: AppState, visible: boolean): Toast[] {
    const toasts: Toast[] = []
    const active = state.sessions.filter(s => s.state === 'active')
    for (const s of active) {
      if (this.sending.has(s.receiverId)) continue
      toasts.push({ title: `Sending to ${receiverName(s.receiverId, state.receivers)}`, body: `Now showing ${sourceName(s.source, state)}.` })
    }
    // A session that only reconnects or pauses is still the same one.
    this.sending = new Set([
      ...active.map(s => s.receiverId),
      ...state.sessions.filter(s => s.state !== 'active' && this.sending.has(s.receiverId)).map(s => s.receiverId),
    ])

    for (const n of state.notices) {
      if (n.level === 'info' || this.notices.has(n.id)) continue
      toasts.push({ title: n.receiverId ? receiverName(n.receiverId, state.receivers) : 'Farscreen', body: n.text })
    }
    this.notices = new Set(state.notices.map(n => n.id))

    const prompt = state.authPrompt ? `${state.authPrompt.receiverId}:${state.authPrompt.kind}` : null
    if (state.authPrompt && prompt !== this.prompt) {
      const name = receiverName(state.authPrompt.receiverId, state.receivers)
      toasts.push(
        state.authPrompt.kind === 'pin'
          ? { title: `${name} shows a code`, body: 'Open Farscreen and type the code.' }
          : { title: `${name} needs a password`, body: 'Open Farscreen and type the password.' },
      )
    }
    this.prompt = prompt

    const report = this.primed && !visible
    this.primed = true
    return report ? toasts : []
  }
}
