/**
 * AirPlay screen mirroring sender: FairPlay SAP, the RTSP SETUP sequence of a mirroring session,
 * and the H.264 data stream (type 110) with its heartbeat and /feedback keep-alive.
 *
 * Protocol knowledge from doubletake (https://github.com/omarroth/doubletake, LGPL-3.0-or-later),
 * mirror.go (setupMirrorSessionAttempt, sessionPlist, controlPlist, feedbackLoop, Close),
 * compatibility.go (compatibilityForReceiver), fairplay.go (FairPlaySetup) and event_channel.go.
 * Rewritten in TypeScript; this file is distributed under GPL-3.0-or-later as part of Farscreen
 * (see THIRD_PARTY_NOTICES.md).
 *
 * Sequence: [POST /fp-setup m1, m3] -> SETUP control (session root, combined /info) -> event
 * channel -> [RECORD] -> SETUP audio (type 96, see audio.ts) -> SETUP video (type 110) -> TCP data
 * connection -> [RECORD] -> codec packet + pictures, heartbeat every second, POST /feedback every
 * two seconds -> TEARDOWN. Receivers that refuse the control-only SETUP get the older media-first
 * order (audio SETUP carries the session root).
 *
 * Pictures are encrypted with ChaCha20-Poly1305 keyed from the pairing secret on receivers with
 * CoreUtils pairing (Apple TV, AirPlay 2 TVs), otherwise with AES-128-CTR keyed from the stream key
 * that FairPlay hands over (or the descriptor's shk).
 */
import { createSocket } from 'node:dgram'
import type { Socket as UdpSocket } from 'node:dgram'
import { randomBytes, randomUUID } from 'node:crypto'
import { Socket } from 'node:net'
import { Emitter } from '../../../core/emitter.ts'
import type { Logger, MirrorFormat, MirrorSink, MirrorSinkEvents } from '../../../core/types.ts'
import type { EncodedChunkMeta, PcmBlockMeta } from '../../../../shared/engine.ts'
import { FarscreenError, errorMessage } from '../../../../shared/model.ts'
import { timingReply } from '../ap2.ts'
import type { SenderInfo } from '../ap2.ts'
import { eventKeys } from '../pairing.ts'
import { decodeBplist, dictOf, encodeBplist, num, parsePlist } from '../plist.ts'
import type { PlistValue } from '../plist.ts'
import { hasBit } from '../profile.ts'
import { Wire } from '../wire.ts'
import type { WireResponse } from '../wire.ts'
import { AUDIO_CT_ALAC, AUDIO_FORMAT_ALAC, AUDIO_SAMPLE_RATE, AUDIO_SPF, MirrorAudio } from './audio.ts'
import type { AudioSecurity } from './audio.ts'
import { MirrorClock, nowMs } from './clock.ts'
import { FAIRPLAY_ENCRYPTION_TYPE, FairPlaySender } from './fairplay/fpsap.ts'
import {
  AesCtrPictures, ChachaPictures, codecHeader, codecPayload, heartbeatHeader, parseAvcc, toFourByteLengths, videoAesKeys,
  videoChachaKey, videoHeader,
} from './stream.ts'
import type { PictureCipher } from './stream.ts'

export const MIRROR_UA = 'AirPlay/935.7.1'
export const MIRROR_SOURCE_VERSION = '980.71.1'
const BPLIST = 'application/x-apple-binary-plist'
/** NTP epoch (1900) to Unix epoch (1970), seconds. */
const NTP_OFFSET = 0x83aa7e80

/** Feature bits (AirPlay features word). */
export const FEATURE = {
  screenMirroring: 7,
  fairPlaySap: 14,
  ptp: 41,
  audioStreamConnections: 59,
} as const
const CORE_UTILS_BITS = [38, 43, 46, 48]

/** How far ahead of its capture a picture is due on screen. */
export const VIDEO_LEAD_MS = 150
/** Sound plays this long after its capture: the same as the picture, so the two stay in step. */
const AUDIO_LATENCY_SAMPLES = Math.round((VIDEO_LEAD_MS / 1000) * AUDIO_SAMPLE_RATE)
const HEARTBEAT_MS = 1000
const FEEDBACK_MS = 2000
const MAX_FEEDBACK_FAILURES = 3
/** Bytes queued on the data connection before pictures are dropped (about a second at 8 Mbit/s). */
const MAX_QUEUED_BYTES = 1024 * 1024
const KEY_FRAME_REQUEST_MS = 500
const ASYNC_CLOCK_WAIT_MS = 3000
const SETUP_ORDER_REJECTED = new Set([400, 405, 406, 415, 455, 501])
const SETUP_SHAPE_REJECTED = new Set([400, 406, 415, 455, 501])
/** Formats when the receiver does not tell its display (the configuration known to work on Apple TV). */
const FALLBACK_DISPLAY = { width: 1280, height: 720, fps: 30 }
const MAX_KBPS = 8000
/** Never fewer pictures a second: a near-still stream leaves Apple TVs on the first picture. */
export const MIN_MIRROR_FPS = 10

