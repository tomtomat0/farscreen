import { request } from 'node:http'
import { FarscreenError } from '../../../shared/model.ts'
import { escapeXml, find, parseXml } from './xml.ts'

const MAX_BODY = 1024 * 1024

export interface HttpReply {
  status: number
  headers: Record<string, string | string[] | undefined>
  body: string
}

/** Small HTTP client: total timeout, size cap, fresh connection (many TVs mishandle keep-alive). */
export function httpCall(
  url: string,
  options: { method?: string; headers?: Record<string, string>; body?: string; timeoutMs?: number; signal?: AbortSignal } = {},
): Promise<HttpReply> {
  return new Promise((resolve, reject) => {
    const body = options.body === undefined ? undefined : Buffer.from(options.body, 'utf8')
    const req = request(
      url,
      {
        method: options.method ?? 'GET',
        agent: false,
        signal: options.signal,
        headers: { Connection: 'close', ...options.headers, ...(body ? { 'Content-Length': String(body.length) } : {}) },
      },
      res => {
        const parts: Buffer[] = []
        let size = 0
        res.on('data', (c: Buffer) => {
          size += c.length
          if (size > MAX_BODY) req.destroy(new Error('response too large'))
          else parts.push(c)
        })
        res.on('end', () => {
          clearTimeout(timer)
          resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(parts).toString('utf8') })
        })
        res.on('error', fail)
      },
    )
    const fail = (cause: unknown): void => {
      clearTimeout(timer)
      reject(new FarscreenError('unreachable', 'The device did not respond.', { cause }))
    }
    const timer = setTimeout(() => req.destroy(new Error('timeout')), options.timeoutMs ?? 5000)
    req.on('error', fail)
    req.end(body)
  })
}

const PLAIN: Record<number, string> = {
  701: 'The device cannot do that right now.',
  704: 'The device does not support this file format.',
  714: 'The device does not support this file format.',
  716: 'The device could not open the stream from this computer.',
}

/** A UPnP action failure reported by the device. */
export class UpnpError extends FarscreenError {
  readonly upnpCode: number
  constructor(action: string, upnpCode: number, description: string) {
    super(upnpCode === 705 ? 'busy' : 'rejected', PLAIN[upnpCode] ?? `The device refused the request (${action}: ${description || upnpCode}).`)
    this.upnpCode = upnpCode
  }
}

/** Calls a UPnP action and returns its output arguments. */
export async function soapCall(
  controlUrl: string,
  serviceType: string,
  action: string,
  args: Record<string, string | number>,
  timeoutMs = 6000,
): Promise<Record<string, string>> {
  const inner = Object.entries(args)
    .map(([k, v]) => `<${k}>${escapeXml(String(v))}</${k}>`)
    .join('')
  const body =
    '<?xml version="1.0" encoding="utf-8"?>\r\n' +
    '<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">' +
    `<s:Body><u:${action} xmlns:u="${serviceType}">${inner}</u:${action}></s:Body></s:Envelope>`
  const reply = await httpCall(controlUrl, {
    method: 'POST',
    body,
    timeoutMs,
    headers: { 'Content-Type': 'text/xml; charset="utf-8"', SOAPACTION: `"${serviceType}#${action}"` },
  })
  const doc = parseXml(reply.body)
  if (reply.status !== 200 || find(doc, 'Fault')) {
    throw new UpnpError(action, Number(find(doc, 'errorCode')?.text.trim() || reply.status), find(doc, 'errorDescription')?.text.trim() ?? '')
  }
  const out: Record<string, string> = {}
  for (const c of find(doc, `${action}Response`)?.children ?? []) out[c.name] = c.text.trim()
  return out
}
