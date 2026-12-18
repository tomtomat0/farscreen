/** Receiving end of the real-time stream: answers the computer's offer with minimal buffering. */
import type { RtcSignal } from '../../shared/engine.ts'
import { quiet } from './device.ts'
import { stereoAnswer } from './sdp.ts'

type RtcState = 'connecting' | 'connected' | 'disconnected' | 'failed'

export interface LiveHandlers {
  signal(signal: RtcSignal): void
  state(state: RtcState): void
  stream(stream: MediaStream): void
}

export class LivePlayer {
  readonly sessionId: string
  readonly hasVideo: boolean
  readonly hasAudio: boolean
  state: RtcState = 'connecting'
  private readonly handlers: LiveHandlers
  private readonly pc: RTCPeerConnection
  private readonly stream = new MediaStream()
  /** Signals are applied strictly one after the other. */
  private chain: Promise<void> = Promise.resolve()
  private early: RTCIceCandidateInit[] = []
  private described = false
  private closed = false

  constructor(sessionId: string, media: { audio: boolean; video: boolean }, handlers: LiveHandlers) {
    this.sessionId = sessionId
    this.hasAudio = media.audio
    this.hasVideo = media.video
    this.handlers = handlers
    this.pc = new RTCPeerConnection({ iceServers: [], bundlePolicy: 'max-bundle' })
    this.pc.ontrack = event => {
      lowDelay(event.receiver)
      for (const old of this.stream.getTracks()) {
        if (old.kind === event.track.kind && old !== event.track) this.stream.removeTrack(old)
      }
      this.stream.addTrack(event.track)
      handlers.stream(this.stream)
    }
    this.pc.onicecandidate = event => {
      if (this.closed) return
      const c = event.candidate
      if (!c || !c.candidate) handlers.signal({ type: 'end-of-candidates' })
      else handlers.signal({ type: 'candidate', candidate: c.candidate, sdpMid: c.sdpMid, sdpMLineIndex: c.sdpMLineIndex })
    }
    const report = (): void => this.report()
    this.pc.onconnectionstatechange = report
    this.pc.oniceconnectionstatechange = report
  }

  signal(signal: RtcSignal): void {
    this.chain = this.chain.then(() => this.apply(signal)).catch(() => {
      // A bad candidate is harmless; a bad offer means there will be no picture.
      if (signal.type === 'offer') this.set('failed')
    })
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.pc.ontrack = null
    this.pc.onicecandidate = null
    this.pc.onconnectionstatechange = null
    this.pc.oniceconnectionstatechange = null
    this.pc.close()
  }

  private async apply(signal: RtcSignal): Promise<void> {
    if (this.closed) return
    if (signal.type === 'offer') {
      await this.pc.setRemoteDescription({ type: 'offer', sdp: signal.sdp })
      if (this.closed) return
      this.described = true
      for (const c of this.early.splice(0)) quiet(this.pc.addIceCandidate(c))
      const answer = await this.pc.createAnswer()
      if (this.closed) return
      const sdp = stereoAnswer(answer.sdp ?? '')
      await this.pc.setLocalDescription({ type: 'answer', sdp })
      if (!this.closed) this.handlers.signal({ type: 'answer', sdp })
    } else if (signal.type === 'candidate') {
      const c = { candidate: signal.candidate, sdpMid: signal.sdpMid, sdpMLineIndex: signal.sdpMLineIndex }
      if (this.described) await this.pc.addIceCandidate(c)
      else this.early.push(c)
    }
  }

  private report(): void {
    // connectionState is missing in older browsers; ICE alone is a good substitute.
    const s: string = this.pc.connectionState || this.pc.iceConnectionState
    if (s === 'connected' || s === 'completed') this.set('connected')
    else if (s === 'disconnected') this.set('disconnected')
    else if (s === 'failed') this.set('failed')
    else if (s === 'connecting' || s === 'checking') this.set('connecting')
  }

  private set(state: RtcState): void {
    if (this.closed || this.state === state) return
    this.state = state
    this.handlers.state(state)
  }
}

/** Asks for the smallest playout buffer, under whichever name this browser has for it. */
function lowDelay(receiver: RTCRtpReceiver): void {
  const r = receiver as RTCRtpReceiver & { jitterBufferTarget?: number | null; playoutDelayHint?: number | null }
  try {
    if ('jitterBufferTarget' in r) r.jitterBufferTarget = 0
    else if ('playoutDelayHint' in r) (r as { playoutDelayHint: number }).playoutDelayHint = 0
  } catch {
    // keeps the browser's default buffer
  }
}