export interface MirrorOptions {
  /** Authenticated control connection (HAP-encrypted when `secret` is set). Owned by the caller. */
  control: Wire
  /** Pairing secret (SRP K of transient pairing, X25519 secret of pair-verify), if paired. */
  secret: Buffer | null
  /** Receiver address and AirPlay port (for the RTSP URIs and the extra connections). */
  host: string
  port: number
  name: string
  features: bigint
  /** Receiver's sourceVersion (srcvers), when known. */
  sourceVersion: string | null
  sender: SenderInfo
  log: Logger
  want: MirrorFormat
  /** Send the computer's sound along (writeAudio). */
  audio?: boolean
  /** Force a timing protocol (the NTP fallback after a PTP attempt failed). */
  timing?: 'NTP' | 'PTP'
  requestTimeoutMs?: number
  /** The session died after it started: by the receiver (it ended mirroring) or the network. */
  onLost: (byReceiver: boolean, reason: string) => void
}

export interface MirrorPolicy {
  encrypted: boolean
  coreUtils: boolean
  fairPlay: boolean
  timing: 'NTP' | 'PTP'
  recordBeforeMediaSetup: boolean
  audioStreamConnections: boolean
}

function versionAtLeast(version: string | null, min: [number, number, number]): boolean {
  const m = /^(\d+)(?:\.(\d+))?(?:\.(\d+))?/.exec(version ?? '')
  if (!m) return false
  const v = [Number(m[1]), Number(m[2] ?? 0), Number(m[3] ?? 0)]
  for (let i = 0; i < 3; i++) if (v[i] !== min[i]) return v[i]! > min[i]!
  return true
}

export function mirrorPolicy(features: bigint, sourceVersion: string | null, encrypted: boolean): MirrorPolicy {
  const coreUtils = encrypted && CORE_UTILS_BITS.some(b => hasBit(features, b))
  return {
    encrypted,
    coreUtils,
    fairPlay: hasBit(features, FEATURE.fairPlaySap),
    timing: encrypted && hasBit(features, FEATURE.ptp) && versionAtLeast(sourceVersion, [354, 54, 6]) ? 'PTP' : 'NTP',
    recordBeforeMediaSetup: !encrypted || coreUtils,
    audioStreamConnections: hasBit(features, FEATURE.audioStreamConnections),
  }
}

/** The picture size, rate and bitrate within what the receiver's display takes. */
export function mirrorFormat(want: MirrorFormat, display: DisplayInfo | null): MirrorFormat {
  const limit = display ?? FALLBACK_DISPLAY
  const scale = Math.min(1, limit.width / Math.max(1, want.width), limit.height / Math.max(1, want.height))
  const even = (n: number): number => Math.max(2, Math.floor(n / 2) * 2)
  return {
    width: even(want.width * scale),
    height: even(want.height * scale),
    fps: Math.max(MIN_MIRROR_FPS, Math.min(want.fps, limit.fps || 30, 60)),
    maxVideoKbps: Math.max(500, Math.min(want.maxVideoKbps, MAX_KBPS)),
  }
}

export interface DisplayInfo {
  width: number
  height: number
  fps: number
}

/** First display of an /info dictionary (pixel size and maximum rate). */
export function displayOf(info: { [key: string]: PlistValue } | undefined): DisplayInfo | null {
  const displays = info?.displays
  const d = Array.isArray(displays) ? dictOf(displays[0]) : undefined
  if (!d) return null
  const pick = (...keys: string[]): number => {
    for (const k of keys) {
      const v = num(d[k])
      if (v !== undefined && v > 0) return v
    }
    return 0
  }
  const width = pick('widthPixels', 'width')
  const height = pick('heightPixels', 'height')
  if (!width || !height) return null
  return { width, height, fps: displayRate(pick('maxFPS'), pick('refreshRate')) }
}

/** Lowest display rate believed; anything below is a misread value, not a display. */
const MIN_DISPLAY_FPS = 10

/**
 * Frames per second of a receiver display. maxFPS is a rate. refreshRate is the time of one frame in
 * seconds on Apple TVs (0.0166… for 60 Hz), but read it as Hz too when it is clearly a rate.
 * Unknown or implausible values give 30: sending 1 frame per second freezes the picture.
 */
export function displayRate(maxFps: number, refreshRate: number): number {
  const rates = [maxFps, refreshRate > 0 && refreshRate < 1 ? 1 / refreshRate : refreshRate]
  const rate = rates.find(r => r >= MIN_DISPLAY_FPS)
  return rate === undefined ? 30 : Math.round(rate)
}

/** A 63-bit stream id (the receiver formats it as unsigned decimal). */
function streamId(): bigint {
  return randomBytes(8).readBigUInt64BE() & 0x7fffffffffffffffn
}

function bodyDict(res: WireResponse): { [key: string]: PlistValue } | undefined {
  if (!res.body.length) return undefined
  try {
    return dictOf(parsePlist(res.body))
  } catch {
    return undefined
  }
}

