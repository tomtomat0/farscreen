/**
 * Optional ffmpeg/ffprobe: finding them, running them with time and output limits, and picking a
 * working H.264 encoder once (hardware first, software last).
 */
import { spawn } from 'node:child_process'
import type { ChildProcess } from 'node:child_process'
import { readdir, stat } from 'node:fs/promises'
import { delimiter, dirname, join } from 'node:path'
import type { Readable } from 'node:stream'

/** The part of a child process the media module uses (lets tests script ffmpeg). */
export interface ToolProcess {
  readonly stdout: Readable
  readonly stderr: Readable
  kill(): void
  /** After the process ended and its pipes closed. */
  on(event: 'close', listener: (code: number | null, signal: string | null) => void): unknown
  on(event: 'error', listener: (err: Error) => void): unknown
}

export type Spawner = (file: string, args: string[]) => ToolProcess

export const spawnTool: Spawner = (file, args) =>
  spawn(file, args, { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true, shell: false }) as ChildProcess as unknown as ToolProcess

export interface RunResult {
  code: number | null
  stdout: Buffer
  /** Last few kB of stderr. */
  stderr: string
  timedOut: boolean
  /** Spawn failed (missing file, no permission). */
  failed: boolean
}

const STDERR_TAIL = 4096

/** Runs a tool to completion. Never rejects; kills it on timeout or when stdout grows past the limit. */
export function runTool(
  spawner: Spawner, file: string, args: string[], options: { timeoutMs: number; maxStdout?: number; signal?: AbortSignal },
): Promise<RunResult> {
  return new Promise(resolve => {
    if (options.signal?.aborted) {
      resolve({ code: null, stdout: Buffer.alloc(0), stderr: '', timedOut: false, failed: true })
      return
    }
    let child: ToolProcess
    try {
      child = spawner(file, args)
    } catch {
      resolve({ code: null, stdout: Buffer.alloc(0), stderr: '', timedOut: false, failed: true })
      return
    }
    const max = options.maxStdout ?? 8 * 1024 * 1024
    const chunks: Buffer[] = []
    let size = 0
    let stderr = ''
    let timedOut = false
    let settled = false
    const onAbort = (): void => {
      kill(child)
      finish(null, true)
    }
    const finish = (code: number | null, failed: boolean): void => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      options.signal?.removeEventListener('abort', onAbort)
      resolve({ code, stdout: Buffer.concat(chunks), stderr, timedOut, failed })
    }
    const timer = setTimeout(() => {
      timedOut = true
      kill(child)
      finish(null, false)
    }, options.timeoutMs)
    child.stdout.on('data', (c: Buffer) => {
      size += c.length
      if (size > max) {
        kill(child)
        finish(null, true)
        return
      }
      chunks.push(c)
    })
    child.stderr.on('data', (c: Buffer) => {
      stderr = (stderr + c.toString('utf8')).slice(-STDERR_TAIL)
    })
    child.stdout.on('error', () => undefined)
    child.stderr.on('error', () => undefined)
    child.on('error', () => finish(null, true))
    child.on('close', code => finish(code, false))
    options.signal?.addEventListener('abort', onAbort, { once: true })
  })
}

export function kill(child: ToolProcess): void {
  try {
    child.kill()
  } catch {
    // already gone
  }
}

// ---- locating -----------------------------------------------------------------------------------

export interface ToolCandidates {
  ffmpeg: string[]
  ffprobe: string[]
}

async function isFile(path: string): Promise<boolean> {
  return (await stat(path).catch(() => null))?.isFile() === true
}

/** WinGet package folders: Packages\Gyan.FFmpeg*\ffmpeg-*\bin */
async function wingetBins(packages: string): Promise<string[]> {
  const out: string[] = []
  const entries = await readdir(packages).catch(() => [] as string[])
  for (const pkg of entries.filter(e => /^gyan\.ffmpeg/i.test(e)).slice(0, 8)) {
    const inner = await readdir(join(packages, pkg)).catch(() => [] as string[])
    for (const dir of inner.filter(e => /^ffmpeg-/i.test(e)).slice(0, 8)) out.push(join(packages, pkg, dir, 'bin'))
  }
  return out
}

