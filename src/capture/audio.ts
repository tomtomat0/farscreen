/**
 * The engine's audio graph. Everything runs through one AudioContext, which gives every consumer
 * an unbroken 48 kHz stream however the sources come and go: loopback capture may deliver nothing
 * while the computer is silent or its output device changes.
 */
import { openDisplayMedia, stopStream } from './display-media.ts'
import { log } from './util.ts'

export const SAMPLE_RATE = 48000

class AudioHub {
  private context: AudioContext | null = null
  private users = 0
  private idleTimer: ReturnType<typeof setTimeout> | undefined
  private worklet: Promise<void> | null = null

  /** No output device: nothing is ever played locally, and no device change can stall the clock. */
  get ctx(): AudioContext {
    if (!this.context) {
      const options = { sampleRate: SAMPLE_RATE, latencyHint: 'interactive', sinkId: { type: 'none' } }
      const ctx = new AudioContext(options as AudioContextOptions)
      ctx.onstatechange = () => {
        if (this.users > 0 && ctx.state !== 'running' && ctx.state !== 'closed') void ctx.resume().catch(() => undefined)
      }
      this.context = ctx
    }
    return this.context
  }

  async retain(): Promise<void> {
    this.users++
    clearTimeout(this.idleTimer)
    if (this.ctx.state !== 'running') await this.ctx.resume()
  }

  release(): void {
    if (--this.users > 0) return
    clearTimeout(this.idleTimer)
    this.idleTimer = setTimeout(() => {
      if (this.users === 0) void this.context?.suspend().catch(() => undefined)
    }, 2000)
  }

  loadWorklet(): Promise<void> {
    this.worklet ??= this.ctx.audioWorklet.addModule('pcm-worklet.js').catch(err => {
      this.worklet = null
      throw err
    })
    return this.worklet
  }
}

export const audioHub = new AudioHub()

/** One consumer's tap: input nodes come and go, the output stays, pausing is silence. */
export class AudioTap {
  readonly output: GainNode
  private readonly silence: ConstantSourceNode
  private source: AudioNode | null = null
  private released = false

  private constructor() {
    this.output = new GainNode(audioHub.ctx, { gain: 1, channelCount: 2, channelCountMode: 'explicit' })
    // Without any active input the graph would deliver no samples at all and stall recordings.
    this.silence = new ConstantSourceNode(audioHub.ctx, { offset: 0 })
    this.silence.connect(this.output)
    this.silence.start()
  }

  static async create(): Promise<AudioTap> {
    await audioHub.retain()
    return new AudioTap()
  }

  connect(source: AudioNode | null): void {
    if (source === this.source) return
    try {
      this.source?.disconnect(this.output)
    } catch {
      // already disconnected
    }
    this.source = source
    source?.connect(this.output)
  }

  setPaused(paused: boolean): void {
    const now = audioHub.ctx.currentTime
    const gain = this.output.gain
    gain.cancelScheduledValues(now)
    gain.setValueAtTime(gain.value, now)
    gain.linearRampToValueAtTime(paused ? 0 : 1, now + 0.015) // avoids a click
  }

  toTrack(): MediaStreamTrack {
    const destination = new MediaStreamAudioDestinationNode(audioHub.ctx, { channelCount: 2 })
    this.output.connect(destination)
    const track = destination.stream.getAudioTracks()[0]!
    track.contentHint = 'music'
    return track
  }

  release(): void {
    if (this.released) return
    this.released = true
    this.connect(null)
    this.silence.stop()
    this.silence.disconnect()
    this.output.disconnect()
    audioHub.release()
  }
}

/** Computer audio, captured once for all consumers. */
class SystemAudio {
  private readonly consumers = new Map<object, { muteLocal: boolean }>()
  private bus: GainNode | null = null
  private stream: MediaStream | null = null
  private node: MediaStreamAudioSourceNode | null = null
  private openedMuted = false
  private device = ''
  private work: Promise<void> | null = null
  private retryTimer: ReturnType<typeof setTimeout> | undefined
  private retryDelay = 1000
  private lastError: unknown = null

