/**
 * Every action a user interface can ask the main process to perform. The same commands are sent
 * by the app's own windows (over IPC) and by phone remotes (over WebSocket), so the main process
 * has exactly one entry point: `CommandBus.execute(command, origin)`.
 */
import type { RepeatMode, Settings, SourceSpec } from './model.ts'

export type Command =
  // ---- source -------------------------------------------------------------------------------
  /** Choose what gets sent. Applies to every connected receiver and to future connections. */
  | { type: 'source.select'; source: SourceSpec }
  /** Re-read displays and windows (thumbnails refresh too). */
  | { type: 'sources.refresh' }

  // ---- receivers ----------------------------------------------------------------------------
  /** Start sending the selected source (or `source`) to a receiver. */
  | { type: 'receiver.connect'; receiverId: string; source?: SourceSpec }
  | { type: 'receiver.disconnect'; receiverId: string }
  /** level is 0..1 */
  | { type: 'receiver.setVolume'; receiverId: string; level: number }
  | { type: 'receiver.setMuted'; receiverId: string; muted: boolean }
  /** Add a receiver by IP address or host name when discovery cannot see it ("connect by address"). */
  | { type: 'receiver.addByAddress'; address: string }
  /** Forget a manually added receiver, or stored pairing/password of any receiver. */
  | { type: 'receiver.forget'; receiverId: string }
  /** Answer an AuthPrompt. */
  | { type: 'receiver.submitAuth'; receiverId: string; secret: string }
  | { type: 'receiver.cancelAuth'; receiverId: string }
  | { type: 'discovery.rescan' }

  // ---- sessions -----------------------------------------------------------------------------
  /** Freeze what receivers show (live sources) without disconnecting. */
  | { type: 'session.pause'; receiverId: string }
  | { type: 'session.resume'; receiverId: string }
  | { type: 'sessions.stopAll' }

  // ---- media queue --------------------------------------------------------------------------
  /** Add files (absolute paths). `play` starts the first added item right away. */
  | { type: 'media.add'; paths: string[]; play?: boolean }
  /** Show the system file picker, then add the chosen files. Desktop windows only. */
  | { type: 'media.browse' }
  | { type: 'media.remove'; itemId: string }
  | { type: 'media.clear' }
  | { type: 'media.move'; itemId: string; toIndex: number }
  /** Play an item (default: current or first). Also selects the media source. */
  | { type: 'media.play'; itemId?: string }
  | { type: 'media.pause' }
  | { type: 'media.resume' }
  | { type: 'media.stop' }
  | { type: 'media.seek'; positionSec: number }
  | { type: 'media.next' }
  | { type: 'media.previous' }
  | { type: 'media.setRepeat'; repeat: RepeatMode }
  | { type: 'media.setShuffle'; shuffle: boolean }
  | { type: 'media.setSubtitle'; subtitleId: string | null }

  // ---- settings and app ---------------------------------------------------------------------
  | { type: 'settings.update'; patch: Partial<Settings> }
  | { type: 'settings.reset' }
  | { type: 'notice.dismiss'; noticeId: string }
  /** Show the settings window (optionally on a given section). Desktop windows only. */
  | { type: 'app.openSettings'; section?: string }
  /** Open the receiver page in the default browser of this computer (for a quick self-test). */
  | { type: 'app.openReceiverPage' }
  /** Open the operating system's own wireless display (Miracast) picker. */
  | { type: 'app.openSystemCast' }
  /** Open an https:// help link in the default browser. Only allow-listed hosts are opened. */
  | { type: 'app.openExternal'; url: string }
  | { type: 'app.hidePanel' }
  /** Keep the panel open when it loses focus (needed to drag files in from Explorer). Desktop windows only. */
  | { type: 'app.setPanelPinned'; pinned: boolean }
  | { type: 'app.quit' }
  /** Look for a new version now. */
  | { type: 'app.checkForUpdates' }
  /** Quit, install the downloaded update and open Farscreen again. */
  | { type: 'app.installUpdate' }

  // ---- virtual display (extended desktop) -----------------------------------------------------
  | { type: 'virtualDisplay.enable' }
  | { type: 'virtualDisplay.disable' }
  | { type: 'virtualDisplay.refresh' }

  // ---- phone remote -------------------------------------------------------------------------
  /** New pairing key and code; disconnects every paired remote. */
  | { type: 'remote.resetPairing' }
  /** The pairing card (code and QR) is shown or hidden: typed codes are only taken while shown and shortly after. Desktop windows only. */
  | { type: 'remote.setCodeEntryOpen'; open: boolean }
  /** Relative pointer motion in CSS pixels of the remote's trackpad. */
  | { type: 'input.pointerMove'; dx: number; dy: number }
  | { type: 'input.pointerButton'; button: 'left' | 'right' | 'middle'; action: 'click' | 'double' | 'down' | 'up' }
  | { type: 'input.scroll'; dx: number; dy: number }
  /** Type text as if on the keyboard. */
  | { type: 'input.text'; text: string }
  /** Press a named key, see REMOTE_KEYS. */
  | { type: 'input.key'; key: RemoteKey; modifiers?: Array<'ctrl' | 'alt' | 'shift' | 'meta'> }

export type CommandType = Command['type']

export const REMOTE_KEYS = [
  'Enter', 'Escape', 'Backspace', 'Tab', 'Space', 'Delete',
  'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight',
  'Home', 'End', 'PageUp', 'PageDown',
  'MediaPlayPause', 'MediaNextTrack', 'MediaPreviousTrack', 'VolumeUp', 'VolumeDown', 'VolumeMute',
  'F5', 'F11',
] as const
export type RemoteKey = (typeof REMOTE_KEYS)[number]

/** Who issued a command. Remotes are restricted (see REMOTE_ALLOWED). */
export type CommandOrigin = 'panel' | 'settings' | 'remote' | 'tray' | 'internal'

export interface CommandResult {
  ok: boolean
  /** Plain-language reason when ok === false. */
  error?: string
  errorCode?: string
}

/** Commands a phone remote may send. Everything else is rejected for origin 'remote'. */
export const REMOTE_ALLOWED: ReadonlySet<CommandType> = new Set<CommandType>([
  'source.select', 'sources.refresh',
  'receiver.connect', 'receiver.disconnect', 'receiver.setVolume', 'receiver.setMuted', 'discovery.rescan',
  'session.pause', 'session.resume', 'sessions.stopAll',
  'media.remove', 'media.clear', 'media.move', 'media.play', 'media.pause', 'media.resume', 'media.stop',
  'media.seek', 'media.next', 'media.previous', 'media.setRepeat', 'media.setShuffle', 'media.setSubtitle',
  'input.pointerMove', 'input.pointerButton', 'input.scroll', 'input.text', 'input.key',
])

/** Input commands additionally require Settings.remoteInputEnabled. */
export function isInputCommand(type: CommandType): boolean {
  return type.startsWith('input.')
}
