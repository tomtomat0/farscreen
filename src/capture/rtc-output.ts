/** WebRTC output to one browser receiver. The engine always makes the offers. */
import type { AudioParams, RtcSignal, VideoParams } from '../shared/engine.ts'
import type { FramePump } from './frame-pump.ts'
import { fitScale } from './geometry.ts'
import type { Output, OutputInfo, Stats } from './output.ts'
import { orderVideoCodecs, tuneAnswer } from './sdp.ts'
import { Serial, log } from './util.ts'

type RtcState = 'new' | 'connecting' | 'connected' | 'disconnected' | 'failed' | 'closed'

export interface RtcEvents {
  onSignal(signal: RtcSignal): void
  onState(state: RtcState): void
}

/** Waits before each ICE restart once a connection was lost; afterwards it counts as failed. */
const RESTART_DELAYS_MS = [0, 2000, 4000, 8000]
const DISCONNECT_GRACE_MS = 3000

export class RtcOutput implements Output {
  private readonly pc = new RTCPeerConnection({ iceServers: [], bundlePolicy: 'max-bundle' })
  private readonly events: RtcEvents
  private readonly signals = new Serial()
  private readonly parameters = new Serial()
  private readonly queued: RTCIceCandidateInit[] = []
  private pump: FramePump | null = null
  private videoSender: RTCRtpSender | null = null
  private audioSender: RTCRtpSender | null = null
  private video: VideoParams | null
  private audio: AudioParams | null
  private needsOffer = false
  private closed = false
  private restarts = 0
  private restartTimer: ReturnType<typeof setTimeout> | undefined
  private reported: RtcState = 'new'
  private lastBytes = 0
  private lastStatsAt = 0

  constructor(params: { video: VideoParams | null; audio: AudioParams | null }, events: RtcEvents) {
    this.video = params.video
    this.audio = params.audio
    this.events = events
    this.pc.onicecandidate = ({ candidate }) => {
      if (this.closed) return
      if (!candidate || candidate.candidate === '') {
        if (!candidate) this.events.onSignal({ type: 'end-of-candidates' })
        return
      }
      this.events.onSignal({
        type: 'candidate',
        candidate: candidate.candidate,
        sdpMid: candidate.sdpMid,
        sdpMLineIndex: candidate.sdpMLineIndex,
      })
    }
    this.pc.onconnectionstatechange = () => this.onConnectionState()
  }

  addVideo(pump: FramePump): void {
    this.pump = pump
    pump.onResize = () => this.applyVideoParameters()
    const transceiver = this.pc.addTransceiver(pump.track, {
      direction: 'sendonly',
      sendEncodings: [this.videoEncoding()],
    })
    this.videoSender = transceiver.sender
    try {
      transceiver.setCodecPreferences(orderVideoCodecs(RTCRtpSender.getCapabilities('video')?.codecs ?? []))
    } catch (err) {
      log('warn', 'codec preference not applied', err)
    }
  }

  addAudio(track: MediaStreamTrack): void {
    this.audioSender = this.pc.addTransceiver(track, {
      direction: 'sendonly',
      sendEncodings: [{ maxBitrate: this.audioBitrate() }],
    }).sender
  }

  async start(): Promise<void> {
    await this.offer(false)
  }

  /** Offers again after media was added to a running connection. */
  renegotiate(): void {
    void this.offer(false).catch(err => log('warn', 'renegotiation failed', err))
  }

  reconfigure(video: VideoParams | null, audio: AudioParams | null): void {
    this.video = video
    this.audio = audio
    this.applyVideoParameters()
    this.change(this.audioSender, p => {
      if (p.encodings[0]) p.encodings[0].maxBitrate = this.audioBitrate()
    })
  }

  signal(signal: RtcSignal): void {
    void this.signals.run(() => this.handle(signal)).catch(err => log('warn', `remote ${signal.type} rejected`, err))
  }

  info(): OutputInfo {
    const size = this.pump?.size
    if (!size) return {}
    const scale = this.scaleDown()
    return { width: Math.round(size.width / scale), height: Math.round(size.height / scale) }
  }

  async stats(): Promise<Stats | null> {
    if (this.closed || this.pc.connectionState !== 'connected') return null
    const report = await this.pc.getStats()
    const stats: Stats = {}
    let bytes = 0
    report.forEach((entry: any) => {
      if (entry.type === 'outbound-rtp') {
        bytes += entry.bytesSent ?? 0
        if (entry.kind === 'video') {
          stats.width = entry.frameWidth
          stats.height = entry.frameHeight
          stats.fps = entry.framesPerSecond === undefined ? undefined : Math.round(entry.framesPerSecond)
        }
      } else if (entry.type === 'candidate-pair' && entry.nominated && entry.currentRoundTripTime !== undefined) {
        stats.rttMs = Math.round(entry.currentRoundTripTime * 1000)
      }
    })
    const now = performance.now()
    if (this.lastStatsAt > 0) stats.bitrateKbps = Math.max(0, Math.round(((bytes - this.lastBytes) * 8) / (now - this.lastStatsAt)))
    this.lastBytes = bytes
    this.lastStatsAt = now
    return stats
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    clearTimeout(this.restartTimer)
    if (this.pump) this.pump.onResize = null
    this.pc.onicecandidate = null
    this.pc.onconnectionstatechange = null
    this.pc.close()
  }

