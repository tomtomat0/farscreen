/** UPnP/DLNA media renderers: most smart TVs, network speakers and software players. */
import { createSocket } from 'node:dgram'
import { isIP } from 'node:net'
import type { MediaItem, Receiver } from '../../../shared/model.ts'
import { capabilities } from '../../core/types.ts'
import type { LiveFormat, MediaConvertTarget, MediaSupport, ReceiverDraft } from '../../core/types.ts'
import type { CreateDriver } from '../../core/wiring.ts'
import { DlnaConnection } from './connection.ts'
import { matchMime, parseDescription, parseSink } from './describe.ts'
import { httpCall, soapCall } from './soap.ts'

const RENDERER = 'urn:schemas-upnp-org:device:MediaRenderer:1'
/** Assumed when a device does not answer GetProtocolInfo. */
const COMMON = ['video/mp4', 'video/mpeg', 'audio/mpeg', 'image/jpeg']
const TV_VIDEO = new Set(['h264', 'hevc', 'mpeg4', 'mpeg2video'])
const TV_AUDIO = new Set(['aac', 'mp3', 'ac3', 'eac3', 'mp2', 'flac', 'pcm_s16le', 'vorbis', 'opus'])

const sinkOf = (r: Receiver): string[] => (r.meta.sink ?? '').split(',').filter(Boolean)

async function describe(location: string, expectedHost: string, signal?: AbortSignal): Promise<ReceiverDraft | null> {
  const url = new URL(location)
  // Never let a packet from one machine send us to another.
  if (url.protocol !== 'http:' || url.hostname.replace(/^\[|\]$/g, '') !== expectedHost) return null
  const reply = await httpCall(location, { signal, timeoutMs: 4000 })
  const d = reply.status === 200 ? parseDescription(reply.body, location) : null
  if (!d) return null
  const info = d.connection && (await soapCall(d.connection.url, d.connection.type, 'GetProtocolInfo', {}, 4000).catch(() => null))
  let sink = parseSink(info?.Sink ?? '')
  const assumed = sink.length === 0
  if (assumed) sink = COMMON
  const has = (kind: string): boolean => sink.some(m => m === '*' || m.startsWith(`${kind}/`))
  const video = has('video')
  return {
    id: `dlna:${d.udn}`,
    family: 'dlna',
    name: d.name,
    kind: video ? 'tv' : 'speaker',
    model: d.model || undefined,
    manufacturer: d.manufacturer || undefined,
    host: expectedHost,
    port: Number(url.port || 80),
    auth: 'none',
    capabilities: capabilities({
      liveVideo: video,
      liveAudio: has('audio') && liveAudioFormats(sink, assumed).length > 0,
      mediaVideo: video,
      mediaAudio: has('audio'),
      images: has('image'),
      volume: d.rendering !== null,
      // Offered through CaptionInfo.sec and the DIDL-Lite subtitle resource; TVs that know them show them.
      subtitles: video,
    }),
    meta: {
      location,
      sink: sink.join(','),
      ...(assumed ? { sinkAssumed: '1' } : {}),
      avUrl: d.avTransport.url,
      avType: d.avTransport.type,
      ...(d.rendering ? { rcUrl: d.rendering.url, rcType: d.rendering.type, rcScpd: d.rendering.scpd } : {}),
    },
  }
}

/** Unicast M-SEARCH: finds the description URL of a device that multicast cannot reach. */
function searchHost(host: string, signal: AbortSignal): Promise<string[]> {
  return new Promise(resolve => {
    const v6 = isIP(host) === 6
    const socket = createSocket(v6 ? 'udp6' : 'udp4')
    const found = new Set<string>()
    let finished = false
    const done = (): void => {
      if (finished) return
      finished = true
      clearTimeout(timer)
      signal.removeEventListener('abort', done)
      socket.close()
      resolve([...found])
    }
    const timer = setTimeout(done, 2500)
    signal.addEventListener('abort', done, { once: true })
    socket.on('error', done)
    socket.on('message', (msg, from) => {
      const location = /^location:\s*(\S+)/im.exec(msg.toString('latin1'))?.[1]
      if (location && from.address === host) found.add(location)
    })
    const query = `M-SEARCH * HTTP/1.1\r\nHOST: ${v6 ? `[${host}]` : host}:1900\r\nMAN: "ssdp:discover"\r\nMX: 1\r\nST: ${RENDERER}\r\n\r\n`
    socket.send(query, 1900, host, err => err && done())
  })
}

