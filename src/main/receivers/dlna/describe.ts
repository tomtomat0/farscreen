/** Device description parsing, MIME matching, DIDL-Lite metadata and time formats. */
import { dlnaContentFeatures } from '../../core/dlna-features.ts'
import type { LoadRequest } from '../../core/types.ts'
import { childText, escapeXml, findAll, parseXml } from './xml.ts'
import type { XmlNode } from './xml.ts'

export interface RendererDescription {
  udn: string
  name: string
  manufacturer: string
  model: string
  avTransport: { type: string; url: string }
  rendering: { type: string; url: string; scpd: string } | null
  connection: { type: string; url: string } | null
}

/** Parses a description document. Control URLs always stay on the host that served the description. */
export function parseDescription(xml: string, location: string): RendererDescription | null {
  const doc = parseXml(xml)
  const base = findAll(doc, 'URLBase')[0]?.text.trim() || location
  const host = new URL(location).hostname
  const resolve = (path: string): string | null => {
    try {
      let u = new URL(path, base)
      // A stale URLBase is common after an address change: fall back to the address that answered.
      if (u.hostname !== host) u = new URL(u.pathname + u.search, location)
      return path && u.protocol === 'http:' ? u.href : null
    } catch {
      return null
    }
  }
  for (const device of findAll(doc, 'device')) {
    const services = (device.children.find(c => c.name === 'serviceList')?.children ?? []).filter(c => c.name === 'service')
    const pick = (name: string): { type: string; url: string; node: XmlNode } | null => {
      const node = services.find(s => childText(s, 'serviceType').includes(`:service:${name}:`))
      const url = node && resolve(childText(node, 'controlURL'))
      return node && url ? { type: childText(node, 'serviceType'), url, node } : null
    }
    const av = pick('AVTransport')
    const udn = childText(device, 'UDN').replace(/^uuid:/i, '')
    if (!av || !udn) continue
    const rc = pick('RenderingControl')
    const cm = pick('ConnectionManager')
    return {
      udn,
      name: childText(device, 'friendlyName') || 'Media player',
      manufacturer: childText(device, 'manufacturer'),
      model: childText(device, 'modelName'),
      avTransport: { type: av.type, url: av.url },
      rendering: rc && { type: rc.type, url: rc.url, scpd: resolve(childText(rc.node, 'SCPDURL')) ?? '' },
      connection: cm && { type: cm.type, url: cm.url },
    }
  }
  return null
}

/** MIME types in a GetProtocolInfo Sink list, lower case and unique. */
export function parseSink(sink: string): string[] {
  const out = new Set<string>()
  for (const entry of sink.split(',')) {
    const [protocol, , mime] = entry.trim().split(':')
    if (protocol === 'http-get' && mime) out.add(mime.toLowerCase().split(';')[0]!)
  }
  return [...out]
}

const ALIASES: string[][] = [
  ['video/x-matroska', 'video/x-mkv', 'video/mkv'],
  ['video/mp4', 'video/x-m4v', 'video/mpeg4'],
  ['video/quicktime', 'video/mov'],
  ['video/x-msvideo', 'video/avi', 'video/x-avi', 'video/divx', 'video/x-divx'],
  ['video/mp2t', 'video/mpeg', 'video/vnd.dlna.mpeg-tts', 'video/x-mpegts', 'video/mp2p'],
  ['audio/mpeg', 'audio/mp3', 'audio/x-mp3'],
  ['audio/mp4', 'audio/x-m4a', 'audio/m4a', 'audio/aac', 'audio/vnd.dlna.adts'],
  ['audio/flac', 'audio/x-flac'],
  ['audio/wav', 'audio/x-wav', 'audio/wave'],
  ['audio/ogg', 'application/ogg', 'audio/x-ogg'],
  ['image/jpeg', 'image/jpg'],
]

/** The name under which the renderer advertises `mime`, or null when it does not. */
export function matchMime(sink: string[], mime: string): string | null {
  const bare = mime.toLowerCase().split(';')[0]!.trim()
  if (sink.includes(bare)) return bare
  const hit = ALIASES.find(g => g.includes(bare))?.find(m => sink.includes(m))
  if (hit) return hit
  return sink.includes('*') || sink.includes(`${bare.split('/')[0]}/*`) ? bare : null
}

export function formatTime(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds))
  const two = (n: number): string => String(n).padStart(2, '0')
  return `${Math.floor(s / 3600)}:${two(Math.floor((s % 3600) / 60))}:${two(s % 60)}`
}

/** 'H:MM:SS.fff' to seconds; null for NOT_IMPLEMENTED, empty or nonsense. */
export function parseTime(value: string | undefined): number | null {
  const m = /^\+?(\d+):(\d{1,2}):(\d{1,2}(?:\.\d+)?)/.exec(value?.trim() ?? '')
  return m ? Number(m[1]) * 3600 + Number(m[2]) * 60 + Number(m[3]) : null
}

const CLASSES = { video: 'object.item.videoItem', audio: 'object.item.audioItem.musicTrack', image: 'object.item.imageItem.photo' }

export function didlFor(r: LoadRequest, mime: string): string {
  const features = dlnaContentFeatures({ seekable: r.seekable, live: r.live, converted: !r.seekable && !r.live, image: r.kind === 'image' })
  const attrs = [
    `protocolInfo="http-get:*:${escapeXml(mime)}:${features}"`,
    !r.live && r.durationSec ? `duration="${formatTime(r.durationSec)}.000"` : '',
    r.seekable && r.sizeBytes ? `size="${r.sizeBytes}"` : '',
    r.width && r.height ? `resolution="${r.width}x${r.height}"` : '',
  ]
    .filter(Boolean)
    .join(' ')
  const sub = r.activeSubtitle != null ? r.subtitles?.[r.activeSubtitle] : undefined
  return (
    '<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" ' +
    'xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/" xmlns:sec="http://www.sec.co.kr/">' +
    `<item id="0" parentID="-1" restricted="1"><dc:title>${escapeXml(r.title)}</dc:title><upnp:class>${CLASSES[r.kind]}</upnp:class>` +
    (r.artUrl ? `<upnp:albumArtURI>${escapeXml(r.artUrl)}</upnp:albumArtURI>` : '') +
    `<res ${attrs}>${escapeXml(r.url)}</res>` +
    (sub
      ? `<sec:CaptionInfoEx sec:type="vtt">${escapeXml(sub.url)}</sec:CaptionInfoEx><res protocolInfo="http-get:*:text/vtt:*">${escapeXml(sub.url)}</res>`
      : '') +
    '</item></DIDL-Lite>'
  )
}
