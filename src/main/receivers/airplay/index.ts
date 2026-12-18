/**
 * AirPlay receivers: Apple TV, AirPlay-enabled TVs, Kodi and other legacy receivers, and
 * AirPlay speakers. One Receiver per physical device, merged from _airplay._tcp and _raop._tcp.
 *
 * Live screen: real-time AirPlay screen mirroring (H.264 over the mirroring data stream, FairPlay
 * SAP handshake, see mirror/) on receivers that advertise it, else a live HLS copy of the screen
 * played by URL (a few seconds behind). Mirroring carries the computer's sound as ALAC on its
 * real-time audio stream (mirror/audio.ts) when sound is wanted. A receiver on which
 * mirroring failed to start is offered HLS for MIRROR_RETRY_MS.
 * Also: URL playback of files, pictures, and live audio to speakers through the RAOP client.
 */
import { createHash, randomBytes } from 'node:crypto'
import { isIPv4 } from 'node:net'
import { FarscreenError } from '../../../shared/model.ts'
import type { MediaItem, Receiver, ReceiverKind } from '../../../shared/model.ts'
import { capabilities } from '../../core/types.ts'
import type { LiveFormat, MdnsService, MediaSupport, PairingFlow, ReceiverDraft, ReceiverDriver, StoredCredential } from '../../core/types.ts'
import type { CreateAirplayDriver, RaopClient } from '../../core/wiring.ts'
import type { SenderInfo } from './ap2.ts'
import { AirplayConnection, canMirror } from './connection.ts'
import type { ConnectionTimings } from './connection.ts'
import { hapSetupFinish, hapSetupStart, legacyPairSetup, pinStart } from './pairing.ts'
import { dictOf, num, parsePlist } from './plist.ts'
import type { PlistValue } from './plist.ts'
import { normalizeDeviceId, profileOf, receiverAuth } from './profile.ts'
import { Wire } from './wire.ts'

export const AIRPLAY_TYPE = '_airplay._tcp.local'
export const RAOP_TYPE = '_raop._tcp.local'
const PAIRING_IDLE_MS = 3 * 60_000
const MAX_TXT_JSON = 4096
/** After a failed mirroring attempt, offer HLS for this long. */
const MIRROR_RETRY_MS = 30 * 60_000

const MP4_MIMES = new Set(['video/mp4', 'video/quicktime', 'video/x-m4v', 'video/m4v'])
const VIDEO_CODECS = new Set(['h264', 'hevc'])
const VIDEO_AUDIO = new Set(['aac', 'mp3', 'ac3', 'eac3', 'alac'])
const AUDIO_MIMES = new Set(['audio/mpeg', 'audio/mp3', 'audio/mp4', 'audio/x-m4a', 'audio/m4a', 'audio/aac', 'audio/wav', 'audio/x-wav', 'audio/aiff', 'audio/x-aiff'])
const AUDIO_CODECS = new Set(['aac', 'mp3', 'alac', 'pcm_s16le', 'pcm_s16be', 'pcm_s24le'])

function txtJson(txt: Record<string, string>): string {
  const s = JSON.stringify(txt)
  return s.length <= MAX_TXT_JSON ? s : JSON.stringify(Object.fromEntries(Object.entries(txt).filter(([, v]) => v.length < 256)))
}

function fallbackId(host: string, name: string): string {
  return createHash('sha1').update(`${host}\n${name}`).digest('hex').slice(0, 12).toUpperCase()
}

function raopParts(instance: string): { mac: string | null; name: string } {
  const at = instance.indexOf('@')
  if (at <= 0) return { mac: null, name: instance }
  return { mac: normalizeDeviceId(instance.slice(0, at)), name: instance.slice(at + 1) || instance }
}

function kindOf(model: string, video: boolean): ReceiverKind {
  if (/^AppleTV/i.test(model)) return 'tv'
  if (/^AudioAccessory/i.test(model)) return 'speaker'
  if (/^(Xbmc|Kodi)/i.test(model)) return 'computer'
  return video ? 'tv' : 'speaker'
}

type RaopCheck = ReturnType<RaopClient['canStream']>

