/**
 * The media library: the queue of files (persisted across restarts as paths), probing, subtitles,
 * cover art, and deciding per receiver how a file is delivered (as it is, converted by ffmpeg
 * while it plays, or played by the capture engine and sent as a live source).
 */
import type { IncomingMessage, ServerResponse } from 'node:http'
import { readdir, stat } from 'node:fs/promises'
import { basename, dirname, extname, isAbsolute, join } from 'node:path'
import { dlnaContentFeatures } from '../core/dlna-features.ts'
import { Emitter } from '../core/emitter.ts'
import { randomId } from '../core/ids.ts'
import type {
  Disposable, LoadRequest, LoadSubtitle, Logger, MediaLibrary, MediaLibraryEvents, MediaSupport, PreparedMedia, ReceiverDriver,
} from '../core/types.ts'
import type { BaseDeps, CreateMediaLibrary } from '../core/wiring.ts'
import type { HttpService } from '../core/types.ts'
import { FarscreenError, errorMessage } from '../../shared/model.ts'
import type { MediaItem, Receiver, RepeatMode, SubtitleTrack, ToolsInfo } from '../../shared/model.ts'
import { ConvertedStream, ffmpegArgs, planConversion } from './convert.ts'
import type { ProbeInfo, SubtitleStream } from './formats.ts'
import { EXTENSIONS, chromiumCanPlay, emptyInfo, extensionOf, languageName } from './formats.ts'
import { applyFfprobe, displayTitle, probeHeaders, runFfprobe } from './probe.ts'
import { PlayOrder } from './queue.ts'
import { FileSource } from './source.ts'
import { HLS_MIME, HlsConversion, cleanStaleConversions, convertRoot } from './convert-hls.ts'
import { MAX_SUBTITLE_BYTES, findSidecars, shiftVtt, toVtt, uniqueLabels } from './subtitles.ts'
import type { Sidecar } from './subtitles.ts'
import { detectTools, findCandidates, probeEncoders, runTool, spawnTool } from './tools.ts'
import type { DetectedTools, H264Encoder, Spawner, ToolCandidates } from './tools.ts'

const QUEUE_KEY = 'media.queue'
const MAX_QUEUE = 5000
const MAX_ADD = 1000
const MAX_PATH = 32767
const PROBE_CONCURRENCY = 3
const MAX_ART_BYTES = 4 * 1024 * 1024
const SUB_EXTRACT_TIMEOUT_MS = 120_000
const MAX_EXTRACTED_SUB = 20 * 1024 * 1024
/** Longest a delivery waits for the one-time encoder probe. */
const ENCODER_WAIT_MS = 12_000
const ART_NAMES = ['cover', 'folder', 'front', 'albumart', 'album']
const ART_EXTS: Record<string, string> = { '.jpg': 'image/jpeg', '.jpeg': 'image/jpeg', '.png': 'image/png' }
export const FFMPEG_HINT = 'Install ffmpeg (for example with "winget install --id Gyan.FFmpeg -e") so Farscreen can convert it while it plays.'

interface Entry {
  item: MediaItem
  info: ProbeInfo
  sidecars: Sidecar[]
  /** Picture file next to the media (cover.jpg, <name>.jpg). */
  art?: string
}

interface Probed {
  entry?: Omit<Entry, 'item'> & { path: string; size: number }
  error?: string
}

export interface LibraryOptions {
  spawner?: Spawner
  /** Where ffmpeg/ffprobe may be (default: PATH, WinGet and common folders). */
  candidates?: () => Promise<ToolCandidates>
  random?: (max: number) => number
  firstByteTimeoutMs?: number
  encoderProbeTimeoutMs?: number
  /** Parent folder of the temporary files of conversions that need byte ranges (default: tmpdir). */
  convertRoot?: string
}

type LibraryDeps = BaseDeps & { http: HttpService }

export class Library extends Emitter<MediaLibraryEvents> implements MediaLibrary {
  private readonly deps: LibraryDeps
  private readonly log: Logger
  private readonly opts: LibraryOptions
  private readonly spawner: Spawner
  private readonly entries = new Map<string, Entry>()
  private list: MediaItem[] = []
  private readonly order: PlayOrder
  private subtitle: string | null = null
  private toolsInfo: ToolsInfo = { ffmpegPath: null, ffmpegVersion: null, ffprobePath: null }
  private detected: DetectedTools | null = null
  private detecting: Promise<ToolsInfo> | null = null
  private encoderList: Promise<H264Encoder[]> | null = null
  private readonly brokenEncoders = new Set<string>()
  private restoring: Promise<void> | null = null
  /** The saved queue is only overwritten once it has been read back. */
  private restoreDone = false
  private readonly prepared = new Set<Disposable>()
  private readonly abort = new AbortController()
  private disposed = false

  constructor(deps: LibraryDeps, opts: LibraryOptions = {}) {
    super()
    this.deps = deps
    this.log = deps.log.child('media')
    this.opts = opts
    this.spawner = opts.spawner ?? spawnTool
    this.order = new PlayOrder(opts.random)
    deps.state.provide('tools', () => this.tools)
    this.registerCommands()
    // Conversions of an earlier run that ended without cleaning up (crash, power loss).
    const root = opts.convertRoot ?? convertRoot()
    setTimeout(() => {
      const removed = cleanStaleConversions(root)
      if (removed > 0) this.log.info(`removed ${removed} leftover conversion folder(s)`)
    }, 0).unref()
  }

