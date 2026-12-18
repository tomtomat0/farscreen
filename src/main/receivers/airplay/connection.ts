/**
 * An open AirPlay receiver: URL playback (legacy HTTP flow or AirPlay 2 session with /play or
 * play-queue commands), photos, real-time screen mirroring (mirror/session.ts), and live audio
 * through the RAOP client.
 *
 * The control connection is opened and authenticated by connect() (so that a missing or wrong
 * password/PIN surfaces there). AirPlay 2 media sessions are built per load() and torn down by
 * stop(); the next load() opens a fresh, verified control connection.
 */
import { randomUUID } from 'node:crypto'
import { get as httpGet } from 'node:http'
import { Emitter } from '../../core/emitter.ts'
import { FarscreenError, errorCode, errorMessage } from '../../../shared/model.ts'
import type { PlaybackState, PlaybackStatus, Receiver } from '../../../shared/model.ts'
import type {
  ConnectionEvents, LoadRequest, Logger, MirrorFormat, MirrorSink, PcmSink, ReceiverConnection, StoredCredential,
} from '../../core/types.ts'
import type { RaopClient, RaopSession } from '../../core/wiring.ts'
import { AP2_UA, Ap2Session } from './ap2.ts'
import type { Ap2Command, SenderInfo } from './ap2.ts'
import {
  PairingRefused, encryptControl, hapPairVerify, hapSetupFinish, hapSetupStart, legacyPairVerify, transientPair,
} from './pairing.ts'
import type { HapCredential, LegacyCredential } from './pairing.ts'
import { MirrorSession, PtpUnavailable } from './mirror/session.ts'
import { dictOf, encodeBplist, num, parsePlist, real } from './plist.ts'
import type { PlistValue } from './plist.ts'
import { hasBit } from './profile.ts'
import type { Profile } from './profile.ts'
import { Wire } from './wire.ts'
import type { WireResponse } from './wire.ts'

const LEGACY_UA = 'MediaControl/1.0'
const BPLIST = 'application/x-apple-binary-plist'
const MAX_IMAGE_BYTES = 25 * 1024 * 1024
/** Encrypted channels run ChaCha20-Poly1305 in TypeScript inside Electron: keep big bodies off it. */
const MAX_ENCRYPTED_IMAGE_BYTES = 4 * 1024 * 1024
/** Credentials of "code every time" receivers are accepted this long after pairing. */
const FRESH_PAIRING_MS = 2 * 60_000

export interface ConnectionTimings {
  pollMs: number
  /** Polls without any sign of playback before giving up on a load. */
  startPolls: number
  connectMs: number
  requestMs: number
  retryMs: number
  /** Whole load() (connect, session set-up, play request), below the session's own request guard. */
  loadMs: number
}

export const DEFAULT_TIMINGS: ConnectionTimings = { pollMs: 1000, startPolls: 20, connectMs: 5000, requestMs: 8000, retryMs: 1000, loadMs: 12_000 }

export interface ConnectionContext {
  receiver: Receiver
  profile: Profile
  credential: StoredCredential | null
  sender: SenderInfo
  raop: RaopClient
  log: Logger
  timings?: Partial<ConnectionTimings>
  /** Screen mirroring could not be set up (or died at once): the driver offers HLS for a while. */
  onMirrorFailed?: () => void
}

/** Screen mirroring is worth trying: the receiver advertises it (feature bit 7; some do nothing else). */
export function canMirror(p: Profile): boolean {
  return p.hasAirplay && hasBit(p.features, 7) && p.auth !== 'unsupported' && !p.excluded
}

/** A mirroring session that ends this soon after starting counts as a failed attempt. */
const MIRROR_EARLY_LOSS_MS = 10_000

/** Reads an AirPlay pairing from a stored credential. */
export function pairingOf(credential: StoredCredential | null):
  | ({ kind: 'legacy'; issued: number } & LegacyCredential)
  | ({ kind: 'hap'; issued: number } & HapCredential)
  | null {
  const p = credential?.pairing
  if (!p) return null
  const issued = Number(p.issued) || 0
  if (p.kind === 'legacy' && p.clientId && p.seed) return { kind: 'legacy', issued, clientId: p.clientId, seed: p.seed }
  if (p.kind === 'hap' && p.ltsk && p.pairingId && p.accessoryId && p.accessoryLtpk) {
    return { kind: 'hap', issued, ltsk: p.ltsk, pairingId: p.pairingId, accessoryId: p.accessoryId, accessoryLtpk: p.accessoryLtpk }
  }
  return null
}

function isHls(r: LoadRequest): boolean {
  if (/mpegurl/i.test(r.mime)) return true
  try {
    return /\.m3u8?$/i.test(new URL(r.url).pathname)
  } catch {
    return false
  }
}

type Mode = 'legacy' | 'ap2-play' | 'ap2-queue'

interface Playback {
  generation: number
  request: LoadRequest
  mode: Mode
  hasPlayed: boolean
  startPolls: number
  emptyPolls: number
  failures: number
  pendingSeek: number
  position: number
  duration: number | null
  state: PlaybackState
  at: number
}

