/**
 * Google Cast devices (Chromecast, Google/Android TV, Nest speakers and displays, speaker groups)
 * through the Default Media Receiver: files and live streams are URLs the device pulls from us.
 */
import { request as httpRequest } from 'node:http'
import { request as httpsRequest } from 'node:https'
import { isIP } from 'node:net'
import type { Logger, ReceiverDraft, ReceiverDriver } from '../../core/types.ts'
import type { CreateDriver, DriverDeps } from '../../core/wiring.ts'
import { CastChannel, PLATFORM_ID } from './channel.ts'
import { NS } from './codec.ts'
import { CastConnection } from './connection.ts'
import type { CastTimings } from './connection.ts'
import {
  CAST_PORT, CAST_TYPE, draftFor, fromService, idFromInstance, liveFormatsFor, mediaSupportFor, modelInfo, normalizeId,
} from './describe.ts'

const MAX_INFO_BYTES = 64 * 1024

/** GET a small JSON document; resolves null on any problem. */
function fetchJson(url: string, signal: AbortSignal, timeoutMs: number): Promise<Record<string, unknown> | null> {
  return new Promise(resolve => {
    if (signal.aborted) {
      resolve(null)
      return
    }
    const https = url.startsWith('https:')
    const get = https ? httpsRequest : httpRequest
    let done = false
    const finish = (value: Record<string, unknown> | null): void => {
      if (done) return
      done = true
      clearTimeout(timer)
      signal.removeEventListener('abort', onAbort)
      req.destroy()
      resolve(value)
    }
    const onAbort = (): void => finish(null)
    const req = get(url, { method: 'GET', headers: { Accept: 'application/json' }, ...(https ? { rejectUnauthorized: false } : {}) }, res => {
      if (res.statusCode !== 200) {
        res.resume()
        finish(null)
        return
      }
      const chunks: Buffer[] = []
      let size = 0
      res.on('data', (c: Buffer) => {
        size += c.length
        if (size > MAX_INFO_BYTES) finish(null)
        else chunks.push(c)
      })
      res.on('end', () => {
        try {
          const v: unknown = JSON.parse(Buffer.concat(chunks).toString('utf8'))
          finish(v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null)
        } catch {
          finish(null)
        }
      })
      res.on('error', () => finish(null))
    })
    const timer = setTimeout(() => finish(null), timeoutMs)
    signal.addEventListener('abort', onAbort, { once: true })
    req.on('error', () => finish(null))
    req.end()
  })
}

const text = (v: unknown): string | undefined => (typeof v === 'string' && v.length > 0 && v.length <= 200 ? v : undefined)

/**
 * Connect-by-address: a Cast device answers RECEIVER_STATUS on its TLS port. Name, model and id
 * come from the device's setup info page when it offers one.
 */
export async function probeCast(
  host: string, signal: AbortSignal, log: Logger, options: { port?: number; infoPort?: number; timings?: Partial<CastTimings> } = {},
): Promise<ReceiverDraft[]> {
  const port = options.port ?? CAST_PORT
  const channel = await CastChannel.open(host, port, log, { signal, timings: { connectMs: 4000, ...options.timings } }).catch(() => null)
  if (!channel) return []
  try {
    const reply = await channel.request(PLATFORM_ID, NS.receiver, { type: 'GET_STATUS' }, 3000).catch(() => null)
    if (reply?.type !== 'RECEIVER_STATUS') return []
  } finally {
    channel.disconnectFrom(PLATFORM_ID)
    channel.close('probe done')
  }
  const literal = isIP(host) === 6 ? `[${host}]` : host
  const query = '/setup/eureka_info?params=name,device_info'
  const infoPort = options.infoPort ?? 8008
  const info =
    (await fetchJson(`http://${literal}:${infoPort}${query}`, signal, 2500)) ??
    (options.infoPort === undefined ? await fetchJson(`https://${literal}:8443${query}`, signal, 2500) : null)
  const device = info && typeof info.device_info === 'object' && info.device_info !== null ? (info.device_info as Record<string, unknown>) : {}
  const caps = typeof device.capabilities === 'object' && device.capabilities !== null ? (device.capabilities as Record<string, unknown>) : {}
  const id = normalizeId(text(info?.ssdp_udn) ?? text(device.ssdp_udn)) ?? `ip-${host.replace(/[^0-9a-z]/gi, '-')}-${port}`
  const model = text(device.model_name)
  return [
    draftFor({
      id,
      name: text(info?.name) ?? model ?? `Cast device ${host}`,
      host,
      port,
      cls: caps.display_supported === false ? 'audio' : 'video',
      model,
      manufacturer: text(device.manufacturer),
    }),
  ]
}

export function makeCastDriver(deps: Pick<DriverDeps, 'log'> & Partial<DriverDeps>, timings: Partial<CastTimings> = {}): ReceiverDriver {
  const log = deps.log.child('cast')
  /** Instance name -> receiver id, so withdrawn services can be matched. */
  const instances = new Map<string, string>()
  return {
    family: 'cast',
    mdnsTypes: [CAST_TYPE],

    fromMdns(service) {
      const draft = fromService(service)
      if (!draft) return null
      if (instances.size > 2000) instances.clear()
      instances.set(service.name, draft.id)
      return draft
    },

    idFromMdns(type, name) {
      if (type.toLowerCase() !== CAST_TYPE) return null
      return instances.get(name) ?? idFromInstance(name)
    },

    probe: (host, signal) => probeCast(host, signal, log, { timings }),

    liveFormats: liveFormatsFor,
    liveLimits: receiver => modelInfo(receiver).limits,
    mediaSupport: (receiver, item) =>
      mediaSupportFor(receiver, item, { surroundPassthrough: deps.store?.settings.surroundPassthrough ?? false }),

    async connect(receiver) {
      const connection = new CastConnection(receiver, log.child(receiver.name.slice(0, 24)), timings)
      await connection.open()
      return connection
    },
  }
}

export const createCastDriver: CreateDriver = deps => makeCastDriver(deps)
