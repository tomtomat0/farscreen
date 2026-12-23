/** What is in the files a peer received, judged by ffmpeg and ffprobe and not by our own code. */
import { spawn } from 'node:child_process'
import { copyFile, mkdir, writeFile } from 'node:fs/promises'
import { basename, join } from 'node:path'

export interface Pictures {
  codec: string
  width: number
  height: number
  /** Decoded pictures. */
  count: number
  /** Pictures whose strip reads as a counter of the test window (see src/bin/window.rs). */
  readable: number
  /** Different counters, and how often a counter was lower than the one before. */
  distinct: number
  backwards: number
}

export interface Sound {
  seconds: number
  /** 0..1, and the second it was at. */
  peak: number
  peakAt: number
  /** The middle second: its peak, and its frequency by its swings, null when it is silent. */
  middlePeak: number
  hz: number | null
}

export interface Inspection {
  format: string | null
  durationSec: number | null
  pictures: Pictures | null
  sound: (Sound & { codec: string; sampleRate: number; channels: number }) | null
  /** What ffmpeg complained about while it decoded, at most 5 lines. */
  complaints: string[]
}

function run(command: string, args: string[]): Promise<{ code: number | null; out: Buffer; err: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true })
    const out: Buffer[] = []
    let err = ''
    child.stdout.on('data', (d: Buffer) => out.push(d))
    child.stderr.on('data', (d: Buffer) => (err += d.toString()))
    child.on('error', reject)
    child.on('close', code => resolve({ code, out: Buffer.concat(out), err }))
  })
}

/** Has ffmpeg write each picture once, whatever its time. Before version 5.1 the option had only its old name. */
async function everyPicture(): Promise<string[]> {
  const { out } = await run('ffmpeg', ['-hide_banner', '-h', 'full'])
  return [out.includes('-fps_mode') ? '-fps_mode' : '-vsync', 'passthrough']
}

/** With FARSCREEN_PEERS_KEEP=<folder> what was received is kept there for a closer look. */
const keepAs = async (name: string): Promise<string | null> => {
  const keep = process.env.FARSCREEN_PEERS_KEEP
  if (!keep) return null
  await mkdir(keep, { recursive: true })
  return join(keep, `${process.pid}-${name}`)
}

/** Judges sound that never was a file, s16le mono at `rate`, and keeps it like one. */
export async function inspectSound(name: string, pcm: Buffer, rate: number): Promise<Sound> {
  const kept = await keepAs(`${name}-${rate}.s16le`)
  if (kept) await writeFile(kept, pcm)
  return judgeSound(pcm, rate)
}

/** Judges s16le mono at `rate`. */
function judgeSound(pcm: Buffer, rate: number): Sound {
  const n = pcm.length >> 1
  const loudest = (from: number, to: number): number => {
    let at = from
    for (let i = from; i < to; i++) if (Math.abs(pcm.readInt16LE(i * 2)) > Math.abs(pcm.readInt16LE(at * 2))) at = i
    return at
  }
  const size = (at: number): number => (n ? Math.abs(pcm.readInt16LE(at * 2)) : 0)
  const from = Math.max(0, (n >> 1) - (rate >> 1))
  const to = Math.min(n, from + rate)
  const top = loudest(0, n)
  const peak = size(loudest(from, to))
  // From below -peak/4 to above peak/4, so noise around zero does not count.
  let ups = 0
  let low = false
  for (let i = from; i < to; i++) {
    const value = pcm.readInt16LE(i * 2) * 4
    if (value < -peak) low = true
    else if (low && value > peak) {
      low = false
      ups++
    }
  }
  const hz = peak < 8 ? null : (ups * rate) / (to - from)
  return { seconds: n / rate, peak: size(top) / 32768, peakAt: top / rate, middlePeak: peak / 32768, hz }
}

/** The counter in a strip of 32 grey values, or null when it is damaged. */
function counter(strip: Buffer): number | null {
  let code = 0
  for (const value of strip) code = code * 2 + (value > 127 ? 1 : 0)
  const [high, low] = [Math.floor(code / 65536), code % 65536]
  return high === (~low & 0xffff) ? high : null
}

export async function probe(file: string): Promise<{ format: any; streams: any[] }> {
  const { out } = await run('ffprobe', ['-v', 'error', '-show_streams', '-show_format', '-of', 'json', file])
  const said = JSON.parse(out.toString() || '{}')
  return { format: said.format ?? null, streams: said.streams ?? [] }
}

export async function inspect(file: string): Promise<Inspection> {
  const kept = await keepAs(basename(file))
  if (kept) await copyFile(file, kept)
  const { format, streams } = await probe(file)
  const complaints: string[] = []
  const decode = async (...args: string[]): Promise<Buffer> => {
    const { out, err } = await run('ffmpeg', ['-hide_banner', '-nostdin', '-v', 'error', '-i', file, ...args, 'pipe:1'])
    complaints.push(...err.split(/\r?\n/).filter(Boolean))
    return out
  }
  const video = streams.find(s => s.codec_type === 'video')
  const audio = streams.find(s => s.codec_type === 'audio')
  let pictures: Pictures | null = null
  if (video) {
    const strips = await decode(
      '-map', '0:v:0', '-vf', 'crop=iw:trunc(ih/18/2)*2:0:0,scale=32:1:flags=area,format=gray', ...await everyPicture(), '-f', 'rawvideo',
    )
    const seen: number[] = []
    for (let at = 0; at + 32 <= strips.length; at += 32) {
      const c = counter(strips.subarray(at, at + 32))
      if (c !== null) seen.push(c)
    }
    pictures = {
      codec: video.codec_name, width: video.width, height: video.height, count: strips.length / 32,
      readable: seen.length, distinct: new Set(seen).size, backwards: seen.filter((c, i) => i > 0 && c < seen[i - 1]!).length,
    }
  }
  let sound: Inspection['sound'] = null
  if (audio) {
    const pcm = await decode('-map', '0:a:0', '-ac', '1', '-ar', '16000', '-f', 's16le')
    sound = { ...judgeSound(pcm, 16000), codec: audio.codec_name, sampleRate: Number(audio.sample_rate), channels: audio.channels }
  }
  return {
    format: format?.format_name ?? null, durationSec: format?.duration ? Number(format.duration) : null, pictures, sound,
    complaints: complaints.slice(0, 5),
  }
}