function streamOf(dict: { [key: string]: PlistValue } | undefined, type: number): { [key: string]: PlistValue } | undefined {
  const streams = dict?.streams
  if (!Array.isArray(streams)) return undefined
  for (const s of streams) {
    const d = dictOf(s)
    if (d && num(d.type) === type) return d
  }
  return undefined
}

function bigOf(v: PlistValue | undefined): bigint | null {
  if (typeof v === 'bigint') return v
  if (typeof v === 'number' && Number.isInteger(v)) return BigInt(v)
  return null
}

class SetupRefused extends FarscreenError {
  readonly status: number
  constructor(name: string, what: string, status: number) {
    super(status === 403 || status === 470 ? 'auth-failed' : status === 453 ? 'busy' : 'rejected',
      status === 403 || status === 470 ? `${name} no longer accepts this computer. Pair again.`
        : status === 453 ? `${name} is in use by another device.`
          : `${name} refused to ${what} (status ${status}).`)
    this.status = status
  }
}

/** The receiver gave no usable PTP clock: retry the whole session with NTP. */
export class PtpUnavailable extends FarscreenError {
  constructor(name: string, reason: string) {
    super('rejected', `${name} did not share its clock (${reason}).`)
  }
}

export class MirrorSession extends Emitter<MirrorSinkEvents> implements MirrorSink {
  format: MirrorFormat
  readonly policy: MirrorPolicy
  private readonly o: MirrorOptions
  private readonly clock: MirrorClock
  private readonly sessionUri: string
  private events: Wire | null = null
  private timing: UdpSocket | null = null
  private audioControl: UdpSocket | null = null
  private audioStream: MirrorAudio | null = null
  private data: Socket | null = null
  private cipher: PictureCipher | null = null
  private accepted = false
  private closing = false
  private ended = false
  private feedbackTimer: ReturnType<typeof setInterval> | null = null
  private heartbeatTimer: ReturnType<typeof setInterval> | null = null
  private feedbackFailures = 0
  /** Last decoder configuration from the encoder (SPS/PPS) and whether the receiver has it. */
  private config: { sps: Buffer; pps: Buffer; nalLengthSize: number } | null = null
  private configSent = false
  private waitKey = true
  private lastKeyRequest = 0
  private timelineWaiters: Array<() => void> = []
  private sent = 0
  private dropped = 0
  /** Delay figures since the last report: capture->encoded, encoded->sent (ms). */
  private timing0 = { n: 0, encode: 0, encodeMax: 0, deliver: 0, deliverMax: 0, at: 0, bytes: 0, late: 0 }
  /** Clock requests answered, and whether the first report went to the normal log. */
  private timingRequests = 0
  private reported = false
  private eventPort = 0
  /** supportedFormats.screenStream of the receiver's /info (sound formats it takes), when told. */
  private screenFormats: number | null = null
  private probed = false
  private sessionUuid = randomUUID().toUpperCase()

  private constructor(o: MirrorOptions, policy: MirrorPolicy) {
    super()
    this.o = o
    this.policy = policy
    this.clock = new MirrorClock(policy.timing)
    this.format = mirrorFormat(o.want, null)
    const host = o.host.includes(':') ? `[${o.host}]` : o.host
    this.sessionUri = `rtsp://${host}:${o.port}/${streamId()}`
  }

  /** Sets up mirroring. Rejects with FarscreenError (PtpUnavailable: try again with timing 'NTP'). */
  static async open(o: MirrorOptions): Promise<MirrorSession> {
    const base = mirrorPolicy(o.features, o.sourceVersion, o.secret !== null && o.control.encrypted)
    const policy = o.timing ? { ...base, timing: o.timing } : base
    const session = new MirrorSession(o, policy)
    try {
      await session.setup()
      return session
    } catch (err) {
      await session.shutdown(session.accepted)
      throw err
    }
  }

  private get timeout(): number {
    return this.o.requestTimeoutMs ?? 8000
  }

  private rtsp(method: string, uri: string, options: { body?: PlistValue | Buffer; contentType?: string; headers?: Record<string, string | number>; timeoutMs?: number } = {}): Promise<WireResponse> {
    const body = options.body === undefined ? undefined : Buffer.isBuffer(options.body) ? options.body : encodeBplist(options.body)
    const headers: Record<string, string | number> = { ...(options.headers ?? {}) }
    if (body) headers['Content-Type'] = options.contentType ?? BPLIST
    return this.o.control.request(method, uri, { protocol: 'RTSP/1.0', headers, body, timeoutMs: options.timeoutMs ?? this.timeout })
  }

  // ---- set-up -------------------------------------------------------------------------------

