/**
 * One RAOP session: OPTIONS, [auth-setup], ANNOUNCE, SETUP, RECORD, volume, then real-time audio
 * until close() (TEARDOWN) or until the receiver goes away.
 */
import { randomBytes } from 'node:crypto'
import type { KeyObject } from 'node:crypto'
import { isIPv6 } from 'node:net'
import { FarscreenError, errorMessage } from '../../../shared/model.ts'
import type { PcmBlockMeta } from '../../../shared/engine.ts'
import type { Logger, PcmSink } from '../../core/types.ts'
import type { RaopSession, RaopTarget } from '../../core/wiring.ts'
import { authSetupBody, createAudioCipher } from './crypto.ts'
import type { AudioCipher } from './crypto.ts'
import { SessionClock, volumeBody } from './packets.ts'
import { planFor } from './plan.ts'
import type { RaopPlan } from './plan.ts'
import { RtspClient, connectRtsp } from './rtsp.ts'
import type { RtspResponse } from './rtsp.ts'
import { RaopSockets, RaopStreamer, answerTiming } from './streamer.ts'
import type { StreamStats } from './streamer.ts'

/** Tunables; production defaults in DEFAULT_INTERNALS, tests override them. */
export interface RaopInternals {
  log: Logger
  /**
   * Sync-packet latency in frames. Receivers add 11025 on top, so 11025 gives about 0.5 s
   * end to end on shairport-sync-like receivers.
   */
  syncLatency: number
  syncIntervalMs: number
  keepAliveMs: number
  connectTimeoutMs: number
  requestTimeoutMs: number
  teardownTimeoutMs: number
  /** Replaces the AirPort Express key (tests use their own key pair). */
  rsaPublicKey?: KeyObject
  /** Local address for the UDP sockets (default: all interfaces). */
  bindAddress?: string
  /** Jitter buffer: start after this many 352-frame packets, drop back to it above `jitterHigh`. */
  jitterTarget?: number
  jitterHigh?: number
}

export const DEFAULT_INTERNALS: Omit<RaopInternals, 'log'> = {
  syncLatency: 11025,
  syncIntervalMs: 1000,
  keepAliveMs: 25_000,
  connectTimeoutMs: 5000,
  requestTimeoutMs: 5000,
  teardownTimeoutMs: 1000,
}

class RetryWithAuthSetup extends Error {}

const ALAC_FMTP = 'a=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n'
const L16_FMTP = 'a=rtpmap:96 L16/44100/2\r\n'

function sdpFor(rtsp: RtspClient, plan: RaopPlan, cipher: AudioCipher | null): string {
  const local = isIPv6(rtsp.localAddress) ? `IN IP6 ${rtsp.localAddress}` : `IN IP4 ${rtsp.localAddress}`
  const remote = isIPv6(rtsp.remoteAddress) ? `IN IP6 ${rtsp.remoteAddress}` : `IN IP4 ${rtsp.remoteAddress}`
  return (
    `v=0\r\no=iTunes ${rtsp.sessionId} 0 ${local}\r\ns=iTunes\r\nc=${remote}\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\n` +
    (plan.codec === 'l16' ? L16_FMTP : ALAC_FMTP) +
    (cipher ? cipher.sdpLines : '')
  )
}

/** Transport header values, keys lower-cased. */
export function parseTransport(value: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const part of value.split(';')) {
    const i = part.indexOf('=')
    if (i > 0) out[part.slice(0, i).trim().toLowerCase()] = part.slice(i + 1).trim()
  }
  return out
}

const port = (v: string | undefined): number => {
  const n = Number(v)
  return Number.isInteger(n) && n > 0 && n < 65536 ? n : 0
}

function statusError(name: string, step: string, r: RtspResponse): FarscreenError {
  if (r.code === 453) return new FarscreenError('busy', `${name} is playing audio from another device.`)
  if (r.code === 403) {
    return new FarscreenError('unsupported', `${name} refused the connection. It may require pairing, which Farscreen does not support yet.`)
  }
  return new FarscreenError('rejected', `${name} refused to ${step} (error ${r.code}).`)
}

class Session implements RaopSession {
  readonly sink: PcmSink
  private readonly name: string
  private readonly log: Logger
  private readonly rtsp: RtspClient
  private readonly sockets: RaopSockets
  private readonly streamer: RaopStreamer
  private readonly internals: RaopInternals
  private keepAlive: ReturnType<typeof setInterval> | null = null
  private closing: Promise<void> | null = null
  private flushing = false
  private closedListeners: Array<(reason: string, info: { byReceiver: boolean }) => void> = []
  private lostReason: string | null = null
  private lostByReceiver = false

  constructor(o: {
    name: string; log: Logger; rtsp: RtspClient; sockets: RaopSockets; streamer: RaopStreamer; internals: RaopInternals
  }) {
    this.name = o.name
    this.log = o.log
    this.rtsp = o.rtsp
    this.sockets = o.sockets
    this.streamer = o.streamer
    this.internals = o.internals
    this.sink = {
      write: (block, meta) => this.write(block, meta),
      flush: () => this.flush(true),
      close: () => this.close(),
    }
    o.rtsp.onLost((reason, byPeer) => this.lost(reason, byPeer))
  }