/** Directories searched for ffmpeg, in order (see the research notes, section 4.1). */
export async function searchDirectories(env: NodeJS.ProcessEnv, platform: string): Promise<string[]> {
  const dirs: string[] = []
  const custom = env.FARSCREEN_FFMPEG
  if (custom) dirs.push((await isFile(custom)) ? dirname(custom) : custom)
  const pathKey = Object.keys(env).find(k => k.toLowerCase() === 'path')
  for (const d of (pathKey ? env[pathKey] ?? '' : '').split(delimiter)) if (d.trim()) dirs.push(d.trim().replace(/^"|"$/g, ''))
  if (platform === 'win32') {
    const local = env.LOCALAPPDATA
    const programFiles = env.ProgramFiles ?? env.PROGRAMFILES
    if (local) {
      dirs.push(join(local, 'Microsoft', 'WinGet', 'Links'))
      dirs.push(...(await wingetBins(join(local, 'Microsoft', 'WinGet', 'Packages'))))
    }
    if (programFiles) {
      dirs.push(join(programFiles, 'WinGet', 'Links'))
      dirs.push(...(await wingetBins(join(programFiles, 'WinGet', 'Packages'))))
      dirs.push(join(programFiles, 'ffmpeg', 'bin'))
    }
    dirs.push('C:\\ffmpeg\\bin')
    if (env.USERPROFILE) dirs.push(join(env.USERPROFILE, 'scoop', 'shims'))
    if (env.ProgramData ?? env.PROGRAMDATA) dirs.push(join((env.ProgramData ?? env.PROGRAMDATA)!, 'chocolatey', 'bin'))
  } else {
    dirs.push('/usr/local/bin', '/opt/homebrew/bin', '/usr/bin')
  }
  return [...new Set(dirs)]
}

/** Existing ffmpeg/ffprobe files, best first; ffprobe next to each ffmpeg comes first. */
export async function findCandidates(env: NodeJS.ProcessEnv = process.env, platform: string = process.platform): Promise<ToolCandidates> {
  const exe = platform === 'win32' ? '.exe' : ''
  const out: ToolCandidates = { ffmpeg: [], ffprobe: [] }
  const custom = env.FARSCREEN_FFMPEG
  if (custom && (await isFile(custom)) && /ffmpeg(\.exe)?$/i.test(custom)) out.ffmpeg.push(custom)
  for (const dir of await searchDirectories(env, platform)) {
    const ffmpeg = join(dir, `ffmpeg${exe}`)
    const ffprobe = join(dir, `ffprobe${exe}`)
    if (await isFile(ffmpeg)) out.ffmpeg.push(ffmpeg)
    if (await isFile(ffprobe)) out.ffprobe.push(ffprobe)
  }
  out.ffmpeg = [...new Set(out.ffmpeg)]
  out.ffprobe = [...new Set(out.ffprobe)]
  return out
}

export interface DetectedTools {
  ffmpegPath: string | null
  ffmpegVersion: string | null
  ffprobePath: string | null
  encoders: Set<string>
}

const VERSION_TIMEOUT_MS = 5000

async function version(spawner: Spawner, file: string, name: 'ffmpeg' | 'ffprobe', signal?: AbortSignal): Promise<string | null> {
  const r = await runTool(spawner, file, ['-hide_banner', '-version'], { timeoutMs: VERSION_TIMEOUT_MS, maxStdout: 256 * 1024, signal })
  const text = r.stdout.toString('utf8')
  if (r.code !== 0 || !text.startsWith(`${name} version `)) return null
  return text.slice(name.length + 9).split(/\s/)[0] || 'unknown'
}

export async function detectTools(spawner: Spawner, candidates: ToolCandidates, signal?: AbortSignal): Promise<DetectedTools> {
  const out: DetectedTools = { ffmpegPath: null, ffmpegVersion: null, ffprobePath: null, encoders: new Set() }
  for (const file of candidates.ffmpeg.slice(0, 6)) {
    const v = await version(spawner, file, 'ffmpeg', signal)
    if (v === null) continue
    out.ffmpegPath = file
    out.ffmpegVersion = v
    break
  }
  if (out.ffmpegPath) {
    // Prefer the ffprobe that ships with the chosen ffmpeg.
    const dir = dirname(out.ffmpegPath)
    candidates = { ...candidates, ffprobe: [...candidates.ffprobe].sort((a, b) => Number(dirname(b) === dir) - Number(dirname(a) === dir)) }
    const r = await runTool(spawner, out.ffmpegPath, ['-hide_banner', '-encoders'], { timeoutMs: VERSION_TIMEOUT_MS, maxStdout: 1024 * 1024, signal })
    if (r.code === 0) out.encoders = parseEncoders(r.stdout.toString('utf8'))
  }
  for (const file of candidates.ffprobe.slice(0, 6)) {
    if ((await version(spawner, file, 'ffprobe', signal)) === null) continue
    out.ffprobePath = file
    break
  }
  return out
}