  private async offer(iceRestart: boolean): Promise<void> {
    if (this.closed) return
    // While an offer is unanswered, only an ICE restart may replace it.
    if (this.pc.signalingState !== 'stable' && !iceRestart) {
      this.needsOffer = true
      return
    }
    this.needsOffer = false
    const description = await this.pc.createOffer({ iceRestart })
    if (this.closed) return
    await this.pc.setLocalDescription(description)
    if (this.closed) return
    this.events.onSignal({ type: 'offer', sdp: description.sdp ?? '' })
  }

  private async handle(signal: RtcSignal): Promise<void> {
    if (this.closed) return
    if (signal.type === 'answer') {
      if (this.pc.signalingState !== 'have-local-offer') {
        log('debug', `ignoring an answer in state ${this.pc.signalingState}`)
        return
      }
      const startVideoKbps = Math.min(6000, Math.max(300, (this.video?.bitrateKbps ?? 1000) * 0.6))
      await this.pc.setRemoteDescription({ type: 'answer', sdp: tuneAnswer(signal.sdp, { startVideoKbps }) })
      for (const candidate of this.queued.splice(0)) await this.addCandidate(candidate)
      this.applyVideoParameters()
      if (this.needsOffer) await this.offer(false)
    } else if (signal.type === 'candidate') {
      const { candidate, sdpMid, sdpMLineIndex } = signal
      if (this.pc.remoteDescription) await this.addCandidate({ candidate, sdpMid, sdpMLineIndex })
      else this.queued.push({ candidate, sdpMid, sdpMLineIndex })
    } else if (signal.type === 'offer') {
      log('warn', 'ignoring an offer from the receiver')
    }
  }

  private async addCandidate(candidate: RTCIceCandidateInit): Promise<void> {
    if (this.closed) return
    // One unusable candidate (an unresolvable .local name, say) must not stop the others.
    await this.pc.addIceCandidate(candidate).catch(err => log('debug', 'candidate rejected', err))
  }

  private onConnectionState(): void {
    if (this.closed) return
    const state = this.pc.connectionState
    if (state === 'connected') {
      clearTimeout(this.restartTimer)
      this.restarts = 0
      this.report('connected')
    } else if (state === 'disconnected') {
      this.report('disconnected')
      this.scheduleRestart(DISCONNECT_GRACE_MS)
    } else if (state === 'failed') {
      const delay = RESTART_DELAYS_MS[this.restarts]
      if (delay === undefined) {
        this.report('failed')
        return
      }
      this.report('disconnected') // not final yet
      this.scheduleRestart(delay)
    } else if (this.reported !== 'disconnected') {
      this.report(state)
    }
  }

  private scheduleRestart(delay: number): void {
    clearTimeout(this.restartTimer)
    this.restartTimer = setTimeout(() => {
      if (this.closed || this.pc.connectionState === 'connected') return
      this.restarts++
      log('info', `restarting ICE (attempt ${this.restarts})`)
      void this.signals.run(() => this.offer(true)).catch(err => log('warn', 'ICE restart failed', err))
    }, delay)
  }

  private report(state: RtcState): void {
    if (state === this.reported) return
    this.reported = state
    this.events.onState(state)
  }

  private scaleDown(): number {
    const size = this.pump?.size
    // With a border the pump already draws at the final size.
    if (!size || !this.video || this.video.underscanPercent > 0) return 1
    return 1 / fitScale(size, { width: this.video.maxWidth, height: this.video.maxHeight })
  }

  private videoEncoding(): RTCRtpEncodingParameters {
    return {
      maxBitrate: (this.video?.bitrateKbps ?? 300) * 1000,
      // The pump keeps the rate. A limit at exactly that rate would drop every slightly early frame.
      maxFramerate: Math.ceil((this.video?.maxFps ?? 10) * 1.25),
      scaleResolutionDownBy: this.scaleDown(),
    }
  }

  private applyVideoParameters(): void {
    this.change(this.videoSender, p => {
      if (p.encodings[0]) Object.assign(p.encodings[0], this.videoEncoding())
      // Sharp text is worth more than frames for 'detail'; the other way round for video.
      p.degradationPreference = this.video?.hint === 'motion' ? 'maintain-framerate' : 'maintain-resolution'
    })
  }

  private audioBitrate(): number {
    return Math.min(256, Math.max(32, this.audio?.bitrateKbps ?? 128)) * 1000
  }

  /** getParameters/setParameters pairs must not overlap, or the later one is refused. */
  private change(sender: RTCRtpSender | null, edit: (p: RTCRtpSendParameters & { degradationPreference?: string }) => void): void {
    if (!sender) return
    void this.parameters
      .run(async () => {
        if (this.closed) return
        const parameters = sender.getParameters()
        edit(parameters)
        await sender.setParameters(parameters)
      })
      .catch(err => {
        if (!this.closed) log('warn', 'encoder parameters not applied', err)
      })
  }
}
