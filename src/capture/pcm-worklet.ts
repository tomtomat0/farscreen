/** AudioWorklet module: turns the graph's audio into 16-bit PCM messages (see pcm-blocks.ts). */
import { PcmBlocker } from './pcm-blocks.ts'
import type { PcmWorkletOptions } from './pcm-blocks.ts'

interface WorkletProcessorLike {
  readonly port: MessagePort
}
declare const AudioWorkletProcessor: { new (): WorkletProcessorLike }
declare function registerProcessor(name: string, ctor: new (options: any) => WorkletProcessorLike): void

const QUANTUM = 128
const ZEROS = new Float32Array(QUANTUM)

class FarscreenPcm extends AudioWorkletProcessor {
  private running = true
  private readonly blocker: PcmBlocker

  constructor(options: { processorOptions: PcmWorkletOptions }) {
    super()
    this.blocker = new PcmBlocker(options.processorOptions, message => this.port.postMessage(message, [message.data]))
    this.port.onmessage = () => {
      this.running = false
    }
  }

  process(inputs: Float32Array[][]): boolean {
    if (!this.running) return false
    // An idle graph delivers no channels at all: that is silence, and the clock must keep going.
    const input = inputs[0]
    const left = input?.[0] ?? ZEROS
    this.blocker.push(left, input?.[1] ?? left)
    return true
  }
}

registerProcessor('farscreen-pcm', FarscreenPcm)
