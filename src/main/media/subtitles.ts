/**
 * Subtitles: finds sidecar files next to a video (Movie.srt, Movie.en.srt, Movie.de.forced.ass…)
 * and turns SubRip, WebVTT and (basic) ASS/SSA into WebVTT, optionally shifted in time for
 * converted streams that start part-way into the file.
 */
import { readdir, stat } from 'node:fs/promises'
import { basename, dirname, extname, join } from 'node:path'
import { languageName, normalizeLanguage } from './formats.ts'

export type SubtitleFormat = 'srt' | 'vtt' | 'ass'

export interface Sidecar {
  path: string
  format: SubtitleFormat
  label: string
  language?: string
  forced?: boolean
}

const FORMATS: Record<string, SubtitleFormat> = { '.srt': 'srt', '.vtt': 'vtt', '.ass': 'ass', '.ssa': 'ass' }
const MAX_DIR_ENTRIES = 20000
const MAX_SIDECARS = 24
/** Larger "subtitle" files are certainly something else. */
export const MAX_SUBTITLE_BYTES = 10 * 1024 * 1024
const MAX_CUES = 100_000
const MAX_TIME = 100 * 3600

/** Sidecar subtitle files belonging to `mediaPath`, plain name first. */
export async function findSidecars(mediaPath: string): Promise<Sidecar[]> {
  const dir = dirname(mediaPath)
  const base = basename(mediaPath, extname(mediaPath))
  const baseLower = base.toLowerCase()
  let names: string[]
  try {
    names = (await readdir(dir)).slice(0, MAX_DIR_ENTRIES)
  } catch {
    return []
  }
  const found: Sidecar[] = []
  for (const name of names.sort()) {
    const ext = extname(name).toLowerCase()
    const format = FORMATS[ext]
    if (!format || !name.toLowerCase().startsWith(baseLower)) continue
    const middle = name.slice(base.length, name.length - ext.length)
    if (middle !== '' && !middle.startsWith('.')) continue
    const tokens = middle.split('.').filter(Boolean)
    const path = join(dir, name)
    const info = await stat(path).catch(() => null)
    if (!info?.isFile() || info.size === 0 || info.size > MAX_SUBTITLE_BYTES) continue
    let language: string | undefined
    const rest: string[] = []
    let forced = false
    for (const t of tokens) {
      const lower = t.toLowerCase()
      if (lower === 'forced') forced = true
      else if (!language && /^[a-z]{2,3}([-_][a-z0-9]{2,8})?$/i.test(t) && languageName(normalizeLanguage(t))) language = normalizeLanguage(t)
      else rest.push(t)
    }
    const named = languageName(language)
    let label = named ?? (rest.join(' ') || 'Subtitles')
    if (named && rest.length) label += ` (${rest.join(' ')})`
    if (forced) label += ' (forced)'
    found.push({ path, format, label, language, forced: forced || undefined })
    if (found.length >= MAX_SIDECARS) break
  }
  return found.sort((a, b) => a.path.length - b.path.length || a.path.localeCompare(b.path))
}

/** Decodes subtitle bytes: BOM, then strict UTF-8, then Windows-1252. */
export function decodeSubtitle(data: Buffer): string {
  if (data.length >= 3 && data[0] === 0xef && data[1] === 0xbb && data[2] === 0xbf) return data.subarray(3).toString('utf8')
  if (data.length >= 2 && data[0] === 0xff && data[1] === 0xfe) return data.subarray(2).toString('utf16le')
  if (data.length >= 2 && data[0] === 0xfe && data[1] === 0xff) {
    const copy = Buffer.from(data.subarray(2, data.length - (data.length % 2)))
    return copy.swap16().toString('utf16le')
  }
  try {
    return new TextDecoder('utf-8', { fatal: true }).decode(data)
  } catch {
    try {
      return new TextDecoder('windows-1252').decode(data)
    } catch {
      return data.toString('latin1')
    }
  }
}

export interface Cue {
  start: number
  end: number
  /** Cue settings after the timing (WebVTT only), e.g. "line:0". */
  settings?: string
  text: string
}

const TIMING = /(?:(\d{1,3}):)?(\d{1,2}):(\d{1,2})(?:[.,](\d{1,3}))?\s*-->\s*(?:(\d{1,3}):)?(\d{1,2}):(\d{1,2})(?:[.,](\d{1,3}))?(.*)$/

function seconds(h: string | undefined, m: string, s: string, frac: string | undefined): number {
  const ms = frac ? Number(frac.padEnd(3, '0')) : 0
  return Number(h ?? 0) * 3600 + Number(m) * 60 + Number(s) + ms / 1000
}

function stamp(sec: number): string {
  const total = Math.max(0, Math.round(sec * 1000))
  const h = Math.floor(total / 3_600_000)
  const m = Math.floor((total % 3_600_000) / 60_000)
  const s = Math.floor((total % 60_000) / 1000)
  const ms = total % 1000
  return `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}.${String(ms).padStart(3, '0')}`
}