function support(receiver: Receiver, item: MediaItem): MediaSupport {
  const sink = sinkOf(receiver)
  const c = receiver.capabilities
  const mime = matchMime(sink, item.mime)
  if (item.kind === 'image') {
    return mime ? { mode: 'direct', mime } : { mode: 'unsupported', reason: 'This device cannot show this kind of picture.' }
  }
  if (item.kind === 'video' && !c.mediaVideo) return { mode: 'unsupported', reason: 'This device only plays sound.' }
  if (item.kind === 'audio' && !c.mediaAudio) return { mode: 'unsupported', reason: 'This device cannot play sound files.' }
  const videoOk = item.kind === 'audio' || !item.videoCodec || TV_VIDEO.has(item.videoCodec)
  const audioOk = !item.audioCodec || TV_AUDIO.has(item.audioCodec)
  if (mime && videoOk && audioOk) return { mode: 'direct', mime }
  const surround = (item.audioChannels ?? 2) > 2
  // Same preference as for live streams: MPEG-TS / MP3, unless the renderer lists only MP4 / AAC.
  let target: MediaConvertTarget
  if (item.kind === 'audio') {
    target = preferMp4(sink, 'audio/mpeg', 'audio/mp4')
      ? { container: 'mp4', videoCodec: null, audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 0 }
      : { container: 'mp3', videoCodec: null, audioCodec: 'mp3', maxAudioChannels: 2, maxHeight: 0 }
  } else {
    const container = preferMp4(sink, 'video/mp2t', 'video/mp4') ? 'mp4' : 'mpegts'
    target = { container, videoCodec: 'h264', audioCodec: surround ? 'ac3' : 'aac', maxAudioChannels: surround ? 6 : 2, maxHeight: 1080 }
  }
  return { mode: 'convert', reason: 'This device cannot play the file as it is.', target }
}

/** True when the renderer lists the MP4 flavour but nothing matching the usual one. */
function preferMp4(sink: string[], usual: string, mp4: string): boolean {
  return !matchMime(sink, usual) && !!matchMime(sink, mp4)
}

/** Live sound for a renderer: what its sink lists, AAC in fragmented MP4 before MPEG-TS. */
function liveAudioFormats(sink: string[], assumed: boolean): LiveFormat[] {
  const mp4: LiveFormat = { transport: 'live-http', container: 'mp4', videoCodec: null, audioCodec: 'aac' }
  const ts: LiveFormat = { transport: 'live-http', container: 'mpegts', videoCodec: null, audioCodec: 'aac' }
  // A device that did not say what it plays gets the usual attempt.
  if (assumed) return [mp4]
  const out: LiveFormat[] = []
  if (matchMime(sink, 'audio/mp4')) out.push(mp4)
  if (matchMime(sink, 'video/mp2t')) out.push(ts)
  return out
}

export const createDlnaDriver: CreateDriver = deps => {
  const log = deps.log.child('dlna')
  return {
    family: 'dlna',
    ssdpTargets: [RENDERER],

    async fromSsdp(device, signal) {
      if (!device.target.includes(':device:MediaRenderer:')) return null
      return describe(device.location, device.address, signal)
    },

    async probe(host, signal) {
      const found = new Map<string, ReceiverDraft>()
      for (const location of await searchHost(host, signal)) {
        const draft = await describe(location, host, signal).catch(() => null)
        if (draft) found.set(draft.id, draft)
      }
      return [...found.values()]
    },

    liveFormats(receiver, want) {
      const audioCodec = want.audio ? ('aac' as const) : null
      const sink = sinkOf(receiver)
      if (!want.video) {
        return want.audio && receiver.capabilities.liveAudio ? liveAudioFormats(sink, receiver.meta.sinkAssumed === '1') : []
      }
      if (!receiver.capabilities.liveVideo) return []
      const ts: LiveFormat = { transport: 'live-http', container: 'mpegts', videoCodec: 'h264', audioCodec }
      const mp4: LiveFormat = { transport: 'live-http', container: 'mp4', videoCodec: 'h264', audioCodec }
      // Endless MPEG-TS is what TVs handle best; MP4 leads only for renderers that list nothing TS-like.
      return matchMime(sink, 'video/mp2t') || !matchMime(sink, 'video/mp4') ? [ts, mp4] : [mp4, ts]
    },

    liveLimits: () => ({ maxWidth: 1920, maxHeight: 1080, maxFps: 30, maxVideoKbps: 15000 }),
    mediaSupport: support,

    async connect(receiver) {
      const connection = new DlnaConnection(receiver, log)
      await connection.open()
      return connection
    },
  }
}