  // ---- state ------------------------------------------------------------------------------------

  get items(): MediaItem[] {
    return this.list
  }
  get currentId(): string | null {
    return this.order.current
  }
  get repeat(): RepeatMode {
    return this.order.repeat
  }
  get shuffle(): boolean {
    return this.order.shuffle
  }
  get subtitleId(): string | null {
    return this.subtitle
  }
  get tools(): ToolsInfo {
    return this.toolsInfo
  }

  get(itemId: string): MediaItem | undefined {
    return this.entries.get(itemId)?.item
  }

  private changed(): void {
    this.list = this.order.ids.map(id => this.entries.get(id)!.item)
    this.save()
    this.emit('change')
  }

  private save(): void {
    if (!this.restoreDone || this.disposed) return
    this.deps.store.setValue(QUEUE_KEY, {
      version: 1,
      paths: this.list.map(i => i.path),
      repeat: this.order.repeat,
      shuffle: this.order.shuffle,
    })
  }

  // ---- queue ------------------------------------------------------------------------------------

  async add(paths: string[]): Promise<MediaItem[]> {
    // The saved queue comes first: start detection (which restores it) if nobody did yet.
    if (!this.restoring && !this.disposed) await this.refreshTools().catch(() => undefined)
    await this.ready()
    const all: unknown[] = Array.isArray(paths) ? paths : []
    const list = all.slice(0, MAX_ADD)
    const results = await this.probeAll(list)
    for (const extra of all.slice(MAX_ADD)) {
      list.push(extra)
      results.push({ error: `Only ${MAX_ADD} files can be added at once.` })
    }
    if (this.disposed) return results.map((r, i) => failedItem(list[i], 'Farscreen is closing.'))
    const out: MediaItem[] = []
    const added: string[] = []
    results.forEach((r, i) => {
      if (!r.entry) return void out.push(failedItem(list[i], r.error ?? 'This file cannot be added.'))
      if (this.entries.size >= MAX_QUEUE) return void out.push(failedItem(list[i], 'The queue is full. Remove some files first.'))
      const item = this.store(r.entry)
      added.push(item.id)
      out.push(item)
    })
    if (added.length > 0) {
      this.order.add(added)
      this.changed()
    }
    return out
  }

  private store(p: NonNullable<Probed['entry']>): MediaItem {
    const id = randomId(9)
    const entry: Entry = { info: p.info, sidecars: p.sidecars, art: p.art, item: null as unknown as MediaItem }
    entry.item = this.buildItem(id, p.path, p.size, entry)
    this.entries.set(id, entry)
    return entry.item
  }

  remove(itemId: string): void {
    if (!this.entries.has(itemId)) return
    if (this.subtitle && this.trackOwner(this.subtitle) === itemId) this.subtitle = null
    this.order.remove(itemId)
    this.entries.delete(itemId)
    this.changed()
  }

  clear(): void {
    if (this.entries.size === 0 && this.order.current === null) return
    this.order.clear()
    this.entries.clear()
    this.subtitle = null
    this.changed()
  }

  move(itemId: string, toIndex: number): void {
    if (!Number.isFinite(toIndex)) return
    if (this.order.move(itemId, toIndex)) this.changed()
  }

  setCurrent(itemId: string | null): void {
    const id = itemId !== null && this.entries.has(itemId) ? itemId : null
    if (id === this.order.current) return
    const previous = this.subtitle ? this.track(this.subtitle) : undefined
    this.order.setCurrent(id)
    // Keep the subtitle language the user picked when the next file has it.
    if (id && this.subtitle && this.trackOwner(this.subtitle) !== id) {
      const next = previous?.language ? this.entries.get(id)!.item.subtitles.find(t => t.language === previous.language) : undefined
      this.subtitle = next?.id ?? null
    }
    this.emit('change')
  }

  setRepeat(repeat: RepeatMode): void {
    if (repeat !== 'off' && repeat !== 'all' && repeat !== 'one') return
    if (repeat === this.order.repeat) return
    this.order.repeat = repeat
    this.changed()
  }

  setShuffle(shuffle: boolean): void {
    if (shuffle === this.order.shuffle) return
    this.order.setShuffle(shuffle === true)
    this.changed()
  }

  setSubtitle(subtitleId: string | null): void {
    const id = subtitleId === null ? null : this.trackOwner(subtitleId) ? subtitleId : this.subtitle
    if (id === this.subtitle) return
    this.subtitle = id
    this.emit('change')
  }

  nextItem(manual: boolean): MediaItem | null {
    const id = this.order.next(manual, x => this.playable(x))
    return id ? this.get(id) ?? null : null
  }

  previousItem(): MediaItem | null {
    const id = this.order.previous(x => this.playable(x))
    return id ? this.get(id) ?? null : null
  }

  private playable(id: string): boolean {
    const e = this.entries.get(id)
    return !!e && !e.item.error
  }

  private trackOwner(subtitleId: string): string | null {
    const owner = subtitleId.split('.')[0]!
    return this.entries.get(owner)?.item.subtitles.some(t => t.id === subtitleId) ? owner : null
  }

  private track(subtitleId: string): SubtitleTrack | undefined {
    const owner = this.trackOwner(subtitleId)
    return owner ? this.entries.get(owner)!.item.subtitles.find(t => t.id === subtitleId) : undefined
  }