/** Builds a receiver from merged advertisement data. */
export function buildDraft(raop: RaopClient, id: string, name: string, host: string, meta: Record<string, string>): ReceiverDraft {
  const p = profileOf(meta)
  const mirror = canMirror(p)
  const audio: RaopCheck | null = p.raop ? raop.canStream(p.raop.txt) : null
  const audioOk = !!audio && (audio.ok || audio.needs === 'password')
  const video = p.videoV1 || p.videoV2
  const airplayPort = Number(meta.airplayPort) || 0
  let auth = receiverAuth(p.auth)
  let note: string | undefined = p.excluded ?? undefined
  if (!p.hasAirplay && !p.excluded) {
    if (audio && !audio.ok) {
      if (audio.needs === 'password') auth = 'password'
      else {
        auth = 'unsupported'
        note = audio.reason
      }
    }
  } else if (video && !note && !mirror) {
    note = 'Screen mirroring reaches this device as a video stream a few seconds behind.'
  }
  return {
    id,
    family: 'airplay',
    name,
    kind: kindOf(p.model, video || mirror),
    model: p.model || undefined,
    manufacturer: /^(AppleTV|AudioAccessory|AirPort)/i.test(p.model) ? 'Apple' : undefined,
    host,
    port: airplayPort || p.raop?.port || 7000,
    capabilities: capabilities({
      liveVideo: (video && p.hls) || mirror,
      liveAudio: (video && p.hls) || audioOk,
      mediaVideo: video,
      mediaAudio: video || audioOk,
      images: p.photo,
      volume: (!p.hasAirplay && audioOk) || /^(Xbmc|Kodi)/i.test(p.model),
      liveLatency: mirror ? 'realtime' : 'seconds',
      subtitles: false,
    }),
    auth,
    ...(note ? { note } : {}),
    meta,
  }
}

function infoToTxt(info: { [key: string]: PlistValue }): Record<string, string> {
  const txt: Record<string, string> = {}
  const str = (k: string): string | undefined => (typeof info[k] === 'string' ? (info[k] as string) : undefined)
  const deviceId = str('deviceID') ?? str('deviceid')
  if (deviceId) txt.deviceid = deviceId
  const features = info.features
  const f = typeof features === 'bigint' ? features : typeof features === 'number' ? BigInt(Math.trunc(features)) : null
  if (f !== null) {
    const u = f & (2n ** 64n - 1n)
    txt.features = `0x${(u & 0xffffffffn).toString(16).toUpperCase()},0x${(u >> 32n).toString(16).toUpperCase()}`
  }
  const flags = num(info.statusFlags)
  if (flags !== undefined) txt.flags = `0x${(flags >>> 0).toString(16)}`
  const model = str('model')
  if (model) txt.model = model
  const version = str('sourceVersion') ?? str('srcvers')
  if (version) txt.srcvers = version
  if (Buffer.isBuffer(info.pk)) txt.pk = info.pk.toString('hex')
  return txt
}

export interface AirplayDriverOptions {
  /** Faster polling in tests. */
  timings?: Partial<ConnectionTimings>
  /** Port tried by probe() (7000 on real devices). */
  probePort?: number
}

