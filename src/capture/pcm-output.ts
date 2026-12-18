/** Raw 16-bit audio blocks for AirPlay speakers, cut inside an AudioWorklet. */
import type { EngineOutput, PcmBlockMeta } from '../shared/engine.ts'
import { SAMPLE_RATE, audioHub } from './audio.ts'
import type { AudioTap } from './audio.ts'
import { PCM_START_MS } from './budgets.ts'
import { deferred } from './deferred.ts'
import type { Output, OutputInfo, Stats } from './output.ts'
import type { PcmMessage, PcmWorkletOptions } from './pcm-blocks.ts'
import { EngineError, within } from './util.ts'

type PcmSpec = Extract<EngineOutput, { kind: 'pcm' }>

export interface PcmEvents {
  onPcm(meta: PcmBlockMeta, data: Uint8Array): void
  onFatal(message: string): void
}

const FAILED = 'Audio processing could not be started.'

export class PcmOutput implements Output {
  private readonly spec: PcmSpec
  private readonly tap: AudioTap
  private readonly events: PcmEvents
  private readonly started = deferred<void>()
  private node: AudioWorkletNode | null = null
  private closed = false

  constructor(spec: PcmSpec, tap: AudioTap, events: PcmEvents) {
    this.spec = spec
    this.tap = tap
    this.events = events
    this.started.promise.catch(() => undefined)
  }

  async start(): Promise<void> {
    await audioHub.loadWorklet()
    if (this.closed) throw new EngineError('Cancelled.')
    const processorOptions: PcmWorkletOptions = {
      inputRate: SAMPLE_RATE,
      outputRate: this.spec.sampleRate,
      blockFrames: this.spec.blockFrames,
    }
    const node = new AudioWorkletNode(audioHub.ctx, 'farscreen-pcm', {
      numberOfInputs: 1,
      numberOfOutputs: 1,
      outputChannelCount: [1],
      channelCount: 2,
      channelCountMode: 'explicit',
      processorOptions,
    })
    this.node = node
    node.port.onmessage = (event: MessageEvent<PcmMessage>) => {
      if (this.closed) return
      const { frameIndex, frames, silent, data } = event.data
      this.events.onPcm({ frameIndex, frames, silent }, new Uint8Array(data))
      this.started.resolve()
    }
    node.onprocessorerror = () => {
      this.started.reject(new EngineError(FAILED))
      this.events.onFatal('Audio processing stopped unexpectedly.')
    }
    this.tap.output.connect(node)
    node.connect(audioHub.ctx.destination) // keeps the node pulled; the context has no output device
    await within(this.started.promise, PCM_START_MS, FAILED)
  }

  reconfigure(): void {}

  info(): OutputInfo {
    return {}
  }

  async stats(): Promise<Stats | null> {
    return null
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.started.reject(new EngineError('Cancelled.'))
    const node = this.node
    this.node = null
    if (!node) return
    node.port.onmessage = null
    node.port.postMessage('stop')
    node.disconnect()
  }
}
