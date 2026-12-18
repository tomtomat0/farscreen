/** Content of the tray menu as plain data, turned into an Electron menu by tray.ts. */
import type { Command } from '../../shared/commands.ts'
import type { AppState, Receiver } from '../../shared/model.ts'
import { receiverName } from './wording.ts'

export type TrayItem =
  | { type: 'separator' }
  | { type: 'item'; label: string; enabled?: boolean; checked?: boolean; command?: Command; open?: 'panel'; submenu?: TrayItem[] }

const MAX_RECEIVERS = 12

/** Windows treats '&' in menu labels as an accelerator marker. */
const label = (text: string): string => text.replace(/&/g, '&&')

function canReceive(r: Receiver): boolean {
  return r.online && r.auth !== 'unsupported'
}

export function trayMenu(state: AppState): TrayItem[] {
  const items: TrayItem[] = [{ type: 'item', label: 'Open Farscreen', open: 'panel' }, { type: 'separator' }]
  const inUse = new Set(state.sessions.map(s => s.receiverId))

  for (const session of state.sessions) {
    items.push({
      type: 'item',
      label: label(`Stop sending to ${receiverName(session.receiverId, state.receivers)}`),
      command: { type: 'receiver.disconnect', receiverId: session.receiverId },
    })
  }
  if (state.sessions.length > 1) items.push({ type: 'item', label: 'Stop sending to all', command: { type: 'sessions.stopAll' } })

  const targets = state.receivers.filter(r => canReceive(r) && !inUse.has(r.id)).sort((a, b) => a.name.localeCompare(b.name))
  items.push(
    targets.length > 0
      ? {
          type: 'item',
          label: 'Send to',
          enabled: state.selectedSource !== null,
          submenu: targets.slice(0, MAX_RECEIVERS).map(r => ({
            type: 'item' as const,
            label: label(r.name),
            command: { type: 'receiver.connect' as const, receiverId: r.id },
          })),
        }
      : { type: 'item', label: 'No devices found yet', enabled: false },
  )
  items.push({ type: 'item', label: 'Choose files…', command: { type: 'media.browse' } }, { type: 'separator' })
  if (state.update?.status === 'ready') {
    items.push({ type: 'item', label: label(`Restart to update to ${state.update.version ?? 'the new version'}`), command: { type: 'app.installUpdate' } })
  }
  items.push(
    { type: 'item', label: 'Settings', command: { type: 'app.openSettings' } },
    { type: 'item', label: 'Quit Farscreen', command: { type: 'app.quit' } },
  )
  return items
}
