/**
 * AirPlay 2 media session on an authenticated, encrypted control connection: RTSP SETUP with
 * a timing port, the encrypted event channel, RECORD, the feedback keep-alive, and the
 * remote-control stream used by the play-queue commands.
 */
import { randomBytes, randomInt, randomUUID } from 'node:crypto'
import { createSocket } from 'node:dgram'
import type { Socket as UdpSocket } from 'node:dgram'
import { FarscreenError, errorMessage } from '../../../shared/model.ts'
import type { Logger } from '../../core/types.ts'
import { eventKeys } from './pairing.ts'
import { decodeBplist, dictOf, encodeBplist, num, parsePlist } from './plist.ts'
import type { PlistValue } from './plist.ts'
import { Wire } from './wire.ts'
import type { WireResponse } from './wire.ts'

export const AP2_UA = 'AirPlay/550.10'
const BPLIST = 'application/x-apple-binary-plist'
const FEEDBACK_MS = 2000
const MAX_FEEDBACK_FAILURES = 3
/** NTP epoch (1900) to Unix epoch (1970), seconds. */
const NTP_OFFSET = 0x83aa7e80

export interface SenderInfo {
  /** Pseudo MAC `AA:BB:CC:DD:EE:FF`, stable per install. */
  deviceId: string
  name: string
}

export type Ap2Command = { [key: string]: PlistValue }

export interface Ap2Options {
  control: Wire
  secret: Buffer
  host: string
  /** Receiver device id as advertised (for the remote-control channel id). */
  receiverDeviceId: string
  sender: SenderInfo
  log: Logger
  /** A command the receiver sent on the event channel (decoded inner plist). */
  onCommand: (command: Ap2Command) => void
  /** The session died (feedback failed, event channel closed). */
  onLost: (reason: string) => void
  requestTimeoutMs?: number
  eventConnectAttempts?: number
}

/** Encodes `{params: {data: <bplist of command>}}` as the /command body. */
export function wrapCommand(command: Ap2Command): Buffer {
  return encodeBplist({ params: { data: encodeBplist(command) } })
}

/** Decodes a /command body; returns the inner command or the plain dict. */
export function unwrapCommand(body: Buffer): Ap2Command | null {
  try {
    const outer = dictOf(parsePlist(body))
    if (!outer) return null
    const data = dictOf(outer.params)?.data
    if (Buffer.isBuffer(data)) return dictOf(decodeBplist(data)) ?? null
    return outer
  } catch {
    return null
  }
}

/** Answer to an NTP-style timing request (32 bytes), or null for anything else. */
export function timingReply(request: Buffer, nowMs = Date.now()): Buffer | null {
  if (request.length < 32 || (request[1]! & 0x7f) !== 0x52) return null
  const reply = Buffer.alloc(32)
  reply[0] = request[0]!
  reply[1] = 0xd3
  reply.writeUInt16BE(7, 2)
  request.copy(reply, 8, 24, 32)
  const sec = Math.floor(nowMs / 1000) + NTP_OFFSET
  const frac = Math.floor(((nowMs % 1000) / 1000) * 2 ** 32)
  reply.writeUInt32BE(sec >>> 0, 16)
  reply.writeUInt32BE(frac >>> 0, 20)
  reply.writeUInt32BE(sec >>> 0, 24)
  reply.writeUInt32BE(frac >>> 0, 28)
  return reply
}

export class Ap2Session {
  readonly uri: string
  private readonly o: Ap2Options
  private events: Wire | null = null
  private timing: UdpSocket | null = null
  private feedback: ReturnType<typeof setInterval> | null = null
  private failures = 0
  private closed = false
  private streamId: number | null = null
  private messageId = 1

  constructor(options: Ap2Options) {
    this.o = options
    const sessionId = randomInt(1, 2 ** 31)
    this.uri = `rtsp://${options.control.localAddress}/${sessionId}`
    const dacpId = randomBytes(8).toString('hex').toUpperCase().replace(/^0+/, '') || '1'
    options.control.rtspHeaders = {
      'DACP-ID': dacpId,
      'Active-Remote': String(randomInt(1, 2 ** 31)),
      'Client-Instance': dacpId,
      'User-Agent': AP2_UA,
    }
  }

  private get timeout(): number {
    return this.o.requestTimeoutMs ?? 8000
  }

  rtsp(method: string, uri: string, body?: PlistValue, headers: Record<string, string | number> = {}): Promise<WireResponse> {
    return this.o.control.request(method, uri, {
      protocol: 'RTSP/1.0',
      headers: body !== undefined ? { 'Content-Type': BPLIST, ...headers } : headers,
      body: body !== undefined ? encodeBplist(body) : undefined,
      timeoutMs: this.timeout,
    })
  }