  private async setup(): Promise<void> {
    const { o, policy } = this
    const log = o.log
    o.control.rtspHeaders = { 'User-Agent': MIRROR_UA }

    // FairPlay SAP: the receiver unwraps our stream key from the ekey with the state of m3.
    let encKey: Buffer = randomBytes(16)
    let fairPlayRoot: { ekey: Buffer; eiv: Buffer } | null = null
    const eiv = randomBytes(16)
    if (policy.fairPlay) {
      const fp = new FairPlaySender()
      const post = (body: Uint8Array): Promise<WireResponse> =>
        this.rtsp('POST', '/fp-setup', { body: Buffer.from(body), contentType: 'application/octet-stream', headers: { 'X-Apple-ET': FAIRPLAY_ENCRYPTION_TYPE } })
      const r1 = await post(fp.message1())
      if (r1.status === 200) {
        try {
          const r2 = await post(fp.exchangeM3(r1.body))
          if (r2.status !== 200) throw new SetupRefused(o.name, 'start screen mirroring', r2.status)
          fp.confirmM4(r2.body)
        } catch (err) {
          if (err instanceof FarscreenError) throw err
          throw new FarscreenError('rejected', `${o.name} answered the screen mirroring handshake unexpectedly: ${errorMessage(err)}`)
        }
        const raw = randomBytes(16)
        fairPlayRoot = { ekey: Buffer.from(fp.wrapKey(raw)), eiv }
        // Our pair-verify does not ask for X-Apple-PD, so the receiver uses the key unmixed.
        encKey = raw
        log.debug('FairPlay handshake done')
      } else if (r1.status !== 404) {
        throw new SetupRefused(o.name, 'start screen mirroring', r1.status)
      } else log.info('no FairPlay: the stream key goes in the stream descriptor')
    }

    const timingPort = policy.timing === 'NTP' ? await this.startTiming() : 0
    this.audioControl = await bindUdp(o.control.localAddress, (msg, from) => this.audioStream?.onControl(msg, from))

    const root: { [key: string]: PlistValue } = {
      deviceID: o.sender.deviceId,
      macAddress: o.sender.deviceId,
      sessionUUID: this.sessionUuid,
      sourceVersion: MIRROR_SOURCE_VERSION,
      isScreenMirroringSession: true,
      timingProtocol: policy.timing,
      osBuildVersion: '13F69',
      model: 'Linux',
      name: o.sender.name,
    }
    if (policy.timing === 'NTP') root.timingPort = timingPort
    else {
      const peer = {
        ID: randomUUID().toUpperCase(), SupportsClockPortMatchingOverride: true, DeviceType: 0, Addresses: [o.control.localAddress],
      }
      root.timingPeerInfo = peer
      root.timingPeerList = [peer]
    }
    const withFairPlay = (dict: { [key: string]: PlistValue }): { [key: string]: PlistValue } =>
      fairPlayRoot && !policy.coreUtils ? { ...dict, ekey: fairPlayRoot.ekey, eiv: fairPlayRoot.eiv, et: 32 } : dict

    let recordPending = true
    let mediaFirst = false
    let display: DisplayInfo | null = null

    const control = await this.rtsp('SETUP', this.sessionUri, {
      body: withFairPlay({ ...root, updateSessionRequest: false, combinedGetInfoWithControlSetup: true }),
    })
    const controlAt = nowMs()
    if (control.status === 200) {
      this.accepted = true
      const res = bodyDict(control)
      display = displayOf(dictOf(res?.info))
      this.noteFormats(dictOf(res?.info))
      recordPending = res?.skipRecord !== true
      await this.afterSessionSetup(res, control, controlAt)
      if (!display) display = await this.fetchDisplay()
      if (policy.recordBeforeMediaSetup && recordPending) {
        const rec = await this.record()
        if (rec === 200) recordPending = false
        else if (rec !== 455) throw new SetupRefused(o.name, 'start screen mirroring', rec)
      }
    } else if (SETUP_ORDER_REJECTED.has(control.status)) {
      mediaFirst = true
      log.debug(`control-first SETUP refused (${control.status}): media-first order`)
    } else throw new SetupRefused(o.name, 'start screen mirroring', control.status)

    // Audio stream: required by the session layout, silent unless sound was asked for.
    const audioKey = policy.coreUtils ? randomBytes(32) : null
    const audioDescriptor = (streamConnections: boolean): { [key: string]: PlistValue } => {
      const s: { [key: string]: PlistValue } = {
        type: 96, streamConnectionID: streamId(), ct: AUDIO_CT_ALAC, spf: AUDIO_SPF, sr: AUDIO_SAMPLE_RATE,
        audioFormat: AUDIO_FORMAT_ALAC, audioMode: 'default', usingScreen: true, latencyMin: 0, latencyMax: AUDIO_LATENCY_SAMPLES,
      }
      const controlPort = this.audioControl!.address().port
      const key = audioKey
      if (streamConnections) {
        if (key) s.shk = key
        s.isMedia = false
        s.supportsDynamicStreamID = true
        s.streamConnections = {
          streamConnectionTypeRTP: { streamConnectionKeyUseStreamEncryptionKey: key !== null },
          streamConnectionTypeRTCP: { streamConnectionKeyPort: controlPort },
        }
      } else {
        s.controlPort = controlPort
        if (key) s.shk = key
      }
      const request = mediaFirst ? withFairPlay({ ...root, streams: [s] }) : { streams: [s] }
      return request
    }
    let layout = policy.audioStreamConnections
    let audio = await this.rtsp('SETUP', this.sessionUri, { body: audioDescriptor(layout) })
    if (SETUP_SHAPE_REJECTED.has(audio.status)) {
      layout = !layout
      audio = await this.rtsp('SETUP', this.sessionUri, { body: audioDescriptor(layout) })
    }
    const audioAt = nowMs()
    if (audio.status !== 200) {
      if (mediaFirst && policy.timing === 'PTP' && SETUP_SHAPE_REJECTED.has(audio.status)) throw new PtpUnavailable(o.name, `status ${audio.status}`)
      throw new SetupRefused(o.name, 'start screen mirroring', audio.status)
    }
    this.accepted = true
    const audioRes = bodyDict(audio)
    if (mediaFirst) {
      recordPending = audioRes?.skipRecord !== true
      await this.afterSessionSetup(audioRes, audio, audioAt)
      display = await this.fetchDisplay()
    } else {
      this.observeEvents(audioRes)
      this.probeTiming(audioRes)
    }
    if (o.audio && this.screenFormats !== null && this.screenFormats !== 0 && !(this.screenFormats & AUDIO_FORMAT_ALAC)) {
      log.info(`the receiver takes no ALAC sound (screen formats 0x${this.screenFormats.toString(16)}): mirroring without sound`)
    } else if (o.audio) {
      const security: AudioSecurity = audioKey ? { kind: 'chacha', key: audioKey }
        : fairPlayRoot ? { kind: 'aes', key: encKey, iv: eiv } : { kind: 'none' }
      await this.openAudio(streamOf(audioRes, 96), security)
    }
    this.format = mirrorFormat(o.want, display)
    log.info(`display ${display ? `${display.width}x${display.height}@${display.fps}` : 'unknown'}; sending ` +
      `${this.format.width}x${this.format.height}@${this.format.fps} (${policy.timing}, ${policy.coreUtils ? 'ChaCha20' : 'AES-CTR'})`)

    // Video stream.
    const videoId = streamId()
    const video: { [key: string]: PlistValue } = {
      type: 110,
      streamConnectionID: videoId,
      latencyMs: VIDEO_LEAD_MS,
      shiv: eiv,
      timestampInfo: ['SubSu', 'BePxT', 'AfPxT', 'BefEn', 'EmEnc'].map(name => ({ name })),
    }
    // On a plaintext control connection a FairPlay receiver gets the key from the ekey only.
    if (policy.encrypted || !fairPlayRoot) video.shk = encKey
    const host = o.host.includes(':') ? `[${o.host}]` : o.host
    const videoRes = await this.rtsp('SETUP', `rtsp://${host}:${o.port}/${videoId}`, { body: { streams: [video] } })
    if (videoRes.status !== 200) throw new SetupRefused(o.name, 'start screen mirroring', videoRes.status)
    const videoDict = bodyDict(videoRes)
    this.observeEvents(videoDict)
    this.probeTiming(videoDict)
    if (!this.events && this.eventPort) await this.openEvents(this.eventPort)
    const dataPort = num(streamOf(videoDict, 110)?.dataPort)
    if (!dataPort || dataPort < 1 || dataPort > 65535) throw new FarscreenError('rejected', `${o.name} did not open a screen mirroring port.`)
    this.data = await connectTcp(o.host, dataPort, o.name, this.timeout)

    if (recordPending) {
      const rec = await this.record()
      if (rec !== 200) throw new SetupRefused(o.name, 'start screen mirroring', rec)
    }

    this.cipher = policy.coreUtils && o.secret
      ? new ChachaPictures(videoChachaKey(o.secret, videoId))
      : (() => {
          const k = videoAesKeys(encKey, videoId)
          return new AesCtrPictures(k.key, k.iv)
        })()
    this.watchData(this.data)
    void this.sendFeedback()
    this.feedbackTimer = setInterval(() => void this.sendFeedback(), FEEDBACK_MS)
    this.feedbackTimer.unref?.()
  }

