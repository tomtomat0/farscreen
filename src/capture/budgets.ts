/**
 * How long the steps of a pipeline start may take before the engine gives up with a message of
 * its own. No DOM here: main imports this to wait at least as long, so that message wins.
 */
export const DISPLAY_MEDIA_MS = 10_000
export const DESKTOP_FIRST_FRAME_MS = 5000
export const PLAYER_OPEN_MS = 20_000
export const PLAYER_FIRST_FRAME_MS = 2000
export const RECORDER_START_MS = 12_000
export const PCM_START_MS = 5000

/** The slowest start the engine can still report on: picture and computer audio, or a file, then the output. */
export const ENGINE_START_BUDGET_MS =
  Math.max(DISPLAY_MEDIA_MS + DESKTOP_FIRST_FRAME_MS + DISPLAY_MEDIA_MS, PLAYER_OPEN_MS + PLAYER_FIRST_FRAME_MS) +
  Math.max(RECORDER_START_MS, PCM_START_MS)
