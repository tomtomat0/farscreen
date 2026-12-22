/**
 * An AirPlay receiver with a screen, like an Apple TV 3: mirroring by the mock of
 * `test/airplay/mirror-mock.ts`, and URL playback (`/play`, `/playback-info`, ...) that really
 * fetches what it is told to play.
 *
 * `node airplay.ts --out <folder> [--port 7000] [--refuse <status>]`
 * With `--refuse` every SETUP is answered with that status: mirroring is refused, playback works.
 */
import { join } from 'node:path'
import { MirrorMock, timestampToMs } from '../../test/airplay/mirror-mock.ts'
import { decodeBplist, encodeBplist, parseTextParameters } from '../../src/main/receivers/airplay/plist.ts'
import { finish, option, outFolder, port, say, stdinEnds } from './common.ts'
import { inspect, inspectSound } from './inspect.ts'
import { Player } from './player.ts'

const out = outFolder()
const refuse = Number(option('refuse') ?? 0)
const pictures = join(out, 'mirror.h264')
const mock: any = new MirrorMock({ port, out: pictures, fairPlay: true })
const player = new Player(out, { 'User-Agent': 'AppleCoreMedia/1.0.0.12B466 (Apple TV; U; CPU OS 8_4_4 like Mac OS X; en_us)' })
const requests: string[] = []
let refused = 0
let unloaded = true
let endReported = false

const reply = (status: number, value?: Record<string, unknown>) => ({
  status,
  headers: value ? { 'Content-Type': 'application/x-apple-binary-plist' } : {},
  body: value ? encodeBplist(value as never) : Buffer.alloc(0),
})

function playbackInfo(): Record<string, unknown> {
  const play = player.current
  if (!play || unloaded) return {}
  if (play.state !== 'playing') return { readyToPlay: false }
  if (play.ended) {
    // The final position once, then nothing is loaded any more, like a real player.
    if (endReported) unloaded = true
    endReported = true
  }
  const rate = play.ended || play.paused ? 0 : 1
  return {
    position: play.positionSec, rate, readyToPlay: true, playbackLikelyToKeepUp: true,
    ...(play.durationSec === null ? {} : { duration: play.durationSec }),
  }
}

function playback(method: string, uri: string, headers: Record<string, string>, body: Buffer) {
  const [path, query = ''] = uri.split('?')
  const value = Number(new URLSearchParams(query).values().next().value)
  switch (`${method} ${path}`) {
    case 'POST /reverse':
      return { status: 101, headers: { Upgrade: 'PTTH/1.0', Connection: 'Upgrade' }, body: Buffer.alloc(0) }
    case 'POST /play': {
      const said: any = /text\/parameters/.test(headers['content-type'] ?? '') ? parseTextParameters(body.toString()) : decodeBplist(body)
      const url = String(said['Content-Location'])
      say('load', { url })
      unloaded = endReported = false
      player.load(url, Number(said['Start-Position-Seconds'] ?? 0))
      return reply(200)
    }
    case 'GET /playback-info':
      return reply(200, playbackInfo())
    case 'POST /rate':
      player.current?.pause(value === 0)
      return reply(200)
    case 'POST /scrub':
      player.current?.seek(value)
      return reply(200)
    case 'POST /stop':
      player.current?.stop()
      unloaded = true
      say('stopped')
      return reply(200)
    default:
      return null
  }
}

const mirroring = mock.answer.bind(mock)
mock.answer = async (m: { first: string; headers: Record<string, string>; body: Buffer }) => {
  const [method = '', uri = ''] = m.first.split(' ')
  requests.push(`${method} ${uri.split('?')[0]}`)
  if (method === 'SETUP' && refuse) {
    refused++
    say('refused', { status: refuse })
    return reply(refuse)
  }
  return playback(method, uri, m.headers, m.body) ?? mirroring(m)
}

await mock.start()
say('listening', { port: mock.port })
let started = false
setInterval(() => {
  if (!started && mock.pictures.length) {
    started = true
    say('mirroring', { width: mock.codecs.at(-1)?.width, height: mock.codecs.at(-1)?.height })
  }
}, 50).unref()

await stdinEnds()
const plays = await player.report()
await mock.stop()
const left = Buffer.concat(mock.audio.map((a: { pcm: Buffer }) => a.pcm))
const mono = Buffer.alloc(left.length >> 1)
for (let i = 0; i < mono.length >> 1; i++) mono.writeInt16LE(left.readInt16LE(i * 4), i * 2)
const seqs: number[] = mock.audio.map((a: { seq: number }) => a.seq)
// Arrival minus presentation time, without the sender's lead.
const lags = mock.pictures.map((p: any) => p.at - timestampToMs(p.timestamp)).filter(Number.isFinite)
// The file is written behind our back; wait until it is closed.
await new Promise(r => setTimeout(r, 300))
finish({
  errors: mock.errors, refused, requests: [...new Set(requests)], plays,
  mirror: {
    pictures: mock.pictures.length, keyFrames: mock.pictures.filter((p: any) => p.key).length,
    sizes: mock.codecs.map((c: any) => `${c.width}x${c.height}`), heartbeats: mock.heartbeats, feedbacks: mock.feedbacks,
    teardowns: mock.teardowns, timingReplies: mock.timingReplies.length,
    lagSpreadMs: lags.length ? Math.round(Math.max(...lags) - Math.min(...lags)) : null,
    inspection: mock.pictures.length ? await inspect(pictures) : null,
    sound: { packets: seqs.length, gaps: seqs.filter((q, i) => i > 0 && q !== ((seqs[i - 1]! + 1) & 0xffff)).length, syncs: mock.syncs.length, ...await inspectSound('mirror', mono, 44100) },
  },
})