  constructor() {
    let timer: ReturnType<typeof setTimeout> | undefined
    navigator.mediaDevices.addEventListener('devicechange', () => {
      clearTimeout(timer)
      timer = setTimeout(() => void this.onDeviceChange(), 600)
    })
  }

  /** Node carrying the computer's sound. Rejects when `required` and nothing can be captured. */
  async acquire(key: object, muteLocal: boolean, required: boolean): Promise<AudioNode> {
    this.bus ??= new GainNode(audioHub.ctx, { channelCount: 2, channelCountMode: 'explicit' })
    this.consumers.set(key, { muteLocal })
    await this.sync()
    if (required && !this.live) {
      this.release(key)
      throw this.lastError ?? new Error('no loopback audio')
    }
    return this.bus
  }

  release(key: object): void {
    if (this.consumers.delete(key)) void this.sync()
  }

  private get live(): boolean {
    return this.stream?.getAudioTracks()[0]?.readyState === 'live'
  }

  private get wantMuted(): boolean {
    return [...this.consumers.values()].some(c => c.muteLocal)
  }

  /** Brings the capture in line with what the consumers want, until nothing changed meanwhile. */
  private sync(): Promise<void> {
    this.work ??= (async () => {
      // Yield once, so `work` is assigned before the body can finish and clear it.
      await Promise.resolve()
      try {
        for (;;) {
          if (this.consumers.size === 0) {
            this.close()
            return
          }
          if (this.live && this.openedMuted === this.wantMuted) return
          this.close()
          if (!(await this.open(this.wantMuted))) return
        }
      } finally {
        this.work = null
      }
    })()
    return this.work
  }

  private async open(muted: boolean): Promise<boolean> {
    clearTimeout(this.retryTimer)
    try {
      const stream = await openDisplayMedia(
        { sourceId: null, audio: muted ? 'loopback-muted' : 'loopback' },
        // Chromium would otherwise treat this as a microphone: mono, with noise suppression.
        {
          video: false,
          audio: { echoCancellation: false, noiseSuppression: false, autoGainControl: false, channelCount: 2 },
        },
      )
      const track = stream.getAudioTracks()[0]
      if (!track) throw new Error('loopback stream has no audio track')
      track.onended = () => {
        if (this.stream !== stream) return
        log('warn', 'computer audio capture ended, reopening')
        this.scheduleRetry()
      }
      this.stream = stream
      this.openedMuted = muted
      this.node = new MediaStreamAudioSourceNode(audioHub.ctx, { mediaStream: stream })
      this.node.connect(this.bus!)
      this.device = await defaultOutput()
      this.retryDelay = 1000
      this.lastError = null
      return true
    } catch (err) {
      this.lastError = err
      log('warn', 'computer audio is not available', err)
      this.scheduleRetry()
      return false
    }
  }

  private close(): void {
    clearTimeout(this.retryTimer)
    this.node?.disconnect()
    this.node = null
    const stream = this.stream
    this.stream = null
    stopStream(stream)
  }

  private scheduleRetry(): void {
    clearTimeout(this.retryTimer)
    this.retryTimer = setTimeout(() => {
      if (this.consumers.size > 0) void this.sync()
    }, this.retryDelay)
    this.retryDelay = Math.min(15_000, this.retryDelay * 2)
  }

  /** Loopback stays bound to the output device it was opened on, so follow the new default. */
  private async onDeviceChange(): Promise<void> {
    if (this.consumers.size === 0) return
    const device = await defaultOutput()
    if (this.live && device === this.device) return
    log('info', 'default sound output changed, following it')
    await this.work
    this.close()
    this.retryDelay = 1000
    await this.sync()
  }
}

async function defaultOutput(): Promise<string> {
  try {
    const outputs = (await navigator.mediaDevices.enumerateDevices()).filter(d => d.kind === 'audiooutput')
    const device = outputs.find(d => d.deviceId === 'default') ?? outputs[0]
    return device ? `${device.groupId}|${device.label}` : ''
  } catch {
    return ''
  }
}

export const systemAudio = new SystemAudio()