/** Encoder names from `ffmpeg -encoders` (second column after the "------" line). */
export function parseEncoders(text: string): Set<string> {
  const out = new Set<string>()
  const lines = text.split(/\r?\n/)
  const start = lines.findIndex(l => l.trim().startsWith('------'))
  for (const line of lines.slice(start + 1)) {
    const m = /^\s*[VASFXBD.]{6}\s+(\S+)/.exec(line)
    if (m) out.add(m[1]!)
  }
  return out
}

// ---- H.264 encoders -----------------------------------------------------------------------------

export const ENCODER_ORDER = ['h264_nvenc', 'h264_qsv', 'h264_amf', 'h264_mf', 'libx264'] as const
export type H264Encoder = (typeof ENCODER_ORDER)[number]

/**
 * Video arguments for an encoder (8-bit 4:2:0 output, GOP of two seconds). The H.264 level is left
 * to the encoder: x264 picks the lowest that fits (3.1 for 720p30, 4.0 for 1080p30, 4.2 for 1080p60),
 * where a fixed 4.1 mislabelled 1080p60.
 */
export function encoderArgs(encoder: H264Encoder, fps: number): string[] {
  const gop = String(Math.max(2, Math.round((fps > 0 && fps < 200 ? fps : 30) * 2)))
  switch (encoder) {
    case 'h264_nvenc':
      return ['-c:v', 'h264_nvenc', '-preset', 'p4', '-rc', 'vbr', '-cq', '23', '-b:v', '0', '-maxrate', '8M', '-bufsize', '16M', '-profile:v', 'high', '-pix_fmt', 'yuv420p', '-g', gop]
    case 'h264_qsv':
      return ['-c:v', 'h264_qsv', '-preset', 'veryfast', '-global_quality', '23', '-look_ahead', '0', '-profile:v', 'high', '-pix_fmt', 'nv12', '-g', gop]
    case 'h264_amf':
      return ['-c:v', 'h264_amf', '-usage', 'transcoding', '-quality', 'balanced', '-rc', 'vbr_peak', '-b:v', '6M', '-maxrate', '8M', '-profile:v', 'high', '-pix_fmt', 'nv12', '-g', gop]
    case 'h264_mf':
      return ['-c:v', 'h264_mf', '-hw_encoding', '1', '-b:v', '6M', '-pix_fmt', 'nv12', '-g', gop]
    case 'libx264':
      return ['-c:v', 'libx264', '-preset', 'veryfast', '-crf', '21', '-maxrate', '8M', '-bufsize', '16M', '-pix_fmt', 'yuv420p', '-profile:v', 'high', '-g', gop, '-sc_threshold', '0']
  }
}

const ENCODER_PROBE_TIMEOUT_MS = 10_000

/**
 * Tries the listed encoders in order with a tiny synthetic encode, stopping at the first that
 * works. Resolves the encoders to use, best first: the working one, then software as the fallback.
 */
export async function probeEncoders(
  spawner: Spawner, ffmpeg: string, listed: Set<string>, timeoutMs = ENCODER_PROBE_TIMEOUT_MS, signal?: AbortSignal,
): Promise<H264Encoder[]> {
  for (const encoder of ENCODER_ORDER) {
    if (!listed.has(encoder) || signal?.aborted) continue
    const args = [
      '-hide_banner', '-loglevel', 'error', '-nostdin', '-f', 'lavfi', '-i', 'color=c=black:s=1280x720:r=30', '-frames:v', '10',
      ...encoderArgs(encoder, 30), '-f', 'null', '-',
    ]
    const r = await runTool(spawner, ffmpeg, args, { timeoutMs, maxStdout: 64 * 1024, signal })
    if (r.code === 0) return encoder === 'libx264' || !listed.has('libx264') ? [encoder] : [encoder, 'libx264']
  }
  return []
}