  /** SETUP (timing + event channel), RECORD, feedback. */
  async start(): Promise<void> {
    const { control, sender } = this.o
    const timingPort = await this.startTiming(control.localAddress)
    const setup = await this.rtsp('SETUP', this.uri, {
      deviceID: sender.deviceId,
      macAddress: sender.deviceId,
      sessionUUID: randomUUID().toUpperCase(),
      timingPort,
      timingProtocol: 'NTP',
      isMultiSelectAirPlay: true,
      groupContainsGroupLeader: false,
      model: 'iPhone14,3',
      name: sender.name,
      osBuildVersion: '20F66',
      osName: 'iPhone OS',
      osVersion: '16.5',
      senderSupportsRelay: false,
      sourceVersion: '690.7.1',
      statsCollectionEnabled: false,
    })
    if (setup.status !== 200) throw this.refused('start a session', setup.status)
    const eventPort = num(dictOf(safePlist(setup.body))?.eventPort)
    if (!eventPort || eventPort < 1 || eventPort > 65535) throw new FarscreenError('rejected', `${control.name} did not open its event channel.`)
    await this.openEvents(eventPort)
    const record = await this.rtsp('RECORD', this.uri)
    if (record.status !== 200) throw this.refused('start a session', record.status)
    this.feedback = setInterval(() => void this.sendFeedback(), FEEDBACK_MS)
    this.feedback.unref?.()
  }

  private refused(what: string, status: number): FarscreenError {
    if (status === 403 || status === 470) return new FarscreenError('auth-failed', `${this.o.control.name} no longer accepts this computer. Pair again.`)
    if (status === 453) return new FarscreenError('busy', `${this.o.control.name} is in use by another device.`)
    return new FarscreenError('rejected', `${this.o.control.name} refused to ${what} (status ${status}).`)
  }

  private startTiming(address: string): Promise<number> {
    return new Promise((resolve, reject) => {
      const socket = createSocket('udp4')
      this.timing = socket
      socket.on('error', err => {
        this.o.log.debug(`timing socket: ${err.message}`)
        reject(new FarscreenError('internal', 'A network port for AirPlay could not be opened.'))
      })
      socket.on('message', (msg, from) => {
        const reply = timingReply(msg)
        if (reply && !this.closed) socket.send(reply, from.port, from.address)
      })
      socket.bind(0, address, () => {
        socket.unref()
        resolve(socket.address().port)
      })
    })
  }

  private async openEvents(port: number): Promise<void> {
    const { control, host } = this.o
    const attempts = this.o.eventConnectAttempts ?? 5
    let wire: Wire | null = null
    for (let i = 0; !wire; i++) {
      try {
        wire = await Wire.connect(host, port, control.name, 3000)
      } catch (err) {
        // Some receivers open the port a moment after answering SETUP.
        if (i + 1 >= attempts || this.closed) throw err
        await new Promise(r => setTimeout(r, 300))
      }
    }
    if (this.closed) {
      wire.close()
      throw new FarscreenError('cancelled', 'Cancelled.')
    }
    const keys = eventKeys(this.o.secret)
    wire.enableEncryption(keys.out, keys.in)
    wire.onRequest = request => {
      const command = request.body.length ? unwrapCommand(request.body) : null
      if (command) {
        try {
          this.o.onCommand(command)
        } catch (err) {
          this.o.log.debug(`event handler: ${errorMessage(err)}`)
        }
      }
      return { status: 200 }
    }
    wire.onClose(reason => {
      if (!this.closed) this.o.onLost(`event channel closed: ${reason}`)
    })
    this.events = wire
  }

  private async sendFeedback(): Promise<void> {
    if (this.closed) return
    try {
      const res = await this.rtsp('POST', '/feedback')
      if (res.status !== 200) throw new Error(`status ${res.status}`)
      this.failures = 0
    } catch (err) {
      if (this.closed) return
      this.o.log.debug(`feedback failed: ${errorMessage(err)}`)
      if (++this.failures >= MAX_FEEDBACK_FAILURES) this.o.onLost('the receiver stopped answering')
    }
  }

  /** Opens the remote-control stream (type 130) that carries play-queue commands. */
  async openRemoteControl(): Promise<void> {
    if (this.streamId !== null) return
    const res = await this.rtsp('SETUP', this.uri, {
      streams: [{
        type: 130,
        controlType: 1,
        channelID: `${this.o.receiverDeviceId}-RCS-2`,
        clientUUID: randomUUID().toUpperCase(),
        clientTypeUUID: 'A6B27562-B43A-4F2D-B75F-82391E250194',
      }],
    })
    if (res.status !== 200) throw this.refused('open a playback channel', res.status)
    const streams = dictOf(safePlist(res.body))?.streams
    const first = Array.isArray(streams) ? dictOf(streams[0]) : undefined
    const id = num(first?.streamID)
    if (id === undefined) throw new FarscreenError('rejected', `${this.o.control.name} did not open a playback channel.`)
    this.streamId = id
  }

  /** Sends a play-queue command; rejects on status >= 400. */
  async command(command: Ap2Command): Promise<void> {
    if (this.streamId === null) throw new FarscreenError('internal', 'No playback channel.')
    const res = await this.o.control.request('POST', '/command', {
      protocol: 'RTSP/1.0',
      headers: { 'Content-Type': BPLIST, 'X-Apple-StreamID': this.streamId },
      body: wrapCommand(command),
      timeoutMs: this.timeout,
    })
    if (res.status >= 400) throw this.refused('play this', res.status)
  }

  nextMessageId(): number {
    return this.messageId++
  }

  /** Idempotent. Does not close the control connection. */
  close(): void {
    if (this.closed) return
    this.closed = true
    if (this.feedback) clearInterval(this.feedback)
    this.feedback = null
    this.events?.close()
    this.events = null
    try {
      this.timing?.close()
    } catch {
      // already closed
    }
    this.timing = null
  }
}

function safePlist(body: Buffer): PlistValue | undefined {
  try {
    return parsePlist(body)
  } catch {
    return undefined
  }
}
