/**
 * A browser on the receiver page: speaks its protocol (src/shared/web.ts) over a real WebSocket,
 * plays files itself and leaves WebRTC to the `viewer` program.
 *
 * `node browser.ts --out <folder> --connect <port of Farscreen> --viewer <viewer.exe> [--no-mkv]`
 * With `--no-mkv` it says that it cannot open Matroska files, as Safari does.
 */
import { spawn } from 'node:child_process'
import type { ChildProcess } from 'node:child_process'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { PROBES } from '../../src/main/receivers/browser/formats.ts'
import type { ReceiverToServer, ServerToReceiver } from '../../src/shared/web.ts'
import { HOST, finish, flag, option, outFolder, say, stdinEnds } from './common.ts'
import { inspect } from './inspect.ts'
import { Player } from './player.ts'

const out = outFolder()
const server = `http://${HOST}:${option('connect')}`
const viewer = option('viewer') ?? ''
const errors: string[] = []
const player = new Player(out, { 'User-Agent': 'Mozilla/5.0 Peer' })

// The pages themselves, as a browser loads them first.
const pages: Record<string, number> = {}
for (const path of ['/', '/receiver.js', '/receiver.css']) pages[path] = (await fetch(server + path)).status

const socket = new WebSocket(`${server.replace('http', 'ws')}/ws`)
const tell = (message: ReceiverToServer): void => {
  if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify(message))
}
const seen: string[] = []
let live: { child: ChildProcess; file: string; last: Record<string, unknown>; done: Promise<void> } | null = null
const lives: Array<Promise<unknown>> = []
let media = ''

function startLive(sessionId: string): void {
  stopLive()
  const file = join(out, `live-${lives.length + 1}.h264`)
  const child = spawn(viewer, [file], { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true })
  const mine = { child, file, last: {} as Record<string, unknown>, done: new Promise<void>(r => child.once('close', () => r())) }
  child.on('error', error => errors.push(`viewer: ${error}`))
  child.stdin!.on('error', () => undefined)
  createInterface({ input: child.stdout! }).on('line', line => {
    const said = JSON.parse(line)
    if (said.answer) tell({ t: 'rtc.signal', sessionId, signal: { type: 'answer', sdp: said.answer } })
    if (said.state) tell({ t: 'rtc.state', sessionId, state: said.state })
    if (said.error) errors.push(`viewer: ${said.error}`)
    if ('pictures' in said) {
      if (said.pictures && !mine.last.pictures) say('playing', { how: 'webrtc' })
      mine.last = said
    }
  })
  live = mine
  lives.push(mine.done.then(async () => ({ ...mine.last, inspection: mine.last.pictures ? await inspect(file) : null })))
}

function stopLive(): void {
  live?.child.stdin!.end()
  live = null
}

function report(state?: 'ended' | 'error' | 'idle'): void {
  const play = player.current
  if (!play || !media) return
  const now = state ?? (play.state === 'failed' ? 'error' : play.state === 'loading' ? 'loading' : play.ended ? 'ended' : play.paused ? 'paused' : 'playing')
  tell({ t: 'media.state', sessionId: media, state: now, positionSec: play.positionSec, durationSec: play.durationSec })
  if (now === 'ended') {
    media = ''
    say('finished')
  }
}
setInterval(report, 250).unref()

socket.onopen = () => tell({
  t: 'hello', role: 'receiver', v: 1, deviceId: 'peer-browser-0123456789', name: 'Peer Browser', userAgent: 'Mozilla/5.0 Peer',
  caps: { webrtc: true, mse: true, rtcVideoCodecs: ['video/h264', 'video/vp8'], playable: PROBES.filter(p => p !== 'video/x-matroska' || !flag('no-mkv')), screenWidth: 1920, screenHeight: 1080 },
})
socket.onclose = event => say('closed', { code: event.code })
socket.onmessage = event => {
  const m = JSON.parse(String(event.data)) as ServerToReceiver
  if (m.t !== 'ping') seen.push(m.t)
  switch (m.t) {
    case 'ping':
      return tell({ t: 'pong' })
    case 'welcome':
      return say('listening', { receiverId: m.receiverId })
    case 'rtc.start':
      return startLive(m.sessionId)
    case 'rtc.signal': {
      const s = m.signal
      const line = s.type === 'offer' ? { offer: s.sdp } : s.type === 'candidate' ? { candidate: s.candidate } : null
      if (line) live?.child.stdin!.write(`${JSON.stringify(line)}\n`)
      return
    }
    case 'rtc.stop':
      return stopLive()
    case 'media.load':
      stopLive()
      media = m.sessionId
      say('load', { url: m.url, mime: m.mime })
      player.load(new URL(m.url, server).href, m.startSec)
      return report()
    case 'media.play':
      return player.current?.pause(false)
    case 'media.pause':
      return player.current?.pause(true)
    case 'media.seek':
      return player.current?.seek(m.positionSec)
    case 'media.stop':
      player.current?.stop()
      media = ''
      return
    default:
  }
}

await stdinEnds()
stopLive()
finish({ errors, pages, messages: seen.filter((t, i) => t !== seen[i - 1]), lives: await Promise.all(lives), plays: await player.report() })
