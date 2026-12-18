/** Small JPEGs of sources that are being captured, for phone remotes. */
import type { EngineEvent } from '../shared/engine.ts'
import { activeFrames } from './desktop.ts'
import { frameSize } from './frame-source.ts'
import { fitScale } from './geometry.ts'
import { log } from './util.ts'

export class Previews {
  private readonly send: (event: EngineEvent) => void
  private readonly sent = new Map<string, number>()
  private sourceIds: string[] = []
  private maxWidth = 480
  private timer: ReturnType<typeof setInterval> | undefined
  private busy = false

  constructor(send: (event: EngineEvent) => void) {
    this.send = send
  }

  set(sourceIds: string[], intervalMs: number, maxWidth: number): void {
    clearInterval(this.timer)
    this.sourceIds = [...new Set(sourceIds)]
    this.maxWidth = Math.max(64, maxWidth)
    this.sent.clear()
    if (this.sourceIds.length === 0) return
    this.timer = setInterval(() => void this.shoot(), Math.max(200, intervalMs))
    void this.shoot()
  }

  private async shoot(): Promise<void> {
    if (this.busy) return
    this.busy = true
    try {
      for (const sourceId of this.sourceIds) {
        const frames = activeFrames(sourceId)
        if (!frames?.latest || this.sent.get(sourceId) === frames.count) continue
        const count = frames.count
        const size = frameSize(frames.latest)
        const scale = fitScale(size, { width: this.maxWidth, height: Number.MAX_SAFE_INTEGER })
        const width = Math.max(1, Math.round(size.width * scale))
        const height = Math.max(1, Math.round(size.height * scale))
        const canvas = new OffscreenCanvas(width, height)
        const context = canvas.getContext('2d', { alpha: false })!
        context.imageSmoothingQuality = 'high'
        context.drawImage(frames.latest, 0, 0, width, height)
        const blob = await canvas.convertToBlob({ type: 'image/jpeg', quality: 0.7 })
        const jpegBase64 = toBase64(new Uint8Array(await blob.arrayBuffer()))
        if (!this.sourceIds.includes(sourceId)) continue
        this.sent.set(sourceId, count)
        this.send({ ev: 'preview', sourceId, jpegBase64, width, height })
      }
    } catch (err) {
      log('debug', 'preview failed', err)
    } finally {
      this.busy = false
    }
  }
}

function toBase64(bytes: Uint8Array): string {
  let binary = ''
  for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000))
  return btoa(binary)
}