  private async openAudio(stream: { [key: string]: PlistValue } | undefined, security: AudioSecurity): Promise<void> {
    let dataPort = num(stream?.dataPort) ?? 0
    let controlPort = num(stream?.controlPort) ?? 0
    const connections = dictOf(stream?.streamConnections)
    dataPort = num(dictOf(connections?.streamConnectionTypeRTP)?.streamConnectionKeyPort) || dataPort
    controlPort = num(dictOf(connections?.streamConnectionTypeRTCP)?.streamConnectionKeyPort) || controlPort
    const valid = (p: number): boolean => p > 0 && p < 65536
    if (!valid(dataPort) || !valid(controlPort)) {
      this.o.log.info('the receiver opened no sound ports: mirroring without sound')
      return
    }
    const data = await bindUdp(this.o.control.localAddress, () => undefined)
    this.audioStream = new MirrorAudio({
      host: this.o.host, dataPort, controlPort, control: this.audioControl!, data, security,
      latencySamples: AUDIO_LATENCY_SAMPLES, clock: this.clock, log: this.o.log,
    })
    this.o.log.debug(`sound: ALAC 44.1 kHz to ports ${dataPort}/${controlPort} (${security.kind})`)
  }

  /** Session-creating SETUP answer: timing, event channel, PTP clock. */
  private async afterSessionSetup(res: { [key: string]: PlistValue } | undefined, raw: WireResponse, receivedAt: number): Promise<void> {
    this.probeTiming(res)
    this.observeEvents(res)
    if (this.eventPort) await this.openEvents(this.eventPort)
    if (this.policy.timing !== 'PTP') return
    const clockId = bigOf(dictOf(res?.timingPeerInfo)?.ClockID)
    this.clock.configure(clockId, raw.headers, receivedAt)
    if (this.clock.ready) return
    if (res?.asyncPTPClockConfig === true && this.events) {
      await new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => reject(new PtpUnavailable(this.o.name, 'no clock announced')), ASYNC_CLOCK_WAIT_MS)
        timer.unref?.()
        this.timelineWaiters.push(() => {
          clearTimeout(timer)
          resolve()
        })
      })
      // The event carries no time: anchor with a /feedback answer.
      const fb = await this.rtsp('POST', '/feedback')
      this.clock.reanchor(fb.headers, nowMs(), true)
      if (this.clock.ready) return
    }
    throw new PtpUnavailable(this.o.name, clockId === null ? 'no ClockID' : 'no timing headers')
  }

  private observeEvents(res: { [key: string]: PlistValue } | undefined): void {
    const port = num(res?.eventPort)
    if (port && port > 0 && port < 65536 && !this.events) this.eventPort = port
  }

  private probeTiming(res: { [key: string]: PlistValue } | undefined): void {
    const port = num(res?.timingPort)
    const socket = this.timing
    if (!socket || !port || port < 1 || port > 65535 || this.probed) return
    this.probed = true
    // Receivers that announce their own timing port expect us to start the exchange.
    for (let i = 0; i < 3; i++) {
      const t = setTimeout(() => {
        if (this.timing !== socket) return
        const request = Buffer.alloc(32)
        request[0] = 0x80
        request[1] = 0xd2
        request.writeUInt16BE(i + 1, 2)
        writeNtp(request, 24, nowMs())
        socket.send(request, port, this.o.host)
      }, i * 100)
      t.unref?.()
    }
  }

  private startTiming(): Promise<number> {
    return bindUdp(this.o.control.localAddress, (msg, from, socket) => {
      // 0xd2 requests only: answering a 0xd3 reply would start an endless ping-pong.
      if (msg.length < 32 || msg[1] !== 0xd2) return
      const reply = timingReply(msg, nowMs())
      if (reply && !this.ended) {
        this.timingRequests++
        socket.send(reply, from.port, from.address)
      }
    }).then(socket => {
      this.timing = socket
      return socket.address().port
    })
  }

  private async openEvents(port: number): Promise<void> {
    const o = this.o
    let wire: Wire | null = null
    for (let i = 0; !wire; i++) {
      try {
        wire = await Wire.connect(o.host, port, o.name, 3000)
      } catch (err) {
        if (i >= 4 || this.ended) throw err
        await new Promise(r => setTimeout(r, 300))
      }
    }
    if (this.ended) {
      wire.close()
      throw new FarscreenError('cancelled', 'Cancelled.')
    }
    if (this.policy.encrypted && o.secret) {
      const keys = eventKeys(o.secret)
      wire.enableEncryption(keys.out, keys.in)
    }
    wire.onRequest = request => {
      this.onEvent(request.method, request.uri, request.body)
      return { status: 200 }
    }
    wire.onClose(reason => {
      if (!this.ended) o.log.debug(`event channel closed: ${reason}`)
    })
    this.events = wire
  }

  private onEvent(method: string, uri: string, body: Buffer): void {
    if (method !== 'POST' || !uri.startsWith('/command') || !body.length) return
    let command: { [key: string]: PlistValue } | undefined
    try {
      command = dictOf(decodeBplist(body))
    } catch {
      return
    }
    if (command?.type !== 'updateTimingPeerInfo') return
    const id = bigOf(dictOf(command.value)?.ClockID)
    if (id === null) return
    this.clock.setTimeline(id)
    for (const w of this.timelineWaiters.splice(0)) w()
  }

  private async fetchDisplay(): Promise<DisplayInfo | null> {
    try {
      const res = await this.rtsp('GET', '/info')
      if (res.status !== 200) return null
      const info = bodyDict(res)
      this.noteFormats(info)
      return displayOf(info)
    } catch (err) {
      if (this.o.control.closed) throw err
      return null
    }
  }

  private noteFormats(info: { [key: string]: PlistValue } | undefined): void {
    const mask = num(dictOf(info?.supportedFormats)?.screenStream)
    if (mask !== undefined) this.screenFormats = mask
  }

  private async record(): Promise<number> {
    const res = await this.rtsp('RECORD', this.sessionUri, { headers: { Session: this.sessionUuid, Range: 'npt=0-', 'RTP-Info': 'seq=0;rtptime=0' } })
    return res.status
  }

  // ---- running ------------------------------------------------------------------------------

  private watchData(socket: Socket): void {
    socket.on('data', () => undefined)
    socket.on('error', err => this.lost(false, `screen mirroring connection failed: ${err.message}`))
    socket.on('end', () => this.lost(true, `${this.o.name} stopped screen mirroring.`))
    socket.on('close', () => this.lost(false, `the screen mirroring connection to ${this.o.name} closed.`))
  }

  private async sendFeedback(): Promise<void> {
    if (this.ended) return
    try {
      const res = await this.rtsp('POST', '/feedback')
      if (res.status !== 200) throw new Error(`status ${res.status}`)
      this.clock.reanchor(res.headers, nowMs())
      this.feedbackFailures = 0
    } catch (err) {
      if (this.ended) return
      this.o.log.debug(`feedback failed: ${errorMessage(err)}`)
      if (++this.feedbackFailures >= MAX_FEEDBACK_FAILURES) this.lost(false, `${this.o.name} stopped answering.`)
    }
  }

  private requestKeyFrame(): void {
    const now = Date.now()
    if (now - this.lastKeyRequest < KEY_FRAME_REQUEST_MS) return
    this.lastKeyRequest = now
    this.emit('keyFrame')
  }

  write(meta: EncodedChunkMeta, data: Buffer): void {
    const socket = this.data
    const cipher = this.cipher
    if (this.ended || !socket || !cipher || socket.destroyed) return
    if (meta.kind === 'config') {
      const parsed = parseAvcc(data)
      if (!parsed) {
        this.o.log.warn('the encoder produced an unusable decoder configuration')
        return
      }
      const next = { sps: parsed.sps[0]!, pps: parsed.pps[0]!, nalLengthSize: parsed.nalLengthSize }
      const prev = this.config
      if (!prev || !prev.sps.equals(next.sps) || !prev.pps.equals(next.pps)) this.configSent = false
      this.config = next
      return
    }
    if (this.waitKey && !meta.key) {
      this.dropped++
      this.requestKeyFrame()
      return
    }
    const config = this.config
    if (!config) {
      this.requestKeyFrame()
      return
    }
    if (socket.writableLength > MAX_QUEUED_BYTES) {
      // The network is behind: drop until the next key frame rather than queue up delay.
      this.dropped++
      this.waitKey = true
      this.requestKeyFrame()
      return
    }
    if (!meta.key && !this.configSent) {
      this.waitKey = true
      this.requestKeyFrame()
      return
    }
    const payload = toFourByteLengths(data, config.nalLengthSize)
    if (!payload) {
      this.o.log.warn('dropped a malformed picture')
      return
    }
    const now = nowMs()
    const captured = Math.abs(now - meta.captureMs) < 5000 ? meta.captureMs : now
    let at: { timestamp: bigint; timeline: bigint }
    try {
      at = this.clock.at(captured, VIDEO_LEAD_MS)
    } catch {
      return
    }
    const width = meta.width || this.format.width
    const height = meta.height || this.format.height
    if (meta.key && !this.configSent) {
      const codec = codecPayload(config.sps, config.pps)
      socket.write(Buffer.concat([codecHeader(codec.length, at.timestamp, width, height), codec]))
      this.configSent = true
    }
    const header = videoHeader(payload.length + cipher.overhead, meta.key, at.timestamp, at.timeline)
    const body = cipher.encrypt(payload, header)
    socket.write(Buffer.concat([header, body]))
    this.waitKey = false
    this.account(meta, now, body.length)
    if (this.sent++ === 0) {
      // Receivers start the sound with the picture.
      this.audioStream?.start()
      this.heartbeatTimer = setInterval(() => {
        if (this.data && !this.data.destroyed) this.data.write(heartbeatHeader())
      }, HEARTBEAT_MS)
      this.heartbeatTimer.unref?.()
    }
  }

  /** Debug report every 10 s: where the time goes and what is sent. */
  private account(meta: EncodedChunkMeta, now: number, bytes: number): void {
    const t = this.timing0
    const encode = meta.encodedMs - meta.captureMs
    const deliver = now - meta.encodedMs
    t.n++
    t.bytes += bytes
    t.encode += encode
    t.deliver += deliver
    t.encodeMax = Math.max(t.encodeMax, encode)
    t.deliverMax = Math.max(t.deliverMax, deliver)
    // Due on screen VIDEO_LEAD_MS after capture: later than that, a receiver may skip it.
    if (now - meta.captureMs > VIDEO_LEAD_MS) t.late++
    if (!t.at) t.at = now
    if (now - t.at < 10_000) return
    const secs = (now - t.at) / 1000
    const line = `mirroring: ${(t.n / secs).toFixed(1)} fps, ${((t.bytes * 8) / secs / 1000).toFixed(0)} kbit/s, ` +
      `capture->encoded ${(t.encode / t.n).toFixed(1)} ms (max ${t.encodeMax.toFixed(0)}), ` +
      `encoded->sent ${(t.deliver / t.n).toFixed(1)} ms (max ${t.deliverMax.toFixed(0)}), late ${t.late}, dropped ${this.dropped}, ` +
      `queued ${this.data?.writableLength ?? 0} B, clock requests ${this.timingRequests}, sound ${this.audioStream ? 'on' : 'off'}`
    // The first report goes to the normal log, so a report from a classroom shows how the stream started.
    if (this.reported) this.o.log.debug(line)
    else this.o.log.info(line)
    this.reported = true
    // Only NTP receivers ask us for the time; without it they cannot place later pictures.
    if (this.timing && this.timingRequests === 0) this.o.log.warn('the receiver has not asked this PC for the time, so it may hold the first picture')
    this.timing0 = { n: 0, encode: 0, encodeMax: 0, deliver: 0, deliverMax: 0, at: now, bytes: 0, late: 0 }
  }

  get stats(): { sent: number; dropped: number; audioPackets: number; audioResent: number } {
    return { sent: this.sent, dropped: this.dropped, audioPackets: this.audioStream?.sent ?? 0, audioResent: this.audioStream?.resent ?? 0 }
  }

  get audio(): boolean {
    return this.audioStream !== null
  }

  writeAudio(block: Buffer, meta: PcmBlockMeta): void {
    if (!this.ended) this.audioStream?.write(block, meta)
  }

  flushAudio(): void {
    this.audioStream?.flush()
  }

  // ---- teardown -----------------------------------------------------------------------------

  private lost(byReceiver: boolean, reason: string): void {
    if (this.ended || this.closing) return
    this.o.log.info(`screen mirroring ended: ${reason}`)
    void this.shutdown(false)
    this.o.onLost(byReceiver, reason)
  }

  /** Ends mirroring on the receiver. Never rejects. Idempotent. */
  async close(): Promise<void> {
    if (this.closing || this.ended) return
    this.closing = true
    await this.shutdown(this.accepted)
  }

  private async shutdown(teardown: boolean): Promise<void> {
    if (this.ended) return
    this.ended = true
    if (this.feedbackTimer) clearInterval(this.feedbackTimer)
    if (this.heartbeatTimer) clearInterval(this.heartbeatTimer)
    this.feedbackTimer = null
    this.heartbeatTimer = null
    for (const w of this.timelineWaiters.splice(0)) w()
    this.audioStream?.close()
    const data = this.data
    this.data = null
    data?.removeAllListeners('end')
    data?.removeAllListeners('close')
    if (teardown && !this.o.control.closed) {
      await this.rtsp('TEARDOWN', this.sessionUri, { timeoutMs: 2000 }).catch(() => undefined)
    }
    data?.destroy()
    this.events?.close()
    this.events = null
    for (const s of [this.timing, this.audioControl]) {
      try {
        s?.close()
      } catch {
        // already closed
      }
    }
    this.timing = null
    this.audioControl = null
  }
}