  /** Starts sending (silence until PCM arrives) and the keep-alive. */
  start(): void {
    this.streamer.start()
    this.keepAlive = setInterval(() => {
      if (this.closing) return
      this.rtsp.request('OPTIONS', { uri: '*' }).catch(err => this.log.debug(`keep-alive failed: ${errorMessage(err)}`))
    }, this.internals.keepAliveMs)
  }

  private write(block: Buffer, meta: PcmBlockMeta): void {
    if (this.closing) return
    if (!((block as unknown) instanceof Uint8Array)) return
    const frames = meta?.frames
    if (!Number.isInteger(frames) || frames <= 0 || block.length !== frames * 4) {
      this.log.debug(`dropped a PCM block of ${block.length} bytes`)
      return
    }
    this.streamer.fifo.push(Buffer.isBuffer(block) ? block : Buffer.from((block as Uint8Array).buffer, (block as Uint8Array).byteOffset, (block as Uint8Array).byteLength))
  }

  /** Drops what is queued here and at the receiver; sending resumes right after the FLUSH. */
  private flush(clearInput: boolean): void {
    if (this.closing) return
    if (clearInput) this.streamer.fifo.clear()
    if (this.flushing) return
    this.flushing = true
    const pos = this.streamer.suspend()
    this.rtsp
      .request('FLUSH', { headers: { 'RTP-Info': `seq=${pos.seq};rtptime=${pos.ts}` } })
      .then(
        r => {
          if (r.code !== 200) this.log.debug(`FLUSH answered ${r.code}`)
        },
        err => this.log.debug(`FLUSH failed: ${errorMessage(err)}`),
      )
      .finally(() => {
        this.flushing = false
        if (!this.closing) this.streamer.resume()
      })
  }

  /** Sender counters (diagnostics and tests). */
  get stats(): StreamStats {
    return this.streamer.stats
  }

  onLag(): void {
    this.flush(false)
  }

  async setVolume(level: number): Promise<void> {
    if (this.closing) return
    const r = await this.rtsp.request('SET_PARAMETER', { contentType: 'text/parameters', body: volumeBody(level) })
    if (r.code !== 200) throw statusError(this.name, 'change the volume', r)
  }

  onClosed(listener: (reason: string, info: { byReceiver: boolean }) => void): void {
    if (this.lostReason !== null) {
      const reason = this.lostReason
      const info = { byReceiver: this.lostByReceiver }
      queueMicrotask(() => listener(reason, info))
      return
    }
    this.closedListeners.push(listener)
  }

  private lost(reason: string, byReceiver = false): void {
    if (this.closing) return
    this.lostReason = `The AirPlay session with ${this.name} ended: ${reason}`
    this.lostByReceiver = byReceiver
    this.log.info(`session lost: ${reason}`)
    void this.shutdown(false)
    for (const l of this.closedListeners.splice(0)) {
      try {
        l(this.lostReason, { byReceiver })
      } catch (err) {
        this.log.error('onClosed listener threw', err)
      }
    }
  }

  close(): Promise<void> {
    return this.shutdown(true)
  }

  private shutdown(teardown: boolean): Promise<void> {
    this.closing ??= (async () => {
      if (this.keepAlive) clearInterval(this.keepAlive)
      this.keepAlive = null
      this.streamer.stop()
      const s = this.streamer.stats
      this.log.info(`closing (sent ${s.sent}, resent ${s.resent}, underruns ${s.underruns}, dropped ${s.dropped})`)
      if (teardown && this.rtsp.open) {
        const t = this.internals.teardownTimeoutMs
        let timer: ReturnType<typeof setTimeout> | undefined
        await Promise.race([
          this.rtsp.request('TEARDOWN', { timeoutMs: t }).catch(() => undefined),
          new Promise(r => (timer = setTimeout(r, t + 200))),
        ])
        clearTimeout(timer)
      }
      this.rtsp.close()
      this.sockets.close()
    })()
    return this.closing
  }
}

/** Opens a session. Rejects with FarscreenError; every failure path releases all sockets. */
export async function openRaopSession(
  target: RaopTarget,
  options: { volume: number; clientName: string },
  internals: RaopInternals,
): Promise<RaopSession> {
  const result = planFor(target.txt)
  const name = target.name || target.host
  if (!result.ok) throw new FarscreenError('unsupported', result.reason)
  if (!Number.isInteger(target.port) || target.port <= 0 || target.port > 65535) {
    throw new FarscreenError('invalid', `${name} has no valid AirPlay port.`)
  }
  try {
    return await attempt(target, name, result.plan, false, options, internals)
  } catch (err) {
    if (!(err instanceof RetryWithAuthSetup)) throw err
    internals.log.info(`${name} refused ANNOUNCE, retrying with auth-setup`)
    try {
      return await attempt(target, name, result.plan, true, options, internals)
    } catch (again) {
      if (again instanceof RetryWithAuthSetup) {
        throw new FarscreenError('unsupported', `${name} refused the connection. It may require pairing, which Farscreen does not support yet.`)
      }
      throw again
    }
  }
}

