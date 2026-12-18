import type { Size } from './geometry.ts'

/** Something that always knows its newest picture. Frames stay owned by the source: clone to keep. */
export interface FrameSource {
  readonly latest: VideoFrame | null
  subscribe(onFrame: () => void): () => void
  /**
   * The same pictures scaled by the capturer, far cheaper than scaling them ourselves. Its frames
   * lag a little behind `latest`, and their size may differ when the source changes shape.
   */
  scaled?: (size: Size) => ScaledFrames
}

export interface ScaledFrames {
  readonly frames: LatestFrame
  /** Idempotent. */
  release(): void
}

export class LatestFrame implements FrameSource {
  latest: VideoFrame | null = null
  /** Number of frames seen, lets pollers notice changes. */
  count = 0
  scaled?: (size: Size) => ScaledFrames
  private readonly listeners = new Set<() => void>()

  /** Takes ownership of `frame`. */
  put(frame: VideoFrame): void {
    this.latest?.close()
    this.latest = frame
    this.count++
    for (const listener of [...this.listeners]) listener()
  }

  subscribe(onFrame: () => void): () => void {
    this.listeners.add(onFrame)
    return () => void this.listeners.delete(onFrame)
  }

  clear(): void {
    this.latest?.close()
    this.latest = null
    this.listeners.clear()
  }

  /** Resolves with true once there is a picture, false after `ms` without one. */
  first(ms: number): Promise<boolean> {
    if (this.latest) return Promise.resolve(true)
    return new Promise(resolve => {
      const done = (ok: boolean): void => {
        clearTimeout(timer)
        off()
        resolve(ok)
      }
      const timer = setTimeout(() => done(false), ms)
      const off = this.subscribe(() => done(true))
    })
  }
}

export function frameSize(frame: VideoFrame): Size {
  return { width: frame.displayWidth, height: frame.displayHeight }
}