  // ---- probing ----------------------------------------------------------------------------------

  private async probeAll(paths: unknown[]): Promise<Probed[]> {
    const out: Probed[] = new Array(paths.length)
    let next = 0
    const worker = async (): Promise<void> => {
      while (next < paths.length && !this.disposed) {
        const i = next++
        out[i] = await this.probe(paths[i]).catch(err => ({ error: errorMessage(err) }))
      }
    }
    await Promise.all(Array.from({ length: Math.min(PROBE_CONCURRENCY, paths.length) }, worker))
    for (let i = 0; i < out.length; i++) out[i] ??= { error: 'Farscreen is closing.' }
    return out
  }

  private async probe(path: unknown): Promise<Probed> {
    if (typeof path !== 'string' || path.length === 0 || path.length > MAX_PATH || path.includes('\0')) {
      return { error: 'That is not a valid file name.' }
    }
    const name = basename(path)
    if (!isAbsolute(path)) return { error: `"${name}" is not a file on this computer.` }
    const info = await stat(path).catch(() => null)
    if (!info) return { error: `"${name}" could not be found.` }
    if (info.isDirectory()) return { error: `"${name}" is a folder. Add the files inside it instead.` }
    if (!info.isFile()) return { error: `"${name}" is not a regular file.` }
    let probe: ProbeInfo | null = null
    let headerError: unknown = null
    const src = await FileSource.open(path).catch(() => null)
    if (!src) return { error: `"${name}" could not be opened. It may be in use or protected.` }
    try {
      probe = await probeHeaders(src, path)
    } catch (err) {
      headerError = err
    } finally {
      await src.close()
    }
    const byExt = EXTENSIONS[extensionOf(path)]
    const ffprobe = this.detected?.ffprobePath
    const rescue = !probe && headerError instanceof FarscreenError && headerError.code === 'invalid' && !!byExt && info.size > 0
    if (ffprobe && (probe ? probe.kind !== 'image' : rescue)) {
      const json = await runFfprobe(this.spawner, ffprobe, path, this.abort.signal)
      if (json) {
        const merged = applyFfprobe(probe ?? emptyInfo(byExt!.container, byExt!.kind, byExt!.mime), json)
        if (probe || merged.video || merged.audio.length > 0) probe = merged
      } else if (probe) {
        this.log.debug(`ffprobe could not read ${name}; using the file headers`)
      }
    }
    if (!probe) return { error: headerError ? errorMessage(headerError) : `"${name}" could not be read.` }
    const sidecars = probe.kind === 'video' ? await findSidecars(path) : []
    const art = probe.kind === 'image' ? undefined : await findArt(path, probe.kind === 'audio')
    return { entry: { path, size: info.size, info: probe, sidecars, art } }
  }

  private buildItem(id: string, path: string, size: number, e: Omit<Entry, 'item'>): MediaItem {
    const { info } = e
    const embedded = this.toolsInfo.ffmpegPath ? textSubtitles(info) : []
    const tracks: SubtitleTrack[] = info.kind !== 'video' ? [] : uniqueLabels([
      ...e.sidecars.map((s, i): SubtitleTrack => ({ id: `${id}.s${i}`, label: s.label, ...(s.language ? { language: s.language } : {}), origin: 'sidecar' })),
      ...embedded.map((s, i): SubtitleTrack => ({ id: `${id}.e${i}`, label: embeddedLabel(s, i), ...(s.language ? { language: s.language } : {}), origin: 'embedded' })),
    ])
    const audio = info.audio[0]
    const item: MediaItem = {
      id, path, name: basename(path), title: displayTitle(info, path), kind: info.kind, sizeBytes: size, mime: info.mime,
      subtitles: tracks,
    }
    if (info.durationSec) item.durationSec = Math.round(info.durationSec * 1000) / 1000
    if (info.video?.width && info.video.height) {
      item.width = info.video.width
      item.height = info.video.height
    }
    if (info.kind === 'video' && info.video?.codec) item.videoCodec = info.video.codec
    if (audio?.codec) item.audioCodec = audio.codec
    if (audio?.channels) item.audioChannels = audio.channels
    if (info.audio.length > 0) {
      item.audioTracks = info.audio.slice(0, 32).map((a, index) => ({
        index, codec: a.codec ?? 'unknown', channels: a.channels ?? 0,
        ...(a.language ? { language: a.language } : {}), ...(a.title ? { title: a.title } : {}),
      }))
    }
    return item
  }

  /** Rebuilds the public items (embedded subtitles depend on ffmpeg being present). */
  private rebuildItems(): void {
    for (const [id, e] of this.entries) e.item = this.buildItem(id, e.item.path, e.item.sizeBytes, e)
    if (this.subtitle && !this.trackOwner(this.subtitle)) this.subtitle = null
    if (this.entries.size > 0) this.changed()
  }

  // ---- tools ------------------------------------------------------------------------------------

