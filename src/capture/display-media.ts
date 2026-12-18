/** The only place that calls getDisplayMedia. */
import type { CaptureTarget } from '../shared/engine.ts'
import { DISPLAY_MEDIA_MS } from './budgets.ts'
import { Serial, within } from './util.ts'

const turn = new Serial()

/**
 * getDisplayMedia cannot say which source it wants; main decides when Chromium asks it. So main
 * is told first, and the pair (announce, request) is never interleaved with another one.
 */
export function openDisplayMedia(target: CaptureTarget, constraints: MediaStreamConstraints): Promise<MediaStream> {
  return turn.run(async () => {
    await window.farscreenEngine.prepareCapture(target)
    const request = navigator.mediaDevices.getDisplayMedia(constraints)
    let late = false
    // A request that answers after we gave up must not leave a capture running.
    request.then(stream => late && stopStream(stream), () => undefined)
    try {
      return await within(request, DISPLAY_MEDIA_MS, 'Windows did not start the capture in time. Try again.')
    } catch (err) {
      late = true
      throw err
    }
  })
}

export function stopStream(stream: MediaStream | null): void {
  for (const track of stream?.getTracks() ?? []) track.stop()
}