export class AirplayConnection extends Emitter<ConnectionEvents> implements ReceiverConnection {
  readonly receiverId: string
  private readonly ctx: ConnectionContext
  private readonly t: ConnectionTimings
  private readonly name: string
  private wire: Wire | null = null
  private wireOff: (() => void) | null = null
  private secret: Buffer | null = null
  /** The control connection was used for a media session: AirPlay 2 needs a fresh one next time. */
  private wireUsed = false
  private reverse: Wire | null = null
  private ap2: Ap2Session | null = null
  private playback: Playback | null = null
  private timer: ReturnType<typeof setTimeout> | null = null
  private generation = 0
  /** Generation of the newest load() call (stop() and the load deadline move `generation` past it). */
  private lastLoad = 0
  private sessionId = randomUUID()
  private pcm: RaopSession | null = null
  private mirror: MirrorSession | null = null
  private volume: number | null = null
  private closed = false

  constructor(ctx: ConnectionContext) {
    super()
    this.ctx = ctx
    this.receiverId = ctx.receiver.id
    this.name = ctx.receiver.name
    this.t = { ...DEFAULT_TIMINGS, ...ctx.timings }
  }

  private get profile(): Profile {
    return this.ctx.profile
  }

  private get log(): Logger {
    return this.ctx.log
  }

  // ---- connecting and authentication --------------------------------------------------------

  /** Opens and authenticates the control connection (audio-only devices: checks the RAOP side). */
  async open(): Promise<void> {
    if (!this.profile.hasAirplay) {
      const raop = this.profile.raop
      if (!raop) throw new FarscreenError('unsupported', `${this.name} offers nothing Farscreen can send.`)
      const can = this.ctx.raop.canStream(raop.txt)
      if (!can.ok) {
        if (can.needs === 'password' && this.ctx.credential?.password === undefined) {
          throw new FarscreenError('auth-required', `${this.name} asks for a password.`)
        }
        if (can.needs !== 'password') throw new FarscreenError('unsupported', can.reason)
      }
      return
    }
    await this.ensureWire(true)
  }

  /**
   * The authenticated control connection, opened again when needed. Outside of connect(), a
   * refused authentication ends the whole connection ('closed'), so that the session reconnects
   * through connect() and can ask the user.
   */
  private async ensureWire(fromConnect = false): Promise<Wire> {
    if (this.wire && !this.wire.closed && !this.wireUsed) return this.wire
    this.dropWire()
    let opened: { wire: Wire; secret: Buffer | null }
    try {
      opened = await this.authenticate()
    } catch (err) {
      const code = errorCode(err)
      if (fromConnect || (code !== 'auth-required' && code !== 'auth-failed')) throw err
      this.lose(false, errorMessage(err))
      throw new FarscreenError('closed', `${this.name} asks to be paired again.`, { cause: err })
    }
    const { wire, secret } = opened
    if (this.closed) {
      wire.close()
      throw new FarscreenError('closed', 'The connection is closed.')
    }
    this.wire = wire
    this.secret = secret
    this.wireUsed = false
    this.wireOff = wire.onClose(reason => {
      if (this.wire !== wire) return
      this.wire = null
      this.wireOff = null
      this.log.debug(`control connection closed: ${reason}`)
      // Idle connections may be dropped by the receiver; only a loaded item makes this a loss.
      // Not a receiver teardown: that would be an explicit stop (event, TEARDOWN, data channel end).
      if (this.playback || this.mirror) this.lose(false, `The connection to ${this.name} was lost.`)
    })
    return wire
  }

  private dropWire(): void {
    this.wireOff?.()
    this.wireOff = null
    this.wire?.close()
    this.wire = null
    this.secret = null
  }

  private connectWire(): Promise<Wire> {
    const { host, port } = this.ctx.receiver
    return Wire.connect(host, port, this.name, this.t.connectMs)
  }

  private async authenticate(): Promise<{ wire: Wire; secret: Buffer | null }> {
    const p = this.profile
    const credential = this.ctx.credential
    const pairing = pairingOf(credential)
    let wire = await this.connectWire()
    try {
      wire.password = credential?.password
      switch (p.auth) {
        case 'unsupported':
          throw new FarscreenError('unsupported', p.excluded ?? `${this.name} cannot be used by Farscreen.`)
        case 'none':
        case 'digest':
        case 'legacy-pin': {
          if (p.auth === 'digest' && credential?.password === undefined) throw new FarscreenError('auth-required', `${this.name} asks for a password.`)
          if (p.auth === 'legacy-pin') {
            if (pairing?.kind !== 'legacy') throw new FarscreenError('auth-required', `${this.name} asks for the code shown on its screen.`)
            await legacyPairVerify(wire, pairing)
          }
          await this.probeLegacy(wire)
          return { wire, secret: null }
        }
        case 'hap-password': {
          if (credential?.password === undefined) throw new FarscreenError('auth-required', `${this.name} asks for a password.`)
          // The password stands in for an on-screen code; the pairing is redone for every session.
          const start = await hapSetupStart(wire, false)
          const hap = await hapSetupFinish(wire, start, credential.password, this.ctx.sender.name)
          wire.close()
          wire = await this.connectWire()
          const secret = await hapPairVerify(wire, hap)
          encryptControl(wire, secret)
          return { wire, secret }
        }
        case 'hap-pin': {
          const fresh = pairing && Date.now() - pairing.issued < FRESH_PAIRING_MS
          if (pairing?.kind === 'hap' && (!p.pinEveryTime || fresh)) {
            const secret = await hapPairVerify(wire, pairing)
            encryptControl(wire, secret)
            return { wire, secret }
          }
          if (p.transientFirst) {
            try {
              const secret = await transientPair(wire)
              encryptControl(wire, secret)
              return { wire, secret }
            } catch (err) {
              if (!(err instanceof PairingRefused)) throw err
              this.log.info(`${this.name} refused transient pairing (status ${err.status})`)
            }
          }
          throw new FarscreenError('auth-required', `${this.name} asks for the code shown on its screen.`)
        }
      }
    } catch (err) {
      wire.close()
      throw err
    }
  }