  refreshTools(): Promise<ToolsInfo> {
    if (this.disposed) return Promise.resolve(this.toolsInfo)
    this.detecting ??= (async () => {
      try {
        const candidates = await (this.opts.candidates ?? (() => findCandidates()))()
        const found = await detectTools(this.spawner, candidates, this.abort.signal)
        if (this.disposed) return this.toolsInfo
        const before = this.toolsInfo
        this.detected = found
        this.toolsInfo = { ffmpegPath: found.ffmpegPath, ffmpegVersion: found.ffmpegVersion, ffprobePath: found.ffprobePath }
        if (before.ffmpegPath !== found.ffmpegPath) {
          this.encoderList = null
          this.brokenEncoders.clear()
          if (found.ffmpegPath) this.log.info(`ffmpeg ${found.ffmpegVersion ?? ''} found`)
          else if (before.ffmpegPath) this.log.info('ffmpeg is no longer available')
          this.rebuildItems()
        }
        if (found.ffmpegPath) void this.encoders()
        this.deps.state.invalidate()
      } catch (err) {
        this.log.warn(`looking for ffmpeg failed: ${errorMessage(err)}`)
      }
      this.restoring ??= this.restore().catch(err => this.log.warn(`the saved queue could not be restored: ${errorMessage(err)}`))
      return this.toolsInfo
    })().finally(() => {
      this.detecting = null
    })
    return this.detecting
  }

  /** Waits for tool detection and the queue restore that are already under way. */
  private async ready(): Promise<void> {
    await this.detecting?.catch(() => undefined)
    await this.restoring?.catch(() => undefined)
  }

  /** H.264 encoders that work here, best first (probed once per ffmpeg). */
  private encoders(): Promise<H264Encoder[]> {
    const ffmpeg = this.detected?.ffmpegPath
    if (!ffmpeg || !this.detected) return Promise.resolve([])
    this.encoderList ??= probeEncoders(this.spawner, ffmpeg, this.detected.encoders, this.opts.encoderProbeTimeoutMs, this.abort.signal).then(list => {
      this.log.info(list.length ? `video encoder: ${list[0]}` : 'ffmpeg has no working H.264 encoder')
      return list
    })
    return this.encoderList.then(list => list.filter(e => !this.brokenEncoders.has(e)))
  }

  /** Encoders, without waiting longer than a receiver would: software when the probe is still busy. */
  private async encodersSoon(): Promise<H264Encoder[]> {
    let timer: ReturnType<typeof setTimeout> | undefined
    const fallback = new Promise<H264Encoder[]>(resolve => {
      timer = setTimeout(() => resolve(this.detected?.encoders.has('libx264') ? ['libx264'] : []), ENCODER_WAIT_MS)
    })
    try {
      return await Promise.race([this.encoders(), fallback])
    } finally {
      clearTimeout(timer)
    }
  }

  // ---- persistence ------------------------------------------------------------------------------

  private async restore(): Promise<void> {
    try {
      const saved = this.deps.store.getValue<unknown>(QUEUE_KEY, null)
      if (!saved || typeof saved !== 'object') return
      const s = saved as { paths?: unknown; repeat?: unknown; shuffle?: unknown }
      const paths = (Array.isArray(s.paths) ? s.paths : []).filter((p): p is string => typeof p === 'string' && isAbsolute(p)).slice(0, MAX_QUEUE)
      const results = await this.probeAll(paths)
      if (this.disposed) return
      const ids: string[] = []
      for (const r of results) if (r.entry && this.entries.size < MAX_QUEUE) ids.push(this.store(r.entry).id)
      this.order.add(ids)
      if (s.repeat === 'all' || s.repeat === 'one') this.order.repeat = s.repeat
      if (s.shuffle === true) this.order.setShuffle(true)
      const dropped = paths.length - ids.length
      if (paths.length) this.log.info(`queue restored: ${ids.length} files${dropped ? `, ${dropped} no longer available` : ''}`)
    } finally {
      this.restoreDone = true
    }
    this.changed()
  }

  // ---- delivery ---------------------------------------------------------------------------------

  async prepare(item: MediaItem, receiver: Receiver, driver: ReceiverDriver, startSec: number): Promise<PreparedMedia> {
    if (this.disposed) return { mode: 'unsupported', reason: 'Farscreen is closing.' }
    await this.detecting?.catch(() => undefined)
    const start = Number.isFinite(startSec) && startSec > 0 ? startSec : 0
    const entry = this.entries.get(item.id)
    const info = entry?.info ?? infoFromItem(item)
    const file = await stat(item.path).catch(() => null)
    if (!file?.isFile()) return { mode: 'unsupported', reason: `"${item.title}" is no longer available on this computer.` }
    let support: MediaSupport
    try {
      support = driver.mediaSupport(receiver, item)
    } catch (err) {
      this.log.warn(`could not check what ${receiver.name} plays: ${errorMessage(err)}`)
      return { mode: 'unsupported', reason: `${receiver.name} cannot play this file.` }
    }
    if (support.mode === 'unsupported') return support
    if (support.mode === 'direct') return this.direct(item, entry, receiver, support.mime, start)
    // Real-time sinks (AirPlay speakers) never load a URL: the file is played here and sent live.
    if (support.mode === 'live') {
      if (item.kind === 'image') return { mode: 'unsupported', reason: support.reason }
      return this.recapture(item, info, receiver, driver, support.reason, start)
    }
    if (item.kind === 'image') return { mode: 'unsupported', reason: support.reason }

    const settings = this.deps.store.settings
    if (this.toolsInfo.ffmpegPath && settings.convertUnsupportedMedia) {
      const plan = planConversion(info, support.target, settings.surroundPassthrough)
      const encoders = plan.encodeVideo ? await this.encodersSoon() : []
      if (!plan.encodeVideo || encoders.length > 0) return this.converted(item, entry, info, receiver, plan, encoders, start)
    }
    return this.recapture(item, info, receiver, driver, support.reason, start)
  }

