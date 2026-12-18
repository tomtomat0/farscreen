/**
 * Runtime validation of everything that arrives over the WebSocket. Messages are rebuilt from
 * checked fields, so unknown properties never reach the rest of the app.
 */
import { REMOTE_ALLOWED, REMOTE_KEYS } from '../../shared/commands.ts'
import type { Command, CommandType } from '../../shared/commands.ts'
import type { RtcSignal } from '../../shared/engine.ts'
import type { PlaybackState, RepeatMode, SourceSpec } from '../../shared/model.ts'
import type { ReceiverToServer, RemoteToServer } from '../../shared/web.ts'

type Fields = Record<string, unknown>

class Invalid extends Error {}
export const NOT_ALLOWED = 'command not allowed'

const fail = (what: string): never => {
  throw new Invalid(what)
}

function obj(v: unknown, what: string): Fields {
  return v !== null && typeof v === 'object' && !Array.isArray(v) ? (v as Fields) : fail(what)
}
function str(v: unknown, what: string, max: number): string {
  return typeof v === 'string' && v.length <= max ? v : fail(what)
}
function bool(v: unknown, what: string): boolean {
  return typeof v === 'boolean' ? v : fail(what)
}
function num(v: unknown, what: string, min: number, max: number): number {
  return typeof v === 'number' && Number.isFinite(v) && v >= min && v <= max ? v : fail(what)
}
function int(v: unknown, what: string, min: number, max: number): number {
  return Number.isInteger(v) ? num(v, what, min, max) : fail(what)
}
function oneOf<T extends string>(v: unknown, what: string, values: readonly T[]): T {
  return typeof v === 'string' && (values as readonly string[]).includes(v) ? (v as T) : fail(what)
}
function list<T>(v: unknown, what: string, max: number, item: (x: unknown) => T): T[] {
  return Array.isArray(v) && v.length <= max ? v.map(x => item(x)) : fail(what)
}
/** Ids are opaque but must be short and printable. */
function id(v: unknown, what: string): string {
  const s = str(v, what, 200)
  return s.length > 0 && !/[\u0000-\u001f\u007f]/.test(s) ? s : fail(what)
}

