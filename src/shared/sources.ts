/** What the pages say about the dialog of a Wayland desktop. */
import type { CaptureSource } from './model.ts'

/** The name of screen:portal where the desktop shares no single windows, as wlroots. */
export const ONLY_SCREENS = 'Shared screen'

/** What the desktop's dialog lets somebody choose. */
export function portalChoice(sources: Pick<CaptureSource, 'name'>[]): 'screen' | 'screen or window' {
  return sources.some(s => s.name === ONLY_SCREENS) ? 'screen' : 'screen or window'
}