  /** Why ffmpeg cannot help right now (null when it can). */
  private async converterProblem(encodeVideo: boolean): Promise<string | null> {
    if (!this.toolsInfo.ffmpegPath) return FFMPEG_HINT
    if (!this.deps.store.settings.convertUnsupportedMedia) {
      return 'Turn on "Convert files a device cannot play" in Settings so Farscreen can convert it with ffmpeg.'
    }
    if (encodeVideo && (await this.encodersSoon()).length === 0) return 'The ffmpeg on this computer cannot encode H.264 video.'
    return null
  }

  private keep<T extends Disposable>(resource: T, list: Disposable[]): T {
    list.push(resource)
    return resource
  }

  /** Bundles resources into one idempotent dispose that the library can also call on quit. */
  private handle(resources: Disposable[]): () => void {
    let done = false
    const handle: Disposable = {
      dispose: () => {
        if (done) return
        done = true
        this.prepared.delete(handle)
        for (const r of resources.splice(0)) {
          try {
            r.dispose()
          } catch (err) {
            this.log.debug(`release failed: ${errorMessage(err)}`)
          }
        }
      },
    }
    this.prepared.add(handle)
    return () => handle.dispose()
  }

  private async direct(item: MediaItem, entry: Entry | undefined, receiver: Receiver, mime: string, startSec: number): Promise<PreparedMedia> {
    const { http } = this.deps
    const host = receiver.host || null
    const resources: Disposable[] = []
    const dispose = this.handle(resources)
    try {
      const subs = entry && item.kind === 'video' && showsSubtitles(receiver) ? await this.publishSubtitles(entry, item, host, 0, resources) : null
      const image = item.kind === 'image'
      const headers: Record<string, string> = {}
      if (receiver.family === 'dlna') {
        headers['contentFeatures.dlna.org'] = dlnaContentFeatures({ seekable: true, live: false, image })
        headers['transferMode.dlna.org'] = image ? 'Interactive' : 'Streaming'
        const active = subs && subs.active !== null ? subs.list[subs.active] : undefined
        if (active) headers['CaptionInfo.sec'] = active.url
      }
      const file = this.keep(http.publishFile(item.path, { mime, name: item.name, headers }), resources)
      const artUrl = image ? undefined : await this.publishArt(entry, host, resources)
      const request: LoadRequest = {
        url: file.urlFor(host), mime, kind: item.kind, live: false, title: item.title, seekable: true, sizeBytes: item.sizeBytes,
        ...(item.durationSec ? { durationSec: item.durationSec } : {}),
        ...(image ? {} : { startSec }),
        ...(subs && subs.list.length ? { subtitles: subs.list, activeSubtitle: subs.active } : {}),
        ...(artUrl ? { artUrl } : {}),
        ...(item.width && item.height ? { width: item.width, height: item.height } : {}),
      }
      return { mode: 'url', request, converted: false, dispose }
    } catch (err) {
      dispose()
      throw err
    }
  }

  private async converted(
    item: MediaItem, entry: Entry | undefined, info: ProbeInfo, receiver: Receiver,
    plan: ReturnType<typeof planConversion>, encoders: H264Encoder[], startSec: number,
  ): Promise<PreparedMedia> {
    const { http } = this.deps
    const host = receiver.host || null
    const resources: Disposable[] = []
    const dispose = this.handle(resources)
    try {
      const ffmpeg = this.toolsInfo.ffmpegPath!
      const headers: Record<string, string> = {}
      if (receiver.family === 'dlna') {
        headers['contentFeatures.dlna.org'] = dlnaContentFeatures({ seekable: false, live: false, converted: true })
        headers['transferMode.dlna.org'] = 'Streaming'
      }
      const prefix = `/media/${randomId(18)}/`
      const ext = plan.target.container === 'mp3' ? 'mp3' : plan.target.container === 'mpegts' ? 'ts' : 'mp4'
      const encoderList = (): Array<H264Encoder | null> => (plan.encodeVideo ? encoders.filter(e => !this.brokenEncoders.has(e)) : [null])
      let url: string
      let mime = plan.mime
      if (plan.target.needsRanges) {
        // Receivers that read with byte ranges get HLS written to files (see convert-hls.ts).
        const hls = this.keep(new HlsConversion({
          log: this.log, spawner: this.spawner, ffmpeg, prefix, host,
          args: (encoder, output) => ffmpegArgs(item.path, info, plan, startSec, encoder, output),
          encoders: encoderList,
          encoderFailed: e => this.brokenEncoders.add(e),
          segments: plan.target.container === 'mpegts' ? 'mpegts' : 'fmp4',
          firstSegmentTimeoutMs: this.opts.firstByteTimeoutMs ?? 30_000,
          publish: (path, type, name) => http.publishFile(path, { mime: type, name, headers }),
          route: (p, h) => http.route(p, (req, res) => h(req, res)),
          ...(this.opts.convertRoot ? { root: this.opts.convertRoot } : {}),
        }), resources)
        url = `${http.baseUrlFor(host)}${hls.path}index.m3u8`
        mime = HLS_MIME
      } else {
        const stream = this.keep(new ConvertedStream({
          log: this.log, spawner: this.spawner, ffmpeg, mime: plan.mime, headers, prefix,
          args: encoder => ffmpegArgs(item.path, info, plan, startSec, encoder),
          encoders: encoderList,
          encoderFailed: e => this.brokenEncoders.add(e),
          firstByteTimeoutMs: this.opts.firstByteTimeoutMs ?? 30_000,
          route: (p, h) => http.route(p, (req, res) => h(req, res)),
        }), resources)
        url = `${http.baseUrlFor(host)}${stream.path}stream.${ext}`
      }
      const subs = entry && item.kind === 'video' && plan.hasVideo && showsSubtitles(receiver) ? await this.publishSubtitles(entry, item, host, startSec, resources) : null
      const artUrl = await this.publishArt(entry, host, resources)
      const remaining = item.durationSec ? Math.max(0, item.durationSec - startSec) : undefined
      const scaled = plan.encodeVideo && plan.maxHeight > 0 && (item.height ?? 0) > plan.maxHeight
      const request: LoadRequest = {
        url, mime, kind: plan.hasVideo ? 'video' : 'audio',
        live: false, title: item.title, seekable: false,
        ...(remaining ? { durationSec: remaining } : {}),
        ...(subs && subs.list.length ? { subtitles: subs.list, activeSubtitle: subs.active } : {}),
        ...(artUrl ? { artUrl } : {}),
        ...(plan.hasVideo && item.width && item.height && !scaled ? { width: item.width, height: item.height } : {}),
      }
      this.log.info(`converting "${item.name}" for ${receiver.name} (${plan.target.container}, video ${plan.encodeVideo ? 'encoded' : plan.hasVideo ? 'copied' : 'none'}, audio ${plan.audio})`)
      return { mode: 'url', request, converted: true, dispose }
    } catch (err) {
      dispose()
      throw err
    }
  }

