/** Displays and windows that can be captured, with thumbnails. */
import { BrowserWindow, app, desktopCapturer, screen } from 'electron'
import type { DesktopCapturerSource } from 'electron'
import { isDeepStrictEqual } from 'node:util'
import { FarscreenError } from '../../shared/model.ts'
import type { CaptureSource } from '../../shared/model.ts'
import { Emitter } from '../core/emitter.ts'
import type { Logger, SourcesEvents, SourcesService } from '../core/types.ts'
import type { CreateSourcesService } from '../core/wiring.ts'
import { rememberDisplays } from './display-ids.ts'
import { buildSources, fillDisplayIds } from './source-list.ts'
import type { Thumbnail } from './source-list.ts'

const THUMBNAIL = { width: 320, height: 200 }
const WATCH_INTERVAL_MS = 4000
const DISPLAY_SETTLE_MS = 500

class DesktopSources extends Emitter<SourcesEvents> implements SourcesService {
  private sources: CaptureSource[] = []
  private readonly thumbnails = new Map<string, Thumbnail>()
  private readonly log: Logger
  private readonly isVirtual: (name: string) => boolean
  private running: Promise<CaptureSource[]> | null = null
  private watching = false
  private timer: ReturnType<typeof setTimeout> | undefined
  private settle: ReturnType<typeof setTimeout> | undefined
  private hooked = false

  constructor(log: Logger, isVirtual: (name: string) => boolean) {
    super()
    this.log = log
    this.isVirtual = isVirtual
  }

  list(): CaptureSource[] {
    return this.sources
  }

  getThumbnail(sourceId: string): Buffer | null {
    return this.thumbnails.get(sourceId)?.jpeg ?? null
  }

  /** Enumerating is slow, so callers arriving meanwhile share the run in progress. */
  refresh(): Promise<CaptureSource[]> {
    this.running ??= this.enumerate().finally(() => {
      this.running = null
    })
    return this.running
  }

  setWatching(watching: boolean): void {
    if (watching === this.watching) return
    this.watching = watching
    clearTimeout(this.timer)
    if (watching) void this.loop()
  }

  private async loop(): Promise<void> {
    const began = Date.now()
    await this.refresh().catch(err => this.log.warn('could not list screens and windows', err))
    if (!this.watching) return
    // Where enumerating takes long, rest twice as long as it took.
    const pause = Math.max(WATCH_INTERVAL_MS, (Date.now() - began) * 2)
    clearTimeout(this.timer)
    this.timer = setTimeout(() => void this.loop(), pause)
  }

  private async enumerate(): Promise<CaptureSource[]> {
    await app.whenReady()
    this.hookDisplays()
    let found: DesktopCapturerSource[]
    try {
      found = await desktopCapturer.getSources({ types: ['screen', 'window'], thumbnailSize: THUMBNAIL, fetchWindowIcons: false })
    } catch (err) {
      throw new FarscreenError('internal', 'Screens and windows could not be listed.', { cause: err })
    }
    // Read once: the mapping and the list must see the same arrangement.
    const displays = screen.getAllDisplays()
    // Windows gives screen sources no display_id; fill it in where the match is certain.
    const raw = fillDisplayIds(
      found.map(s => ({
        id: s.id,
        name: s.name,
        display_id: s.display_id,
        jpeg: s.thumbnail.isEmpty() ? null : s.thumbnail.toJPEG(75),
        thumbSize: s.thumbnail.getSize(),
      })),
      displays,
    )
    rememberDisplays(raw)
    const next = buildSources(raw, {
      displays,
      primaryId: screen.getPrimaryDisplay().id,
      ownIds: BrowserWindow.getAllWindows()
        .filter(w => !w.isDestroyed())
        .map(w => w.getMediaSourceId()),
      isVirtual: this.isVirtual,
      thumbnails: this.thumbnails,
    })
    if (!isDeepStrictEqual(next, this.sources)) {
      this.sources = next
      this.emit('change', next)
    }
    return this.sources
  }

  /** `screen` is unusable before the app is ready, hence not in the constructor. */
  private hookDisplays(): void {
    if (this.hooked) return
    this.hooked = true
    const changed = (): void => {
      clearTimeout(this.settle)
      // Windows reports several changes in a row while it rearranges the desktop.
      this.settle = setTimeout(() => {
        // A run already in progress may have seen the old arrangement, so wait for it first.
        void Promise.resolve(this.running)
          .catch(() => undefined)
          .then(() => this.refresh())
          .catch(err => this.log.warn('could not list screens and windows', err))
      }, DISPLAY_SETTLE_MS)
    }
    screen.on('display-added', changed)
    screen.on('display-removed', changed)
    screen.on('display-metrics-changed', changed)
  }
}

export const createSourcesService: CreateSourcesService = ({ log, state, bus, platform }) => {
  const sources = new DesktopSources(log.child('sources'), name => platform.isVirtualMonitorName(name))
  state.provide('sources', () => sources.list())
  sources.on('change', () => state.invalidate())
  bus.register('sources.refresh', async () => {
    await sources.refresh()
  })
  return sources
}