function bindUdp(address: string, onMessage: (msg: Buffer, from: { address: string; port: number }, socket: UdpSocket) => void): Promise<UdpSocket> {
  return new Promise((resolve, reject) => {
    const socket = createSocket(address.includes(':') ? 'udp6' : 'udp4')
    socket.once('error', () => reject(new FarscreenError('internal', 'A network port for AirPlay could not be opened.')))
    socket.on('message', (msg, from) => onMessage(msg, from, socket))
    socket.bind(0, address, () => {
      socket.removeAllListeners('error')
      socket.on('error', () => undefined)
      socket.unref()
      resolve(socket)
    })
  })
}

function connectTcp(host: string, port: number, name: string, timeoutMs: number): Promise<Socket> {
  return new Promise((resolve, reject) => {
    const socket = new Socket()
    const timer = setTimeout(() => {
      socket.destroy()
      reject(new FarscreenError('unreachable', `${name} did not accept the screen mirroring connection.`))
    }, timeoutMs)
    socket.once('error', err => {
      clearTimeout(timer)
      reject(new FarscreenError('unreachable', `${name} did not accept the screen mirroring connection.`, { cause: err }))
    })
    socket.connect({ host, port }, () => {
      clearTimeout(timer)
      socket.removeAllListeners('error')
      socket.setNoDelay(true)
      resolve(socket)
    })
  })
}

/** NTP time (seconds since 1900 . fraction), big endian. */
function writeNtp(buf: Buffer, offset: number, ms: number): void {
  const sec = Math.floor(ms / 1000)
  buf.writeUInt32BE((sec + NTP_OFFSET) >>> 0, offset)
  buf.writeUInt32BE(Math.floor(((ms - sec * 1000) / 1000) * 2 ** 32) >>> 0, offset + 4)
}