  /**
   * The engine plays the file and sends it live. Files Chromium cannot decode are converted by
   * ffmpeg on the way into the engine (H.264/AAC fragmented MP4 on loopback, starting at `startSec`).
   */
  private async recapture(
    item: MediaItem, info: ProbeInfo, receiver: Receiver, driver: ReceiverDriver, reason: string, startSec: number,
  ): Promise<PreparedMedia> {
    const hasVideo = info.kind === 'video' && !!info.video
    let formats: unknown[] = []
    try {
      formats = driver.liveFormats(receiver, { video: hasVideo, audio: info.audio.length > 0 })
    } catch {
      formats = []
    }
    if (formats.length === 0) {
      const problem = await this.converterProblem(false)
      return { mode: 'unsupported', reason: problem ? `${reason} ${problem}` : reason }
    }
    if (chromiumCanPlay(info, this.deps.app.platform)) {
      const resources: Disposable[] = []
      const dispose = this.handle(resources)
      const mime = info.container === 'mov' ? 'video/mp4' : item.mime
      const file = this.keep(this.deps.http.publishFile(item.path, { mime, name: item.name }), resources)
      this.log.info(`"${item.name}" is played by Farscreen and sent live to ${receiver.name}`)
      return { mode: 'recapture', playerUrl: file.urlFor(null), hasVideo, dispose }
    }
    const target = { container: 'mp4', videoCodec: hasVideo ? 'h264' : null, audioCodec: 'aac', maxAudioChannels: 2, maxHeight: 1080 } as const
    const plan = planConversion(info, target, false)
    const problem = await this.converterProblem(plan.encodeVideo)
    if (problem) return { mode: 'unsupported', reason: `${reason} ${problem}` }
    const encoders = plan.encodeVideo ? await this.encodersSoon() : []
    const resources: Disposable[] = []
    const dispose = this.handle(resources)
    const stream = this.keep(new ConvertedStream({
      log: this.log, spawner: this.spawner, ffmpeg: this.toolsInfo.ffmpegPath!, mime: plan.mime, headers: {}, prefix: `/media/${randomId(18)}/`,
      args: encoder => ffmpegArgs(item.path, info, plan, startSec, encoder),
      encoders: () => (plan.encodeVideo ? encoders.filter(e => !this.brokenEncoders.has(e)) : [null]),
      encoderFailed: e => this.brokenEncoders.add(e),
      firstByteTimeoutMs: this.opts.firstByteTimeoutMs ?? 30_000,
      route: (p, h) => this.deps.http.route(p, (req, res) => h(req, res)),
    }), resources)
    this.log.info(`"${item.name}" is converted, played by Farscreen and sent live to ${receiver.name}`)
    return {
      mode: 'recapture', playerUrl: `${this.deps.http.baseUrlFor(null)}${stream.path}stream.mp4`, hasVideo: plan.hasVideo, offsetSec: startSec, dispose,
    }
  }

  // ---- subtitles and art ------------------------------------------------------------------------