/** Keeps b/i/u tags, drops everything else that looks like markup, escapes the rest for WebVTT. */
function cleanText(text: string): string {
  return text
    .replace(/\{\\[^}]*\}/g, '')
    .replace(/<\/?font[^>]*>/gi, '')
    .replace(/&(?!(?:amp|lt|gt|nbsp|lrm|rlm);)/g, '&amp;')
    .replace(/<(?!\/?[biu]>)/gi, '&lt;')
    .replace(/-->/g, '->')
    .split('\n')
    .map(l => l.trimEnd())
    .filter(l => l.trim() !== '')
    .join('\n')
}

function parseBlocks(text: string, keepSettings: boolean): Cue[] {
  const cues: Cue[] = []
  const blocks = text.replace(/\r\n?/g, '\n').split(/\n[ \t]*\n/)
  for (const block of blocks) {
    if (cues.length >= MAX_CUES) break
    const lines = block.split('\n')
    const at = lines.findIndex(l => l.includes('-->'))
    if (at < 0) continue
    const m = TIMING.exec(lines[at]!.trim())
    if (!m) continue
    const start = seconds(m[1], m[2]!, m[3]!, m[4])
    const end = seconds(m[5], m[6]!, m[7]!, m[8])
    if (!(end > start) || start > MAX_TIME) continue
    const body = cleanText(lines.slice(at + 1).join('\n'))
    if (!body) continue
    const settings = keepSettings ? m[9]!.trim() : ''
    cues.push({ start, end, text: body, ...(settings ? { settings } : {}) })
  }
  return cues
}

function assTime(t: string): number | null {
  const m = /^(\d+):(\d{1,2}):(\d{1,2})(?:[.,](\d{1,3}))?$/.exec(t.trim())
  return m ? seconds(m[1], m[2]!, m[3]!, m[4] ? m[4].padEnd(2, '0') : undefined) : null
}

function parseAss(text: string): Cue[] {
  const lines = text.replace(/\r\n?/g, '\n').split('\n')
  let inEvents = false
  let fields: string[] = []
  const cues: Cue[] = []
  for (const raw of lines) {
    const line = raw.trim()
    if (line.startsWith('[')) {
      inEvents = line.toLowerCase() === '[events]'
      continue
    }
    if (!inEvents) continue
    if (/^format\s*:/i.test(line)) {
      fields = line.slice(line.indexOf(':') + 1).split(',').map(f => f.trim().toLowerCase())
      continue
    }
    if (!/^dialogue\s*:/i.test(line) || fields.length === 0 || cues.length >= MAX_CUES) continue
    const parts = line.slice(line.indexOf(':') + 1).split(',')
    const values = [...parts.slice(0, fields.length - 1), parts.slice(fields.length - 1).join(',')]
    const get = (name: string): string => values[fields.indexOf(name)] ?? ''
    const start = assTime(get('start'))
    const end = assTime(get('end'))
    if (start === null || end === null || !(end > start) || start > MAX_TIME) continue
    const body = cleanText(get('text').replace(/\{[^}]*\}/g, '').replace(/\\[Nn]/g, '\n').replace(/\\h/g, ' '))
    if (body) cues.push({ start, end, text: body })
  }
  return cues.sort((a, b) => a.start - b.start)
}

export function parseCues(text: string, format: SubtitleFormat): Cue[] {
  const clean = text.replace(/^﻿/, '')
  if (format === 'ass') return parseAss(clean)
  if (format === 'vtt') {
    // Drop the header, STYLE and NOTE blocks: only blocks with a timing line survive anyway.
    return parseBlocks(clean.replace(/^WEBVTT[^\n]*\n/, '\n'), true)
  }
  return parseBlocks(clean, false)
}

/** Writes cues as WebVTT; `offsetSec` is subtracted and cues that end before zero are dropped. */
export function writeVtt(cues: Cue[], offsetSec = 0): string {
  const out = ['WEBVTT', '']
  for (const cue of cues) {
    const end = cue.end - offsetSec
    if (end <= 0) continue
    const start = Math.max(0, cue.start - offsetSec)
    out.push(`${stamp(start)} --> ${stamp(end)}${cue.settings ? ` ${cue.settings}` : ''}`, cue.text, '')
  }
  return out.join('\n')
}

/** Any supported subtitle document to WebVTT, shifted by `offsetSec`. */
export function toVtt(data: Buffer, format: SubtitleFormat, offsetSec = 0): string {
  return writeVtt(parseCues(decodeSubtitle(data), format), offsetSec)
}

/** Shifts a WebVTT document (as produced by ffmpeg) by `offsetSec`. */
export function shiftVtt(vtt: string, offsetSec: number): string {
  return offsetSec > 0 ? writeVtt(parseCues(vtt, 'vtt'), offsetSec) : vtt
}

/** Makes labels unique ("English", "English (2)") so a label + language pair names one track. */
export function uniqueLabels<T extends { label: string; language?: string }>(tracks: T[]): T[] {
  const seen = new Map<string, number>()
  return tracks.map(t => {
    const key = `${t.label}\u0000${t.language ?? ''}`
    const n = (seen.get(key) ?? 0) + 1
    seen.set(key, n)
    return n === 1 ? t : { ...t, label: `${t.label} (${n})` }
  })
}