export function makeAirplayDriver(deps: Parameters<CreateAirplayDriver>[0], options: AirplayDriverOptions = {}): ReceiverDriver {
  const { timings } = options
  const probePort = options.probePort ?? 7000
  const log = deps.log.child('airplay')
  const flows = new Set<{ cancel(): void }>()
  /** Receiver id -> time screen mirroring last failed there. */
  const mirrorFailed = new Map<string, number>()
  const mirrorOk = (receiver: Receiver): boolean => {
    const at = mirrorFailed.get(receiver.id)
    if (at === undefined) return true
    if (Date.now() - at < MIRROR_RETRY_MS) return false
    mirrorFailed.delete(receiver.id)
    return true
  }
  let sender: SenderInfo | null = null

  const senderInfo = (): SenderInfo => {
    if (!sender) {
      let id = deps.store.getValue<string | null>('airplay.senderId', null)
      if (!id || !/^([0-9A-F]{2}:){5}[0-9A-F]{2}$/.test(id)) {
        const b = randomBytes(6)
        b[0] = (b[0]! & 0xfe) | 0x02 // locally administered, unicast
        id = [...b].map(x => x.toString(16).padStart(2, '0').toUpperCase()).join(':')
        deps.store.setValue('airplay.senderId', id)
      }
      sender = { deviceId: id, name: deps.app.deviceName() }
    }
    return { ...sender, name: deps.app.deviceName() }
  }

  const fromService = (service: MdnsService, existing: Receiver | undefined): ReceiverDraft | null => {
    const host = service.addresses.find(a => isIPv4(a)) ?? service.addresses[0]
    if (!host || service.port <= 0) return null
    const raopService = service.type === RAOP_TYPE
    const prior = existing?.family === 'airplay' ? existing : undefined
    const meta: Record<string, string> = { ...(prior?.meta ?? {}) }
    let name: string
    let mac: string | null
    if (raopService) {
      const parts = raopParts(service.name)
      mac = parts.mac
      meta.raopPort = String(service.port)
      meta.raopTxt = txtJson(service.txt)
      name = prior && Number(prior.meta.airplayPort) > 0 ? prior.name : parts.name
    } else {
      mac = normalizeDeviceId(service.txt.deviceid)
      meta.airplayPort = String(service.port)
      meta.airplayTxt = txtJson(service.txt)
      name = service.name
    }
    const deviceId = mac ?? prior?.meta.deviceId ?? fallbackId(host, name)
    meta.deviceId = deviceId
    return buildDraft(deps.raop, `airplay:${deviceId}`, name, host, meta)
  }

  return {
    family: 'airplay',
    mdnsTypes: [AIRPLAY_TYPE, RAOP_TYPE],

    fromMdns(service, existing) {
      if (service.type !== AIRPLAY_TYPE && service.type !== RAOP_TYPE) return null
      return fromService(service, existing)
    },

    idFromMdns(type, name) {
      if (type !== RAOP_TYPE) return null
      const { mac } = raopParts(name)
      return mac ? `airplay:${mac}` : null
    },

    async probe(host, signal) {
      let wire: Wire | null = null
      try {
        wire = await Wire.connect(host, probePort, host, 3000, signal)
        const w = wire
        const ask = async (method: string, path: string, protocol: 'HTTP/1.1' | 'RTSP/1.0') => {
          const res = await w.request(method, path, { protocol, timeoutMs: 3000, noDigest: true, headers: { 'User-Agent': 'AirPlay/550.10' } })
          if (res.status !== 200) return null
          try {
            return dictOf(parsePlist(res.body)) ?? null
          } catch {
            return null
          }
        }
        let info = await ask('GET', '/info', 'RTSP/1.0').catch(() => null)
        let legacy = false
        if ((!info || info.features === undefined) && !w.closed) {
          info = await ask('GET', '/server-info', 'HTTP/1.1').catch(() => null)
          legacy = true
        }
        if (!info) return []
        const txt = infoToTxt(info)
        if (legacy && txt.features) txt.features = txt.features.split(',')[0]!
        if (!txt.features) return []
        const name = typeof info.name === 'string' && info.name ? info.name : `AirPlay device at ${host}`
        const deviceId = normalizeDeviceId(txt.deviceid) ?? fallbackId(host, name)
        return [buildDraft(deps.raop, `airplay:${deviceId}`, name, host, { deviceId, airplayPort: String(probePort), airplayTxt: txtJson(txt) })]
      } catch {
        return []
      } finally {
        wire?.close()
      }
    },

    liveFormats(receiver, want): LiveFormat[] {
      const p = profileOf(receiver.meta)
      if (p.excluded) return []
      const video = (p.videoV1 || p.videoV2) && p.hls
      const audio = !!p.raop && (() => {
        const c = deps.raop.canStream(p.raop.txt)
        return c.ok || c.needs === 'password'
      })()
      const audioCodec = want.audio ? ('aac' as const) : null
      if (want.video) {
        const out: LiveFormat[] = []
        // Real-time mirroring first (with the computer's sound as ALAC), the HLS copy as the fallback.
        if (canMirror(p) && mirrorOk(receiver)) out.push({ transport: 'airplay-mirror', videoCodec: 'h264', audioCodec: want.audio ? 'alac' : null })
        if (video) {
          out.push(
            { transport: 'hls', segments: 'mpegts', videoCodec: 'h264', audioCodec },
            { transport: 'hls', segments: 'fmp4', videoCodec: 'h264', audioCodec },
          )
        }
        return out
      }
      if (!want.audio) return []
      const out: LiveFormat[] = []
      // AirPlay audio is a real-time sink: it takes 44.1 kHz PCM in 352-frame packets.
      if (audio) out.push({ transport: 'pcm', sampleRate: 44100, blockFrames: 352 })
      if (video) out.push({ transport: 'hls', segments: 'mpegts', videoCodec: null, audioCodec: 'aac' })
      return out
    },

    liveLimits: () => ({ maxWidth: 1920, maxHeight: 1080, maxFps: 30, maxVideoKbps: 8000 }),

    mediaSupport(receiver: Receiver, item: MediaItem): MediaSupport {
      const p = profileOf(receiver.meta)
      const c = receiver.capabilities
      if (p.excluded) return { mode: 'unsupported', reason: p.excluded }
      const mime = item.mime.split(';')[0]!.trim().toLowerCase()
      if (item.kind === 'image') {
        if (!c.images) return { mode: 'unsupported', reason: `${receiver.name} cannot show pictures.` }
        return mime === 'image/jpeg' ? { mode: 'direct', mime } : { mode: 'unsupported', reason: `${receiver.name} can only show JPEG pictures.` }
      }
      if (!c.mediaVideo) {
        if (!c.mediaAudio) return { mode: 'unsupported', reason: `${receiver.name} cannot play sound files.` }
        // A speaker is a live sink: the file is played on this computer and its sound sent live.
        return { mode: 'live', reason: `${receiver.name} takes sound only live, so the file is played on this computer and its sound sent as it plays.` }
      }
      if (item.kind === 'video') {
        const videoOk = !item.videoCodec || VIDEO_CODECS.has(item.videoCodec)
        const audioOk = !item.audioCodec || VIDEO_AUDIO.has(item.audioCodec)
        if (MP4_MIMES.has(mime) && videoOk && audioOk) return { mode: 'direct', mime }
        const surround = (item.audioChannels ?? 2) > 2
        return {
          mode: 'convert',
          reason: `${receiver.name} cannot play this kind of video file as it is.`,
          // AirPlay receivers read files with byte ranges.
          target: { container: 'mp4', videoCodec: 'h264', audioCodec: surround ? 'ac3' : 'aac', maxAudioChannels: surround ? 6 : 2, maxHeight: 1080, needsRanges: true },
        }
      }
      if (!c.mediaAudio) return { mode: 'unsupported', reason: `${receiver.name} cannot play sound files.` }
      if (AUDIO_MIMES.has(mime) && (!item.audioCodec || AUDIO_CODECS.has(item.audioCodec))) return { mode: 'direct', mime }
      return {
        mode: 'convert',
        reason: `${receiver.name} cannot play this kind of sound file as it is.`,
        target: { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 },
      }
    },

    async connect(receiver: Receiver, credential: StoredCredential | null) {
      const profile = profileOf(receiver.meta)
      if (receiver.auth === 'unsupported' || profile.excluded) {
        throw new FarscreenError('unsupported', receiver.note ?? profile.excluded ?? `${receiver.name} cannot be used by Farscreen.`)
      }
      const connection = new AirplayConnection({
        receiver, profile, credential, sender: senderInfo(), raop: deps.raop, log: log.child(receiver.name), timings,
        onMirrorFailed: () => {
          log.info(`screen mirroring failed on ${receiver.name}: offering the HLS stream for a while`)
          mirrorFailed.set(receiver.id, Date.now())
        },
      })
      try {
        await connection.open()
      } catch (err) {
        await connection.close()
        throw err
      }
      return connection
    },

    async beginPairing(receiver: Receiver): Promise<PairingFlow> {
      const profile = profileOf(receiver.meta)
      const legacy = profile.auth === 'legacy-pin'
      if (!legacy && profile.auth !== 'hap-pin') throw new FarscreenError('unsupported', `${receiver.name} does not pair with a code.`)
      const wire = await Wire.connect(receiver.host, receiver.port, receiver.name, 5000)
      let idle: ReturnType<typeof setTimeout> | null = null
      const flow = {
        cancel(): void {
          if (idle) clearTimeout(idle)
          idle = null
          wire.close()
          flows.delete(flow)
        },
      }
      flows.add(flow)
      try {
        const res = await pinStart(wire, legacy ? undefined : 3)
        if (res.status !== 200) throw new FarscreenError('rejected', `${receiver.name} did not show a code (status ${res.status}).`)
        const start = legacy ? null : await hapSetupStart(wire, false)
        idle = setTimeout(() => flow.cancel(), PAIRING_IDLE_MS)
        idle.unref?.()
        let used = false
        return {
          async submit(code: string): Promise<StoredCredential> {
            const pin = code.trim()
            if (!/^\d{4,8}$/.test(pin)) throw new FarscreenError('auth-failed', 'Enter the digits shown on the screen.')
            if (used || wire.closed) throw new FarscreenError('rejected', 'The pairing timed out. Try again.')
            used = true
            try {
              const issued = String(Date.now())
              if (start) {
                const hap = await hapSetupFinish(wire, start, pin, senderInfo().name)
                return { pairing: { kind: 'hap', issued, ...hap } }
              }
              const legacyCred = await legacyPairSetup(wire, pin)
              return { pairing: { kind: 'legacy', issued, ...legacyCred } }
            } finally {
              flow.cancel()
            }
          },
          cancel: () => flow.cancel(),
        }
      } catch (err) {
        flow.cancel()
        throw err
      }
    },

    dispose() {
      for (const f of [...flows]) f.cancel()
    },
  }
}

export const createAirplayDriver: CreateAirplayDriver = deps => makeAirplayDriver(deps)