  /** Publishes every subtitle track of `item` as WebVTT, shifted by `offsetSec` for converted streams. */
  private async publishSubtitles(
    entry: Entry, item: MediaItem, host: string | null, offsetSec: number, resources: Disposable[],
  ): Promise<{ list: LoadSubtitle[]; active: number | null }> {
    const list: LoadSubtitle[] = []
    let active: number | null = null
    const embedded = textSubtitles(entry.info)
    for (const track of item.subtitles) {
      const kind = track.id.slice(item.id.length + 1)
      const n = Number(kind.slice(1))
      let url: string | null = null
      if (kind.startsWith('s')) {
        const sidecar = entry.sidecars[n]
        if (!sidecar) continue
        const vtt = await readSidecar(sidecar, offsetSec).catch(err => {
          this.log.warn(`subtitle file could not be read: ${errorMessage(err)}`)
          return null
        })
        if (vtt === null) continue
        const res = this.keep(this.deps.http.publishBuffer(vtt, { mime: 'text/vtt', name: 'subtitles.vtt' }), resources)
        url = res.urlFor(host)
      } else if (kind.startsWith('e') && this.toolsInfo.ffmpegPath) {
        const stream = embedded[n]
        if (!stream) continue
        const route = this.embeddedRoute(item.path, stream, offsetSec)
        this.keep(route, resources)
        url = this.deps.http.baseUrlFor(host) + route.path
      }
      if (!url) continue
      if (track.id === this.subtitle) active = list.length
      list.push({ url, label: track.label, ...(track.language ? { language: track.language } : {}) })
    }
    return { list, active }
  }

  /** A subtitle stream inside the file, extracted by ffmpeg when a receiver first asks for it. */
  private embeddedRoute(path: string, stream: SubtitleStream, offsetSec: number): Disposable & { path: string } {
    const ffmpeg = this.toolsInfo.ffmpegPath!
    const routePath = `/sub/${randomId(18)}.vtt`
    const abort = new AbortController()
    const stop = (): void => abort.abort()
    this.abort.signal.addEventListener('abort', stop, { once: true })
    let text: Promise<string> | null = null
    const extract = (): Promise<string> => {
      text ??= (async () => {
        // Extracted at absolute times and shifted here: an input -ss lands on a video key frame and
        // ffmpeg then moves the cues to start at the first one, not by the offset (measured).
        const args = ['-hide_banner', '-loglevel', 'error', '-nostdin']
        args.push('-i', path, '-map', stream.index !== undefined ? `0:${stream.index}` : '0:s:0', '-c:s', 'webvtt', '-f', 'webvtt', 'pipe:1')
        const r = await runTool(this.spawner, ffmpeg, args, { timeoutMs: SUB_EXTRACT_TIMEOUT_MS, maxStdout: MAX_EXTRACTED_SUB, signal: abort.signal })
        const out = r.stdout.toString('utf8')
        if (r.code !== 0 || !out.startsWith('WEBVTT')) {
          if (!abort.signal.aborted) this.log.warn(`embedded subtitles could not be extracted: ${r.timedOut ? 'timed out' : r.stderr.trim().split('\n').pop() ?? 'failed'}`)
          return 'WEBVTT\n'
        }
        return shiftVtt(out, offsetSec)
      })()
      return text
    }
    const serve = async (req: IncomingMessage, res: ServerResponse): Promise<void> => {
      res.on('error', () => undefined)
      if (req.method === 'OPTIONS') {
        res.writeHead(204, { Allow: 'GET, HEAD, OPTIONS', 'Access-Control-Allow-Origin': '*' })
        res.end()
        return
      }
      if (req.method !== 'GET' && req.method !== 'HEAD') {
        res.writeHead(405, { Allow: 'GET, HEAD, OPTIONS' })
        res.end()
        return
      }
      const body = Buffer.from(await extract(), 'utf8')
      if (res.destroyed) return
      res.writeHead(200, {
        'Content-Type': 'text/vtt; charset=utf-8', 'Content-Length': String(body.length), 'Cache-Control': 'no-store',
        'Access-Control-Allow-Origin': '*',
      })
      res.end(req.method === 'HEAD' ? undefined : body)
    }
    const route = this.deps.http.route(routePath, serve)
    return {
      path: routePath,
      dispose: () => {
        route.dispose()
        abort.abort()
        this.abort.signal.removeEventListener('abort', stop)
      },
    }
  }

  private async publishArt(entry: Entry | undefined, host: string | null, resources: Disposable[]): Promise<string | undefined> {
    if (!entry) return undefined
    const { http } = this.deps
    try {
      const cover = entry.info.cover
      if (cover && cover.length > 0 && cover.length <= MAX_ART_BYTES) {
        const src = await FileSource.open(entry.item.path)
        try {
          const data = await src.read(cover.offset, cover.length)
          if (data.length === cover.length) {
            const name = cover.mime === 'image/png' ? 'cover.png' : 'cover.jpg'
            return this.keep(http.publishBuffer(data, { mime: cover.mime, name }), resources).urlFor(host)
          }
        } finally {
          await src.close()
        }
      }
      if (entry.art) {
        const mime = ART_EXTS[extname(entry.art).toLowerCase()] ?? 'image/jpeg'
        return this.keep(http.publishFile(entry.art, { mime }), resources).urlFor(host)
      }
    } catch (err) {
      this.log.debug(`cover art skipped: ${errorMessage(err)}`)
    }
    return undefined
  }

  // ---- commands ---------------------------------------------------------------------------------