  /** Cheap request that triggers Digest authentication on password-protected receivers. */
  private async probeLegacy(wire: Wire): Promise<void> {
    const res = await wire.request('GET', '/server-info', { headers: this.legacyHeaders(), timeoutMs: this.t.requestMs })
    if (res.status === 403) {
      throw new FarscreenError(this.profile.auth === 'legacy-pin' ? 'auth-failed' : 'unsupported',
        this.profile.auth === 'legacy-pin'
          ? `${this.name} no longer accepts this computer. Pair again.`
          : `${this.name} asks for device verification that it did not announce. Turn off "Require device verification" on it.`)
    }
  }

  private legacyHeaders(extra: Record<string, string> = {}): Record<string, string> {
    return {
      'User-Agent': LEGACY_UA,
      'X-Apple-Session-ID': this.sessionId,
      'X-Apple-Device-ID': '0x' + this.ctx.sender.deviceId.replace(/:/g, '').toLowerCase(),
      ...extra,
    }
  }

  // ---- loading ------------------------------------------------------------------------------

  async load(request: LoadRequest): Promise<void> {
    if (this.closed) throw new FarscreenError('closed', 'The connection is closed.')
    if (!this.profile.hasAirplay) {
      throw new FarscreenError('unsupported', `${this.name} plays sound sent live from this computer, not files.`)
    }
    const generation = this.beginLoad()
    this.lastLoad = generation
    const work = request.kind === 'image'
      ? this.showPhoto(request, generation)
      : (() => {
          this.status('loading', request.startSec ?? 0, request.durationSec ?? null)
          return this.profile.isAirPlay2 ? this.loadAp2(request, generation) : this.loadLegacy(request, generation)
        })()
    let timer: ReturnType<typeof setTimeout> | null = null
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        // Abandon the attempt for good: nothing of it may start playing later.
        if (generation === this.generation && !this.closed) this.beginLoad()
        reject(new FarscreenError('unreachable', `${this.name} did not start playing in time.`))
      }, this.t.loadMs)
      timer.unref?.()
    })
    work.catch(() => undefined)
    try {
      await Promise.race([work, deadline])
    } finally {
      if (timer) clearTimeout(timer)
    }
  }

  /** Cancels whatever was loaded before (an item or screen mirroring). */
  private beginLoad(): number {
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    this.playback = null
    this.closeReverse()
    void this.endMirror()
    if (this.ap2) {
      this.ap2.close()
      this.ap2 = null
      // Closing the control connection is what makes AirPlay 2 receivers stop.
      this.dropWire()
    }
    return ++this.generation
  }

  private current(generation: number): void {
    if (generation !== this.generation || this.closed) throw new FarscreenError('cancelled', 'Replaced by a newer request.')
  }

  private startPlayback(generation: number, request: LoadRequest, mode: Mode): Playback {
    const start = request.seekable ? Math.max(0, request.startSec ?? 0) : 0
    const pb: Playback = {
      generation, request, mode, hasPlayed: false, startPolls: 0, emptyPolls: 0, failures: 0,
      pendingSeek: start > 0.5 ? start : 0, position: start, duration: request.durationSec ?? null, state: 'loading', at: Date.now(),
    }
    this.playback = pb
    return pb
  }

  private async loadLegacy(request: LoadRequest, generation: number): Promise<void> {
    const wire = await this.ensureWire()
    this.current(generation)
    this.sessionId = randomUUID()
    await this.openReverse(generation)
    this.current(generation)
    const body = encodeBplist({ 'Content-Location': request.url, 'Start-Position': real(0), 'X-Apple-Session-ID': this.sessionId })
    let res = await this.retry500(generation, () =>
      wire.request('POST', '/play', { headers: this.legacyHeaders({ 'Content-Type': BPLIST }), body, timeoutMs: this.t.requestMs }))
    if (res.status >= 400 && res.status < 500 && ![401, 403, 404].includes(res.status)) {
      // Some receivers only understand the text form.
      const text = Buffer.from(`Content-Location: ${request.url}\nStart-Position: 0.000000\n`, 'utf8')
      res = await wire.request('POST', '/play', { headers: this.legacyHeaders({ 'Content-Type': 'text/parameters' }), body: text, timeoutMs: this.t.requestMs })
    }
    if (res.status === 200 && generation !== this.generation && this.lastLoad === generation && !this.closed && !wire.closed) {
      // Stopped (or timed out) while /play was in flight, and nothing newer was sent: the receiver
      // accepted it anyway and would play on with nobody tracking it.
      void wire.request('POST', '/stop', { headers: this.legacyHeaders(), timeoutMs: this.t.requestMs }).catch(() => undefined)
    }
    this.current(generation)
    this.checkPlay(res)
    this.startPlayback(generation, request, 'legacy')
    this.schedulePoll(generation)
  }

  private async retry500(generation: number, send: () => Promise<WireResponse>): Promise<WireResponse> {
    for (let attempt = 1; ; attempt++) {
      const res = await send()
      if (res.status !== 500 || attempt >= 3) return res
      await new Promise(r => setTimeout(r, this.t.retryMs))
      this.current(generation)
    }
  }

  private checkPlay(res: WireResponse): void {
    if (res.status === 200) return
    if (res.status === 403 || res.status === 470) throw new FarscreenError('auth-failed', `${this.name} no longer accepts this computer. Pair again.`)
    if (res.status === 453) throw new FarscreenError('busy', `${this.name} is in use by another device.`)
    throw new FarscreenError('rejected', `${this.name} refused to play this (status ${res.status}).`)
  }

  private async openReverse(generation: number): Promise<void> {
    this.closeReverse()
    try {
      const wire = await this.connectWire()
      if (generation !== this.generation || this.closed) {
        wire.close()
        return
      }
      wire.password = this.ctx.credential?.password
      const pairing = pairingOf(this.ctx.credential)
      if (pairing?.kind === 'legacy') await legacyPairVerify(wire, pairing)
      const res = await wire.request('POST', '/reverse', {
        headers: this.legacyHeaders({ Upgrade: 'PTTH/1.0', Connection: 'Upgrade', 'X-Apple-Purpose': 'event' }),
        timeoutMs: this.t.requestMs,
      })
      if (res.status !== 101 || generation !== this.generation || this.closed) {
        wire.close()
        return
      }
      wire.onRequest = req => {
        if (req.method === 'POST' && req.uri.startsWith('/event')) this.onLegacyEvent(req.body, generation)
        return { status: 200 }
      }
      this.reverse = wire
    } catch (err) {
      // Events are a convenience; polling is authoritative.
      this.log.debug(`no event channel: ${errorMessage(err)}`)
    }
  }

  private closeReverse(): void {
    this.reverse?.close()
    this.reverse = null
  }

  private onLegacyEvent(body: Buffer, generation: number): void {
    let event: { [key: string]: PlistValue } | undefined
    try {
      event = dictOf(parsePlist(body))
    } catch {
      return
    }
    const pb = this.playback
    if (!event || !pb || pb.generation !== generation) return
    if (event.category === 'video' && event.state === 'stopped' && pb.hasPlayed) this.finish(pb)
  }

  private async loadAp2(request: LoadRequest, generation: number): Promise<void> {
    const wire = await this.ensureWire()
    const secret = this.secret
    this.current(generation)
    if (!secret) throw new FarscreenError('internal', 'The connection is not encrypted.')
    this.wireUsed = true
    const session = new Ap2Session({
      control: wire, secret, host: this.ctx.receiver.host, log: this.log, sender: this.ctx.sender,
      receiverDeviceId: deviceIdText(this.ctx.receiver.meta),
      requestTimeoutMs: this.t.requestMs,
      onCommand: c => this.onAp2Command(c, generation),
      onLost: reason => {
        if (generation !== this.generation || this.closed) return
        this.log.info(`AirPlay session lost: ${reason}`)
        if (this.playback) {
          this.lose(false, `The connection to ${this.name} was lost.`)
          return
        }
        // Still loading: requests in flight fail with 'closed' once the connection is gone.
        if (this.ap2 === session) this.ap2 = null
        session.close()
        this.dropWire()
      },
    })
    this.ap2 = session
    try {
      await session.start()
      this.current(generation)
      let useQueue = !this.profile.videoV1
      if (!useQueue) {
        const res = await this.retry500(generation, () => this.postPlay(wire, request))
        this.current(generation)
        if (res.status === 404 && this.profile.videoV2) useQueue = true
        else this.checkPlay(res)
      }
      if (useQueue) {
        await this.queueItem(session, request)
        this.current(generation)
        this.startPlayback(generation, request, 'ap2-queue').pendingSeek = 0
        this.scheduleQueueTick(generation)
        return
      }
      const prop = (name: string, value: PlistValue): Promise<unknown> =>
        session.rtsp('PUT', `/setProperty?${name}`, { value }).catch(() => undefined)
      await prop('isInterestedInDateRange', true)
      await prop('actionAtItemEnd', 0)
      const rate = await session.rtsp('POST', '/rate?value=1.000000')
      if (rate.status >= 400) this.log.debug(`rate answered ${rate.status}`)
      const endTime = { flags: 0, value: 0, epoch: 0, timescale: 0 }
      await prop('forwardEndTime', endTime)
      await prop('reverseEndTime', endTime)
      this.current(generation)
      const pb = this.startPlayback(generation, request, 'ap2-play')
      // Start-Position-Seconds already placed it.
      pb.pendingSeek = 0
      this.schedulePoll(generation)
    } catch (err) {
      if (generation === this.generation) this.beginLoad()
      throw err
    }
  }

  private postPlay(wire: Wire, request: LoadRequest): Promise<WireResponse> {
    const start = request.seekable ? Math.max(0, request.startSec ?? 0) : 0
    const body = encodeBplist({
      'Content-Location': request.url,
      'Start-Position-Seconds': real(start),
      uuid: randomUUID(),
      streamType: 1,
      mediaType: 'file',
      rate: real(1),
      volume: real(1),
      mightSupportStorePastisKeyRequests: true,
      playbackRestrictions: 0,
      referenceRestrictions: 3,
      secureConnectionMs: 22, infoMs: 122, connectMs: 18, authMs: 0, bonjourMs: 0, postAuthMs: 0,
      SenderMACAddress: this.ctx.sender.deviceId,
      model: 'iPhone14,3',
      osBuildVersion: '20G1116',
      clientBundleID: 'app.farscreen.player',
      clientProcName: 'Farscreen',
    })
    return wire.request('POST', '/play', {
      headers: {
        'User-Agent': AP2_UA, 'Content-Type': BPLIST, 'X-Apple-ProtocolVersion': 1, 'X-Apple-Session-ID': randomUUID(), 'X-Apple-Stream-ID': 1,
      },
      body,
      timeoutMs: this.t.requestMs,
    })
  }

  private async queueItem(session: Ap2Session, request: LoadRequest): Promise<void> {
    await session.openRemoteControl()
    const start = request.seekable ? Math.max(0, request.startSec ?? 0) : 0
    const hls = isHls(request)
    const item: { [key: string]: PlistValue } = {
      uuid: randomUUID().toUpperCase(),
      'Content-Location': request.url,
      mediaType: hls ? 'streaming' : 'file',
      playbackRestrictions: 0,
      referenceRestrictions: 3,
      supportsIntegratedTimeline: false,
      allowedCommonMediaClientDataKeys: 0,
      snapTimeToPausePlayback: false,
      clientBundleID: 'app.farscreen.player',
    }
    if (!hls || start > 0) item['Start-Position'] = { flags: 1, value: BigInt(Math.round(start * 1e9)), epoch: 0, timescale: 1_000_000_000 }
    if (hls) {
      item.timeToPausePlayback = { flags: 0, value: 0, epoch: 0, timescale: 0 }
      item.timeToPauseBuffering = { flags: 0, value: 0, epoch: 0, timescale: 0 }
    }
    await session.command({ type: 'insertPlayQueueItem', item })
    await session.command({ type: 'setProperty', property: 'actionAtItemEnd', value: 1 })
    await session.command({ type: 'setRate', rate: real(1) })
  }

  // ---- photos -------------------------------------------------------------------------------

  private async showPhoto(request: LoadRequest, generation: number): Promise<void> {
    if (!this.profile.photo) throw new FarscreenError('unsupported', `${this.name} cannot show pictures.`)
    const limit = this.profile.isAirPlay2 ? MAX_ENCRYPTED_IMAGE_BYTES : MAX_IMAGE_BYTES
    const image = await fetchBytes(request.url, limit, this.t.requestMs)
    this.current(generation)
    const wire = await this.ensureWire()
    this.current(generation)
    const res = await wire.request('PUT', '/photo', {
      headers: {
        ...(this.profile.isAirPlay2 ? { 'User-Agent': AP2_UA } : this.legacyHeaders()),
        'Content-Type': 'image/jpeg',
        'X-Apple-AssetKey': randomUUID().toUpperCase(),
        'X-Apple-Transition': 'Dissolve',
      },
      body: image,
      timeoutMs: this.t.requestMs,
    })
    if (res.status !== 200) this.checkPlay(res)
    this.status('playing', 0, null)
  }

  // ---- progress -----------------------------------------------------------------------------

  private schedulePoll(generation: number): void {
    this.timer = setTimeout(() => {
      this.timer = null
      void this.poll(generation).finally(() => {
        if (generation === this.generation && this.playback && !this.timer && !this.closed) this.schedulePoll(generation)
      })
    }, this.t.pollMs)
    this.timer.unref?.()
  }

  private async poll(generation: number): Promise<void> {
    const pb = this.playback
    const wire = this.wire
    if (!pb || pb.generation !== generation || !wire) return
    let info: { [key: string]: PlistValue }
    try {
      const res = await wire.request('GET', '/playback-info', {
        headers: pb.mode === 'legacy' ? this.legacyHeaders() : { 'User-Agent': AP2_UA }, timeoutMs: this.t.requestMs,
      })
      if (res.status !== 200) throw new Error(`status ${res.status}`)
      try {
        info = dictOf(parsePlist(res.body)) ?? {}
      } catch {
        info = {}
      }
      pb.failures = 0
    } catch (err) {
      if (this.playback !== pb) return
      this.log.debug(`playback-info failed: ${errorMessage(err)}`)
      if (++pb.failures >= 3) this.lose(false, errorMessage(err))
      return
    }
    if (this.playback !== pb) return
    const error = dictOf(info.error)
    if (error) {
      this.playback = null
      this.status('error', pb.position, pb.duration, `${this.name} could not play this.`)
      return
    }
    const duration = num(info.duration)
    const position = num(info.position)
    const rate = num(info.rate) ?? 0
    // Live, non-seekable and unknown-length items may never report a duration.
    const loose = pb.request.live || !pb.request.seekable || pb.duration === null
    const started = (duration !== undefined && duration > 0) || (loose && (info.readyToPlay === true || rate > 0))
    if (started) {
      pb.hasPlayed = true
      pb.emptyPolls = 0
      if (position !== undefined) pb.position = position
      if (duration !== undefined && duration > 0 && !pb.request.live) pb.duration = duration
      if (pb.pendingSeek > 0 && info.readyToPlay !== false) {
        const target = pb.pendingSeek
        pb.pendingSeek = 0
        await this.seek(target).catch(err => this.log.info(`could not start at ${target}s: ${errorMessage(err)}`))
        return
      }
      const buffering = info.playbackBufferEmpty === true && info.playbackLikelyToKeepUp !== true
      this.status(rate === 0 ? 'paused' : buffering ? 'buffering' : 'playing', pb.position, pb.request.live ? null : pb.duration)
      return
    }
    if (pb.hasPlayed) {
      if (++pb.emptyPolls >= 2) this.finish(pb)
      return
    }
    if (++pb.startPolls >= this.t.startPolls) {
      this.playback = null
      this.status('error', 0, pb.duration, `${this.name} could not play this.`)
      return
    }
    this.status('loading', pb.position, pb.duration)
  }

  /** Playback ended at the receiver: at its end (`atEnd`: the receiver said so), or stopped there. */
  private finish(pb: Playback, atEnd = false): void {
    if (this.playback !== pb) return
    this.playback = null
    if (this.timer) clearTimeout(this.timer)
    this.timer = null
    const d = pb.duration
    const nearEnd = d !== null && !pb.request.live && pb.position >= d - Math.max(5, d * 0.03)
    if (atEnd || nearEnd) this.status('ended', d ?? pb.position, d)
    else this.status('idle', pb.position, d)
  }

  /** Play-queue mode: the receiver reports on the event channel; we extrapolate in between. */
  private scheduleQueueTick(generation: number): void {
    this.timer = setTimeout(() => {
      this.timer = null
      const pb = this.playback
      if (!pb || pb.generation !== generation || this.closed) return
      if (!pb.hasPlayed && ++pb.startPolls >= this.t.startPolls) {
        this.playback = null
        this.status('error', 0, pb.duration, `${this.name} could not play this.`)
        return
      }
      if (pb.state === 'playing') {
        const now = Date.now()
        pb.position += (now - pb.at) / 1000
        if (pb.duration !== null) pb.position = Math.min(pb.position, pb.duration)
        pb.at = now
      }
      this.status(pb.hasPlayed ? pb.state : 'loading', pb.position, pb.request.live ? null : pb.duration)
      if (this.ap2) {
        void this.ap2.command({ type: 'playbackInfo', kind: 'request', messageID: this.ap2.nextMessageId() }).catch(() => undefined)
      }
      this.scheduleQueueTick(generation)
    }, this.t.pollMs)
    this.timer.unref?.()
  }

  private onAp2Command(command: Ap2Command, generation: number): void {
    const pb = this.playback
    if (!pb || pb.generation !== generation || pb.mode !== 'ap2-queue') return
    const params = dictOf(command.params) ?? {}
    const pick = (...keys: string[]): number | undefined => {
      for (const k of keys) {
        const v = num(params[k]) ?? num(command[k])
        if (v !== undefined) return v
      }
      return undefined
    }
    const position = pick('position', 'elapsedTime', 'currentTime')
    const duration = pick('duration')
    if (position !== undefined && position >= 0) {
      pb.position = position
      pb.at = Date.now()
    }
    if (duration !== undefined && duration > 0) pb.duration = duration
    const type = command.type
    const name = typeof command.name === 'string' ? command.name : typeof params.playbackState === 'string' ? params.playbackState : ''
    if (type === 'notification' && name === 'itemPlayedToEnd') {
      if (pb.duration !== null) pb.position = pb.duration
      this.finish(pb, true)
    } else if (type === 'notification' && name === 'itemFailedToPlayToEnd') {
      this.playback = null
      this.status('error', pb.position, pb.duration, `${this.name} could not play this.`)
    } else if (type === 'playbackState' || (command.kind === 'response' && name)) {
      if (name === 'playing' || name === 'paused') {
        pb.hasPlayed = true
        pb.state = name
        pb.at = Date.now()
        this.status(name, pb.position, pb.request.live ? null : pb.duration)
      } else if (name === 'loading' || name === 'buffering') {
        pb.state = pb.hasPlayed ? 'buffering' : 'loading'
      } else if (name === 'stopped' && pb.hasPlayed) {
        const ended = params.reason === 'ended'
        if (ended && pb.duration !== null) pb.position = pb.duration
        this.finish(pb, ended)
      }
    }
  }

  private status(state: PlaybackState, positionSec: number, durationSec: number | null, error?: string): void {
    const pb = this.playback
    if (pb && state !== 'error' && state !== 'ended' && state !== 'idle') pb.state = state
    const s: PlaybackStatus = { state, positionSec, durationSec, at: Date.now() }
    if (error) s.error = error
    this.emit('playback', s)
  }

  // ---- controls -----------------------------------------------------------------------------

  private async rate(value: number): Promise<void> {
    const pb = this.playback
    if (!pb) return
    if (pb.mode === 'ap2-queue') {
      await this.ap2?.command({ type: 'setRate', rate: real(value) })
      pb.state = value === 0 ? 'paused' : 'playing'
      pb.at = Date.now()
      return
    }
    await this.control('POST', `/rate?value=${value.toFixed(6)}`)
  }

  private async control(method: string, path: string): Promise<void> {
    const pb = this.playback
    const wire = this.wire
    if (!pb || !wire) throw new FarscreenError('invalid', 'Nothing is playing.')
    const res = pb.mode === 'legacy'
      ? await wire.request(method, path, { headers: this.legacyHeaders(), timeoutMs: this.t.requestMs })
      : await this.ap2!.rtsp(method, path)
    if (res.status >= 400) throw new FarscreenError('rejected', `${this.name} refused the request (status ${res.status}).`)
  }

  play(): Promise<void> {
    return this.rate(1)
  }

  pause(): Promise<void> {
    return this.rate(0)
  }

  async seek(positionSec: number): Promise<void> {
    const pb = this.playback
    if (!pb) throw new FarscreenError('invalid', 'Nothing is playing.')
    if (!pb.request.seekable) throw new FarscreenError('unsupported', 'This stream cannot be rewound or skipped.')
    const target = Math.max(0, positionSec)
    if (pb.mode === 'ap2-queue') {
      // No verified seek command exists for the play queue: queue the item again from there.
      await this.load({ ...pb.request, startSec: target })
      return
    }
    await this.control('POST', `/scrub?position=${target.toFixed(6)}`)
    pb.position = target
  }

  async stop(): Promise<void> {
    const pb = this.playback
    const wire = this.wire
    const legacy = !this.profile.isAirPlay2
    this.beginLoad()
    if (legacy && wire && !wire.closed && pb) {
      await wire.request('POST', '/stop', { headers: this.legacyHeaders(), timeoutMs: this.t.requestMs }).catch(() => undefined)
    }
    this.status('idle', 0, null)
  }

  async setVolume(level: number): Promise<void> {
    const v = Math.min(1, Math.max(0, level))
    if (this.pcm) {
      await this.pcm.setVolume(v)
      this.volume = v
      return
    }
    if (/^Xbmc/i.test(this.profile.model) && this.wire && !this.profile.isAirPlay2) {
      const res = await this.wire.request('POST', `/volume?volume=${v.toFixed(6)}`, { headers: this.legacyHeaders(), timeoutMs: this.t.requestMs })
      if (res.status >= 400) throw new FarscreenError('rejected', `${this.name} refused the volume change.`)
      this.volume = v
      return
    }
    throw new FarscreenError('unsupported', `${this.name} has no remote volume.`)
  }

  /** Subtitles of URL playback are the receiver's own business: nothing to switch from here. */
  async setSubtitle(): Promise<void> {
    // no-op (capabilities.subtitles is false)
  }

  async setMuted(muted: boolean): Promise<void> {
    if (!this.pcm) throw new FarscreenError('unsupported', `${this.name} cannot be muted remotely.`)
    await this.pcm.setVolume(muted ? 0 : (this.volume ?? 0.6))
  }

  // ---- live audio ---------------------------------------------------------------------------

  async openPcm(format: { sampleRate: 44100 | 48000; blockFrames: number }): Promise<PcmSink> {
    if (this.closed) throw new FarscreenError('closed', 'The connection is closed.')
    const raop = this.profile.raop
    if (!raop) throw new FarscreenError('unsupported', `${this.name} cannot play live sound.`)
    if (format.sampleRate !== 44100) throw new FarscreenError('unsupported', `${this.name} needs sound at 44.1 kHz.`)
    const can = this.ctx.raop.canStream(raop.txt)
    if (!can.ok && can.needs !== 'password') throw new FarscreenError('unsupported', can.reason)
    await this.closePcm()
    const session = await this.ctx.raop.open(
      { host: this.ctx.receiver.host, port: raop.port, name: this.name, txt: raop.txt, password: this.ctx.credential?.password },
      { volume: this.volume ?? 0.6, clientName: this.ctx.sender.name },
    )
    if (this.closed) {
      await session.close().catch(() => undefined)
      throw new FarscreenError('closed', 'The connection is closed.')
    }
    this.pcm = session
    session.onClosed((reason, info) => {
      if (this.pcm !== session) return
      this.pcm = null
      this.lose(info?.byReceiver ?? false, info?.byReceiver ? `${this.name} ended the audio session: ${reason}` : reason)
    })
    const sink = session.sink
    return {
      write: (block, meta) => sink.write(block, meta),
      flush: () => sink.flush(),
      close: async () => {
        if (this.pcm === session) this.pcm = null
        await session.close().catch(() => undefined)
      },
    }
  }

  // ---- screen mirroring ---------------------------------------------------------------------

  async openMirror(want: MirrorFormat, options?: { audio: boolean }): Promise<MirrorSink> {
    if (this.closed) throw new FarscreenError('closed', 'The connection is closed.')
    if (!canMirror(this.profile)) throw new FarscreenError('unsupported', `${this.name} cannot receive a mirrored screen.`)
    const generation = this.beginLoad()
    let timing: 'NTP' | undefined
    for (let attempt = 0; ; attempt++) {
      const wire = await this.ensureWire()
      this.current(generation)
      this.wireUsed = true
      const startedAt = Date.now()
      try {
        const session: MirrorSession = await MirrorSession.open({
          control: wire,
          secret: this.secret,
          host: wire.remoteAddress || this.ctx.receiver.host,
          port: this.ctx.receiver.port,
          name: this.name,
          features: this.profile.features,
          sourceVersion: sourceVersionOf(this.ctx.receiver.meta),
          sender: this.ctx.sender,
          log: this.log,
          want,
          audio: options?.audio ?? false,
          timing,
          requestTimeoutMs: this.t.requestMs,
          onLost: (byReceiver, reason) => {
            if (this.mirror !== session) return
            this.mirror = null
            if (Date.now() - startedAt < MIRROR_EARLY_LOSS_MS) this.ctx.onMirrorFailed?.()
            this.lose(byReceiver, reason)
          },
        })
        if (generation !== this.generation || this.closed) {
          await session.close()
          throw new FarscreenError('cancelled', 'Replaced by a newer request.')
        }
        this.mirror = session
        const close = session.close.bind(session)
        session.close = async () => {
          await close()
          if (this.mirror === session) {
            this.mirror = null
            this.dropWire()
          }
        }
        return session
      } catch (err) {
        if (generation === this.generation) this.dropWire()
        if (err instanceof PtpUnavailable && attempt === 0) {
          this.log.info(`${err.message} Trying NTP timing.`)
          timing = 'NTP'
          continue
        }
        const code = errorCode(err)
        if (!['cancelled', 'closed', 'auth-required', 'auth-failed', 'busy'].includes(code)) this.ctx.onMirrorFailed?.()
        throw err
      }
    }
  }

  /** Ends screen mirroring (TEARDOWN on its control connection, which is then closed). */
  private async endMirror(): Promise<void> {
    const mirror = this.mirror
    if (!mirror) return
    this.mirror = null
    // Detach the control connection now (nothing else may use it), close it after the TEARDOWN.
    const wire = this.wire
    this.wireOff?.()
    this.wireOff = null
    this.wire = null
    this.secret = null
    try {
      await mirror.close()
    } finally {
      wire?.close()
    }
  }

  private async closePcm(): Promise<void> {
    const pcm = this.pcm
    this.pcm = null
    if (pcm) await pcm.close().catch(() => undefined)
  }

  // ---- teardown -----------------------------------------------------------------------------

  async close(): Promise<void> {
    if (this.closed) return
    await this.endMirror()
    if (this.closed) return
    const pb = this.playback
    const wire = this.wire
    const legacy = !this.profile.isAirPlay2
    this.beginLoad()
    this.closed = true
    if (legacy && pb && wire && !wire.closed) {
      await wire.request('POST', '/stop', { headers: this.legacyHeaders(), timeoutMs: 2000 }).catch(() => undefined)
    }
    this.dropWire()
    await this.closePcm()
    this.emit('closed', { byReceiver: false, reason: 'closed' })
  }

  private lose(byReceiver: boolean, reason: string): void {
    if (this.closed) return
    this.beginLoad()
    this.closed = true
    this.dropWire()
    void this.closePcm()
    this.emit('closed', { byReceiver, reason })
  }
}