async function attempt(
  target: RaopTarget, name: string, plan: RaopPlan, forceAuthSetup: boolean,
  options: { volume: number; clientName: string }, internals: RaopInternals,
): Promise<RaopSession> {
  const log = internals.log
  const clock = new SessionClock()
  let rtsp: RtspClient | null = null
  let sockets: RaopSockets | null = null
  let streamer: RaopStreamer | null = null
  let session: Session | null = null
  try {
    const sock = await connectRtsp(target.host, target.port, internals.connectTimeoutMs, name)
    rtsp = new RtspClient(sock, {
      name, password: target.password, digestUppercase: plan.digestUppercase, requestTimeoutMs: internals.requestTimeoutMs,
    })
    const client = rtsp
    // Timing replies must be live before SETUP.
    sockets = await RaopSockets.bind(isIPv6(client.remoteAddress), log, internals.bindAddress)
    answerTiming(sockets, clock, () => client.remoteAddress)

    const options1 = await client.request('OPTIONS', { uri: '*' })
    if (options1.code === 453) throw statusError(name, 'connect', options1)

    if (plan.authSetup || forceAuthSetup) {
      const r = await client.request('POST', { uri: '/auth-setup', contentType: 'application/octet-stream', body: authSetupBody() })
      if (r.code !== 200) log.debug(`auth-setup answered ${r.code}`)
    }

    const cipher = plan.crypto === 'rsa' ? createAudioCipher(internals.rsaPublicKey) : null
    const clientName = options.clientName.replace(/[\r\n]/g, ' ').slice(0, 100)
    const announce = await client.request('ANNOUNCE', {
      contentType: 'application/sdp',
      body: sdpFor(client, plan, cipher),
      headers: clientName ? { 'X-Apple-Client-Name': clientName } : {},
    })
    if (announce.code === 403 && plan.mfi && !plan.authSetup && !forceAuthSetup) throw new RetryWithAuthSetup()
    if (announce.code !== 200) throw statusError(name, 'start the audio session', announce)

    const setup = await client.request('SETUP', {
      headers: {
        Transport: `RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=${sockets.controlPort};timing_port=${sockets.timingPort}`,
      },
    })
    if (setup.code !== 200) throw statusError(name, 'set up the audio stream', setup)
    const transport = parseTransport(setup.headers.transport ?? '')
    const audioPort = port(transport.server_port)
    const controlPort = port(transport.control_port)
    if (!audioPort || !controlPort) {
      throw new FarscreenError('rejected', `${name} did not say where to send the audio.`)
    }
    const sessionToken = (setup.headers.session ?? '').split(';')[0]!.trim()
    if (sessionToken && !/[\r\n]/.test(sessionToken)) client.session = sessionToken
    if (/^\s*disconnected/i.test(setup.headers['audio-jack-status'] ?? '')) {
      log.warn(`${name} reports that nothing is plugged into its audio output`)
    }

    const seqStart = randomBytes(2).readUInt16BE(0)
    const rtpStart = randomBytes(4).readUInt32BE(0)
    streamer = new RaopStreamer(sockets, clock, {
      log,
      remoteAddress: client.remoteAddress,
      audioPort,
      controlPort,
      codec: plan.codec,
      encrypt: cipher ? b => cipher.encrypt(b) : null,
      syncLatency: internals.syncLatency,
      syncEveryPackets: Math.max(1, Math.round(internals.syncIntervalMs / ((352 * 1000) / 44100))),
      seqStart,
      rtpStart,
      ssrc: randomBytes(4).readUInt32BE(0),
      onLag: () => session?.onLag(),
      jitterTarget: internals.jitterTarget,
      jitterHigh: internals.jitterHigh,
    })

    const record = await client.request('RECORD', {
      headers: { Range: 'npt=0-', 'RTP-Info': `seq=${seqStart};rtptime=${rtpStart}` },
    })
    if (record.code !== 200) throw statusError(name, 'start playing', record)
    const latency = record.headers['audio-latency']
    log.info(
      `streaming to ${name} (${plan.codec}${cipher ? ', encrypted' : ''}${latency ? `, receiver latency ${latency} frames` : ''})`,
    )

    const s = new Session({ name, log, rtsp: client, sockets, streamer, internals })
    session = s
    s.start()
    const vol = await client.request('SET_PARAMETER', { contentType: 'text/parameters', body: volumeBody(options.volume) })
    if (vol.code !== 200) log.debug(`initial volume answered ${vol.code}`)
    if (!client.open) {
      throw new FarscreenError('closed', `${name} closed the connection.`)
    }
    return s
  } catch (err) {
    if (session) await session.close().catch(() => undefined)
    streamer?.stop()
    rtsp?.close()
    sockets?.close()
    if (err instanceof FarscreenError || err instanceof RetryWithAuthSetup) throw err
    throw new FarscreenError('unreachable', `Could not start AirPlay audio on ${name}.`, { cause: err })
  }
}