  private registerCommands(): void {
    const { bus, notices } = this.deps
    bus.register('media.add', async c => {
      const paths: unknown = c.paths
      if (!Array.isArray(paths) || paths.length === 0 || !paths.every(p => typeof p === 'string')) {
        throw new FarscreenError('invalid', 'No files were given.')
      }
      const results = await this.add(paths as string[])
      const added = results.filter(r => !r.error)
      const failed = results.filter(r => r.error)
      if (added.length === 0) {
        const first = failed[0]?.error ?? 'Nothing could be added.'
        throw new FarscreenError('invalid', failed.length > 1 ? `None of the ${failed.length} files could be added. ${first}` : first)
      }
      if (failed.length > 0) {
        notices.add('warning', failed.length === 1 ? failed[0]!.error! : `${failed.length} files were skipped. ${failed[0]!.error}`)
      }
      if (c.play === true) return bus.execute({ type: 'media.play', itemId: added[0]!.id }, 'internal')
      return undefined
    })
    bus.register('media.remove', c => {
      if (typeof c.itemId !== 'string') throw new FarscreenError('invalid', 'Choose a file.')
      this.remove(c.itemId)
    })
    bus.register('media.clear', () => this.clear())
    bus.register('media.move', c => {
      if (typeof c.itemId !== 'string' || typeof c.toIndex !== 'number' || !Number.isFinite(c.toIndex)) {
        throw new FarscreenError('invalid', 'Invalid position.')
      }
      if (!this.entries.has(c.itemId)) throw new FarscreenError('invalid', 'This file is no longer in the queue.')
      this.move(c.itemId, c.toIndex)
    })
    bus.register('media.setRepeat', c => {
      if (c.repeat !== 'off' && c.repeat !== 'all' && c.repeat !== 'one') throw new FarscreenError('invalid', 'Invalid repeat mode.')
      this.setRepeat(c.repeat)
    })
    bus.register('media.setShuffle', c => {
      if (typeof c.shuffle !== 'boolean') throw new FarscreenError('invalid', 'Invalid shuffle setting.')
      this.setShuffle(c.shuffle)
    })
  }

  /** Number of deliveries not yet released (tests, diagnostics). */
  get activeDeliveries(): number {
    return this.prepared.size
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.abort.abort()
    for (const p of [...this.prepared]) p.dispose()
    this.prepared.clear()
    this.removeAllListeners()
  }
}

// ---- helpers ------------------------------------------------------------------------------------

function failedItem(path: unknown, error: string): MediaItem {
  const p = typeof path === 'string' ? path : ''
  const name = basename(p) || 'file'
  const byExt = EXTENSIONS[extensionOf(p)]
  return {
    id: randomId(9), path: p, name, title: name, kind: byExt?.kind ?? 'video', sizeBytes: 0,
    mime: byExt?.mime ?? 'application/octet-stream', subtitles: [], error,
  }
}

/**
 * Whether the receiver can show subtitle tracks sent along with a file (its driver says so).
 * Otherwise tracks would only be published for nothing, and switching them would reload the video
 * without any visible effect.
 */
function showsSubtitles(receiver: Receiver): boolean {
  return receiver.capabilities.subtitles === true
}

function textSubtitles(info: ProbeInfo): SubtitleStream[] {
  return info.subtitles.filter(s => s.text).slice(0, 32)
}

function embeddedLabel(s: SubtitleStream, i: number): string {
  let label = s.title ?? languageName(s.language) ?? `Track ${i + 1}`
  if (s.forced && !/forced/i.test(label)) label += ' (forced)'
  return label
}

/** Probe info for an item that left the queue while a receiver still wants it. */
function infoFromItem(item: MediaItem): ProbeInfo {
  const byExt = EXTENSIONS[extensionOf(item.path)]
  const info = emptyInfo(byExt?.container ?? 'mp4', item.kind, item.mime)
  info.durationSec = item.durationSec
  if (item.kind === 'video') info.video = { codec: item.videoCodec, width: item.width, height: item.height }
  if (item.audioCodec) info.audio.push({ codec: item.audioCodec, channels: item.audioChannels })
  return info
}

async function readSidecar(sidecar: Sidecar, offsetSec: number): Promise<string> {
  const info = await stat(sidecar.path)
  if (!info.isFile() || info.size > MAX_SUBTITLE_BYTES) throw new Error('not a usable subtitle file')
  const src = await FileSource.open(sidecar.path)
  try {
    const data = await src.read(0, info.size)
    return toVtt(data, sidecar.format, offsetSec)
  } finally {
    await src.close()
  }
}

/** cover.jpg / folder.jpg for music, <name>.jpg next to any file. */
async function findArt(path: string, music: boolean): Promise<string | undefined> {
  const dir = dirname(path)
  const base = basename(path, extname(path)).toLowerCase()
  let names: string[]
  try {
    names = (await readdir(dir)).slice(0, 20000)
  } catch {
    return undefined
  }
  const pictures = names.filter(n => ART_EXTS[extname(n).toLowerCase()])
  const stem = (n: string): string => basename(n, extname(n)).toLowerCase()
  const pick = pictures.find(n => stem(n) === base) ?? (music ? ART_NAMES.map(a => pictures.find(n => stem(n) === a)).find(Boolean) : undefined)
  if (!pick) return undefined
  const full = join(dir, pick)
  const info = await stat(full).catch(() => null)
  return info?.isFile() && info.size > 0 && info.size <= MAX_ART_BYTES ? full : undefined
}

/** For tests: the library with an injected process runner and tool locations. */
export function createLibrary(deps: LibraryDeps, opts?: LibraryOptions): Library {
  return new Library(deps, opts)
}

export const createMediaLibrary: CreateMediaLibrary = deps => new Library(deps)