/** Name typed on another device: one line, no control or text-direction characters. */
export function cleanName(v: string, fallback: string): string {
  const s = v
    .replace(/[\u0000-\u001f\u007f-\u009f\u200b\u200e\u200f\u2028-\u202e\u2060-\u2069\ufeff]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
  return [...s].slice(0, 48).join('').trim() || fallback
}

function cleanText(s: string): string {
  return s.replace(/[\u0000-\u001f\u007f]+/g, ' ').slice(0, 300)
}

const SOURCE_ID = /^(?:screen|window):[A-Za-z0-9:_-]{1,80}$/
export function isSourceId(v: unknown): v is string {
  return typeof v === 'string' && SOURCE_ID.test(v)
}
function sourceId(v: unknown): string {
  return isSourceId(v) ? v : fail('sourceId')
}

function source(v: unknown): SourceSpec {
  const o = obj(v, 'source')
  const kind = oneOf(o.kind, 'source.kind', ['display', 'window', 'audio', 'media'])
  if (kind === 'window') return { kind, sourceId: sourceId(o.sourceId) }
  if (kind === 'display') {
    const displayId = typeof o.displayId === 'string' && /^[\w.:-]{1,64}$/.test(o.displayId) ? o.displayId : undefined
    return { kind, sourceId: sourceId(o.sourceId), ...(displayId ? { displayId } : {}) }
  }
  return { kind }
}

function signal(v: unknown): RtcSignal {
  const o = obj(v, 'signal')
  const type = oneOf(o.type, 'signal.type', ['offer', 'answer', 'candidate', 'end-of-candidates'])
  if (type === 'offer' || type === 'answer') return { type, sdp: str(o.sdp, 'sdp', 200_000) }
  if (type === 'end-of-candidates') return { type }
  return {
    type,
    candidate: str(o.candidate, 'candidate', 2048),
    sdpMid: o.sdpMid == null ? null : str(o.sdpMid, 'sdpMid', 64),
    sdpMLineIndex: o.sdpMLineIndex == null ? null : int(o.sdpMLineIndex, 'sdpMLineIndex', 0, 64),
  }
}

const PLAYBACK_STATES: readonly PlaybackState[] = ['idle', 'loading', 'playing', 'paused', 'buffering', 'ended', 'error']
const MAX_SECONDS = 1e7

function receiverMessage(o: Fields): ReceiverToServer {
  switch (o.t) {
    case 'hello': {
      const caps = obj(o.caps, 'caps')
      const deviceId = str(o.deviceId, 'deviceId', 64)
      if (!/^[A-Za-z0-9_-]{16,64}$/.test(deviceId)) fail('deviceId')
      return {
        t: 'hello',
        role: 'receiver',
        v: int(o.v, 'v', 0, 1e6),
        deviceId,
        name: cleanName(str(o.name, 'name', 400), 'Web browser'),
        userAgent: str(o.userAgent, 'userAgent', 4000).slice(0, 400),
        caps: {
          webrtc: bool(caps.webrtc, 'webrtc'),
          mse: bool(caps.mse, 'mse'),
          rtcVideoCodecs: list(caps.rtcVideoCodecs, 'rtcVideoCodecs', 64, x => str(x, 'codec', 120).toLowerCase()),
          playable: list(caps.playable, 'playable', 64, x => str(x, 'playable', 120)),
          screenWidth: Math.round(num(caps.screenWidth, 'screenWidth', 0, 32768)),
          screenHeight: Math.round(num(caps.screenHeight, 'screenHeight', 0, 32768)),
        },
      }
    }
    case 'rename':
      return { t: 'rename', name: cleanName(str(o.name, 'name', 400), 'Web browser') }
    case 'rtc.signal':
      return { t: 'rtc.signal', sessionId: id(o.sessionId, 'sessionId'), signal: signal(o.signal) }
    case 'rtc.state':
      return {
        t: 'rtc.state',
        sessionId: id(o.sessionId, 'sessionId'),
        state: oneOf(o.state, 'state', ['connecting', 'connected', 'disconnected', 'failed']),
      }
    case 'media.state': {
      const msg: Extract<ReceiverToServer, { t: 'media.state' }> = {
        t: 'media.state',
        sessionId: id(o.sessionId, 'sessionId'),
        state: oneOf(o.state, 'state', PLAYBACK_STATES),
        positionSec: num(o.positionSec, 'positionSec', 0, MAX_SECONDS),
        durationSec: o.durationSec == null ? null : num(o.durationSec, 'durationSec', 0, MAX_SECONDS),
      }
      if (o.error !== undefined) msg.error = cleanText(str(o.error, 'error', 1000))
      return msg
    }
    case 'volume':
      return { t: 'volume', level: num(o.level, 'level', 0, 1), muted: bool(o.muted, 'muted') }
    case 'leave':
      return { t: 'leave', sessionId: id(o.sessionId, 'sessionId') }
    case 'pong':
      return { t: 'pong' }
    default:
      return fail('t')
  }
}

const REPEAT: readonly RepeatMode[] = ['off', 'all', 'one']
const MODIFIERS = ['ctrl', 'alt', 'shift', 'meta'] as const

/** Checks type and arguments of a command sent by a phone. */
function command(v: unknown): Command {
  const o = obj(v, 'command')
  const type = str(o.type, 'command.type', 64) as CommandType
  if (!REMOTE_ALLOWED.has(type)) fail(NOT_ALLOWED)
  const receiverId = (): string => id(o.receiverId, 'receiverId')
  switch (type) {
    case 'source.select':
      return { type, source: source(o.source) }
    case 'receiver.connect':
      return o.source === undefined
        ? { type, receiverId: receiverId() }
        : { type, receiverId: receiverId(), source: source(o.source) }
    case 'receiver.disconnect':
    case 'session.pause':
    case 'session.resume':
      return { type, receiverId: receiverId() }
    case 'receiver.setVolume':
      return { type, receiverId: receiverId(), level: num(o.level, 'level', 0, 1) }
    case 'receiver.setMuted':
      return { type, receiverId: receiverId(), muted: bool(o.muted, 'muted') }
    case 'sources.refresh':
    case 'discovery.rescan':
    case 'sessions.stopAll':
    case 'media.clear':
    case 'media.pause':
    case 'media.resume':
    case 'media.stop':
    case 'media.next':
    case 'media.previous':
      return { type }
    case 'media.remove':
      return { type, itemId: id(o.itemId, 'itemId') }
    case 'media.move':
      return { type, itemId: id(o.itemId, 'itemId'), toIndex: int(o.toIndex, 'toIndex', 0, 1e6) }
    case 'media.play':
      return o.itemId === undefined ? { type } : { type, itemId: id(o.itemId, 'itemId') }
    case 'media.seek':
      return { type, positionSec: num(o.positionSec, 'positionSec', 0, MAX_SECONDS) }
    case 'media.setRepeat':
      return { type, repeat: oneOf(o.repeat, 'repeat', REPEAT) }
    case 'media.setShuffle':
      return { type, shuffle: bool(o.shuffle, 'shuffle') }
    case 'media.setSubtitle':
      return { type, subtitleId: o.subtitleId === null ? null : id(o.subtitleId, 'subtitleId') }
    case 'input.pointerMove':
    case 'input.scroll':
      return { type, dx: num(o.dx, 'dx', -5000, 5000), dy: num(o.dy, 'dy', -5000, 5000) }
    case 'input.pointerButton':
      return {
        type,
        button: oneOf(o.button, 'button', ['left', 'right', 'middle']),
        action: oneOf(o.action, 'action', ['click', 'double', 'down', 'up']),
      }
    case 'input.text':
      return { type, text: str(o.text, 'text', 2000) }
    case 'input.key': {
      const key = oneOf(o.key, 'key', REMOTE_KEYS)
      if (o.modifiers === undefined) return { type, key }
      const modifiers = list(o.modifiers, 'modifiers', 4, m => oneOf(m, 'modifier', MODIFIERS))
      return { type, key, modifiers }
    }
    default:
      return fail(NOT_ALLOWED)
  }
}

function remoteMessage(o: Fields): RemoteToServer {
  switch (o.t) {
    case 'hello': {
      const msg: Extract<RemoteToServer, { t: 'hello' }> = {
        t: 'hello',
        role: 'remote',
        v: int(o.v, 'v', 0, 1e6),
        name: cleanName(str(o.name, 'name', 400), 'Phone'),
      }
      if (o.key != null) msg.key = str(o.key, 'key', 200)
      if (o.code != null) msg.code = str(o.code, 'code', 32).replace(/[\s-]/g, '')
      return msg
    }
    case 'command':
      return { t: 'command', id: int(o.id, 'id', 0, Number.MAX_SAFE_INTEGER), command: command(o.command) }
    case 'previews':
      return { t: 'previews', sourceIds: [...new Set(list(o.sourceIds, 'sourceIds', 12, sourceId))] }
    case 'pong':
      return { t: 'pong' }
    default:
      return fail('t')
  }
}

export type Role = 'receiver' | 'remote'
export type Parsed<M> =
  | { ok: true; message: M }
  /** `commandId` is set for a malformed remote command, so that the phone gets an answer. */
  | { ok: false; reason: string; commandId?: number }

function guard<M>(text: string, read: (o: Fields) => M): Parsed<M> {
  let o: Fields | undefined
  try {
    o = obj(JSON.parse(text), 'message')
    return { ok: true, message: read(o) }
  } catch (err) {
    const reason = err instanceof Invalid ? err.message : 'not JSON'
    if (o?.t === 'command' && Number.isSafeInteger(o.id) && (o.id as number) >= 0) {
      return { ok: false, reason, commandId: o.id as number }
    }
    return { ok: false, reason }
  }
}

type Hello = Extract<ReceiverToServer, { t: 'hello' }> | Extract<RemoteToServer, { t: 'hello' }>

/** First frame of a connection: must be a hello and decides the role. */
export function parseHello(text: string): Parsed<Hello> {
  return guard(text, o => {
    if (o.t !== 'hello') return fail('expected hello')
    const role: Role = oneOf(o.role, 'role', ['receiver', 'remote'])
    return (role === 'receiver' ? receiverMessage(o) : remoteMessage(o)) as Hello
  })
}

export function parseReceiverMessage(text: string): Parsed<ReceiverToServer> {
  return guard(text, o => (o.t === 'hello' ? fail('second hello') : receiverMessage(o)))
}

export function parseRemoteMessage(text: string): Parsed<RemoteToServer> {
  return guard(text, o => (o.t === 'hello' ? fail('second hello') : remoteMessage(o)))
}
