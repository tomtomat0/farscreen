/**
 * Collects float stereo samples into signed 16-bit interleaved messages whose length is an exact
 * multiple of `blockFrames`. Pure; runs inside the audio worklet.
 */
import { StereoResampler } from './resampler.ts'

export interface PcmMessage {
  frameIndex: number
  frames: number
  silent: boolean
  data: ArrayBuffer
}

export interface PcmWorkletOptions {
  inputRate: number
  outputRate: number
  blockFrames: number
}

/** Blocks are batched up to about this duration to keep the number of IPC messages low. */
const BATCH_MS = 16

export class PcmBlocker {
  private readonly messageFrames: number
  private readonly resampler: StereoResampler | null
  private readonly emit: (message: PcmMessage) => void
  private buffer: Int16Array<ArrayBuffer>
  private filled = 0
  private frameIndex = 0
  private silent = true

  constructor(options: PcmWorkletOptions, emit: (message: PcmMessage) => void) {
    const { inputRate, outputRate, blockFrames } = options
    if (!Number.isInteger(blockFrames) || blockFrames <= 0) throw new RangeError('blockFrames must be a positive integer')
    const blocks = Math.max(1, Math.floor((outputRate * BATCH_MS) / 1000 / blockFrames))
    this.messageFrames = blocks * blockFrames
    this.resampler = inputRate === outputRate ? null : new StereoResampler(inputRate, outputRate)
    this.emit = emit
    this.buffer = new Int16Array(this.messageFrames * 2)
  }

  push(left: Float32Array, right: Float32Array): void {
    if (this.resampler) {
      this.resampler.process(left, right, this.add)
    } else {
      for (let i = 0; i < left.length; i++) this.add(left[i]!, right[i]!)
    }
  }

  private add = (left: number, right: number): void => {
    const l = toInt16(left)
    const r = toInt16(right)
    const at = this.filled * 2
    this.buffer[at] = l
    this.buffer[at + 1] = r
    if (l !== 0 || r !== 0) this.silent = false
    if (++this.filled < this.messageFrames) return
    const data = this.buffer.buffer
    this.buffer = new Int16Array(this.messageFrames * 2)
    this.filled = 0
    const message = { frameIndex: this.frameIndex, frames: this.messageFrames, silent: this.silent, data }
    this.frameIndex += this.messageFrames
    this.silent = true
    this.emit(message)
  }
}

export function toInt16(sample: number): number {
  const v = Math.round(sample * 32767)
  return v > 32767 ? 32767 : v < -32768 ? -32768 : v || 0
}
