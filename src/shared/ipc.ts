/**
 * IPC contract between the main process and the app's own windows.
 *
 * Two preload scripts expose two different bridges with contextBridge:
 *   - src/preload/ui.ts       -> window.farscreen       (UiBridge)      tray panel + settings window
 *   - src/preload/capture.ts  -> window.farscreenEngine (EngineBridge)  hidden capture engine window
 */
import type { Command, CommandResult } from './commands.ts'
import type { AppState } from './model.ts'
import type { CaptureTarget, EncodedChunkMeta, EngineEvent, EngineRequest, PcmBlockMeta, RecorderChunkMeta } from './engine.ts'

export const UI_CHANNELS = {
  /** renderer -> main (invoke): () => AppState */
  getState: 'ui:get-state',
  /** main -> renderer (send): AppState */
  state: 'ui:state',
  /** renderer -> main (invoke): (command: Command) => CommandResult */
  command: 'ui:command',
  /** main -> renderer (send): UiSignal */
  signal: 'ui:signal',
} as const

export type WindowKind = 'panel' | 'settings'

/** One-off nudges from main to a window that are not part of the state. */
export type UiSignal =
  /** The panel was just shown (refresh thumbnails, focus the first control). */
  | { type: 'shown' }
  /** Open a given settings section. */
  | { type: 'section'; section: string }

export interface UiBridge {
  /** Which window this is; decided by main via the `?window=` query of the page URL. */
  readonly windowKind: WindowKind
  getState(): Promise<AppState>
  /** Subscribe to state snapshots. Returns an unsubscribe function. */
  onState(listener: (state: AppState) => void): () => void
  onSignal(listener: (signal: UiSignal) => void): () => void
  command(command: Command): Promise<CommandResult>
  /** Absolute path of a File dropped onto the window ('' when it has none). */
  pathForFile(file: File): string
}

export interface EngineBridge {
  /** Subscribe to requests from main. */
  onRequest(listener: (request: EngineRequest) => void): void
  sendEvent(event: EngineEvent): void
  sendChunk(pipelineId: string, meta: RecorderChunkMeta, data: Uint8Array): void
  sendPcm(pipelineId: string, meta: PcmBlockMeta, data: Uint8Array): void
  sendEncoded(pipelineId: string, meta: EncodedChunkMeta, data: Uint8Array): void
  /** Resolves once main will answer the next getDisplayMedia call with `target`. */
  prepareCapture(target: CaptureTarget): Promise<void>
}

declare global {
  interface Window {
    farscreen: UiBridge
    farscreenEngine: EngineBridge
  }
}