/** The receiver's AirPlay version (srcvers / vs) from its advertisement. */
function sourceVersionOf(meta: Record<string, string>): string | null {
  for (const key of ['airplayTxt', 'raopTxt']) {
    try {
      const txt = JSON.parse(meta[key] ?? '{}') as Record<string, unknown>
      const v = txt.srcvers ?? txt.vs
      if (typeof v === 'string' && v) return v
    } catch {
      // next
    }
  }
  return null
}

/** Device id as the receiver writes it (`58:55:CA:1A:E2:88`). */
function deviceIdText(meta: Record<string, string>): string {
  try {
    const txt = JSON.parse(meta.airplayTxt ?? '{}') as Record<string, unknown>
    if (typeof txt.deviceid === 'string' && txt.deviceid) return txt.deviceid
  } catch {
    // fall through
  }
  const id = meta.deviceId ?? ''
  return id.match(/.{2}/g)?.join(':') ?? id
}

/** GET with a size cap and timeout (pictures served by our own server). */
export function fetchBytes(url: string, maxBytes: number, timeoutMs: number): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    let parsed: URL
    try {
      parsed = new URL(url)
    } catch {
      reject(new FarscreenError('invalid', 'The picture address is not valid.'))
      return
    }
    if (parsed.protocol !== 'http:') {
      reject(new FarscreenError('invalid', 'The picture address is not valid.'))
      return
    }
    const fail = (message: string): void => reject(new FarscreenError('rejected', message))
    const req = httpGet(parsed, res => {
      if (res.statusCode !== 200) {
        res.resume()
        fail('The picture could not be read.')
        return
      }
      const parts: Buffer[] = []
      let size = 0
      res.on('data', (d: Buffer) => {
        size += d.length
        if (size > maxBytes) {
          req.destroy()
          fail('The picture is too large to show.')
          return
        }
        parts.push(d)
      })
      res.on('end', () => resolve(Buffer.concat(parts)))
      res.on('error', () => fail('The picture could not be read.'))
    })
    req.setTimeout(timeoutMs, () => {
      req.destroy()
      fail('The picture could not be read in time.')
    })
    req.on('error', () => fail('The picture could not be read.'))
  })
}
