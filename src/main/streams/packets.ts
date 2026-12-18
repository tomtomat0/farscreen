/**
 * Turns recorder output into container-neutral packets. A packetizer survives recorder restarts:
 * it keeps the timeline monotonic, and reports when a restart changed the decoder configuration in
 * a way that receivers of the running HTTP response cannot follow.
 */
import type { RecorderChunkMeta } from '../../shared/engine.ts'
import { Mp4Error, Mp4StreamParser, rebaseFragment } from './fmp4.ts'
import type { Mp4Fragment, Mp4Init, Mp4Track } from './fmp4.ts'
import { TsMuxer, toAnnexB } from './mpegts.ts'
import { WebmError, WebmStreamParser, clusterHeader, retimeBlock } from './webm.ts'
import type { WebmInit } from './webm.ts'

export interface Packet {
  data: Buffer
  /** A receiver can begin playback here (right after the header, if there is one). */
  start: boolean
  /** Start and end on the main track's timeline, seconds. */
  time: number
  end: number
}

export type PacketizerItem =
  /**
   * New stream header. `compatible` is true when receivers already playing may simply go on
   * without seeing it; `first` marks the very first one.
   */
  | { type: 'header'; data: Buffer | null; compatible: boolean; first: boolean }
  | { type: 'packet'; packet: Packet }

export interface Packetizer {
  push(meta: RecorderChunkMeta, data: Buffer): PacketizerItem[]
}

/** Drops chunks of older recorder generations and tells when a new one begins. */
class GenerationGate {
  private current = -1

  /** 'stale' | 'same' | 'new' */
  check(meta: RecorderChunkMeta): 'stale' | 'same' | 'new' {
    if (meta.generation < this.current) return 'stale'
    if (meta.generation === this.current && !(meta.init && meta.seq === 0)) return 'same'
    if (!meta.init) return 'stale' // middle of a recording whose header we never saw
    this.current = meta.generation
    return 'new'
  }
}

function mainTrack(init: Mp4Init): Mp4Track {
  return init.tracks.find(t => t.kind === 'video') ?? init.tracks[0]
}

// ---- fragmented MP4 -----------------------------------------------------------------------------

export class Mp4Packetizer implements Packetizer {
  private gate = new GenerationGate()
  private parser = new Mp4StreamParser()
  private init: Mp4Init | null = null
  /** The init segment receivers were given; stays the same across compatible restarts. */
  private sent: Mp4Init | null = null
  private offset = 0
  private lastEnd = 0
  private sequence = 1
  /** Audio-only fragments waiting to be sent together with the video fragment that follows. */
  private held: Array<{ data: Buffer; time: number; end: number }> = []
  /** False: every restart starts a new timeline (HLS marks it with a discontinuity). */
  private readonly continuous: boolean

  constructor(continuous: boolean) {
    this.continuous = continuous
  }

  push(meta: RecorderChunkMeta, data: Buffer): PacketizerItem[] {
    const gate = this.gate.check(meta)
    if (gate === 'stale') return []
    if (gate === 'new') {
      this.parser = new Mp4StreamParser()
      this.held = []
    }
    const out: PacketizerItem[] = []
    for (const item of this.parser.push(data)) {
      if (item.type === 'init') this.onInit(item.init, out)
      else this.onFragment(item.fragment, out)
    }
    // Never hold audio across chunks, that would only add delay.
    for (const h of this.held.splice(0)) out.push({ type: 'packet', packet: { ...h, start: false } })
    return out
  }

  private onInit(init: Mp4Init, out: PacketizerItem[]): void {
    const previous = this.init
    this.init = init
    // Equal decoder configuration: receivers see one uninterrupted stream with later timestamps.
    const compatible = previous !== null && this.continuous && previous.signature === init.signature
    this.offset = compatible ? this.lastEnd : 0
    if (!compatible || !this.sent) {
      this.lastEnd = 0
      this.sent = init
    }
    out.push({ type: 'header', data: this.sent.data, compatible, first: previous === null })
  }

  private onFragment(fragment: Mp4Fragment, out: PacketizerItem[]): void {
    const init = this.init
    if (!init) throw new Mp4Error('fragment before init segment')
    const main = mainTrack(init)
    const data = rebaseFragment(fragment, init, this.offset, this.sequence++, this.sent ?? init)
    if (!data) throw new Mp4Error('timeline overflow')
    const mainRun = fragment.runs.find(r => r.trackId === main.id && r.samples.length > 0)
    let time = Infinity
    let end = 0
    for (const run of mainRun ? [mainRun] : fragment.runs) {
      const scale = init.tracks.find(t => t.id === run.trackId)?.timescale ?? 1
      time = Math.min(time, run.baseTime / scale + this.offset)
      end = Math.max(end, (run.baseTime + run.duration) / scale + this.offset)
    }
    if (time === Infinity) return
    this.lastEnd = Math.max(this.lastEnd, end)
    if (!mainRun) {
      this.held.push({ data, time, end })
      return
    }
    const start = mainRun.samples[0].key
    const held = this.held.splice(0)
    out.push({
      type: 'packet',
      packet: { data: held.length ? Buffer.concat([...held.map(h => h.data), data]) : data, start, time, end },
    })
  }
}

// ---- MPEG-TS --------------------------------------------------------------------------------------

interface TsUnit {
  dts: number
  pts: number
  end: number
  key: boolean
  data: Buffer
}

/** Longest time one track may run ahead before its data is sent without waiting for the other. */
const MAX_SKEW = 90000 * 1.5
/** Audio-only streams repeat PAT/PMT this often. */
const AUDIO_TABLES_INTERVAL = 90000 * 0.5

export class TsPacketizer implements Packetizer {
  private gate = new GenerationGate()
  private parser = new Mp4StreamParser()
  private init: Mp4Init | null = null
  private muxer: TsMuxer | null = null
  private video: Mp4Track | null = null
  private audio: Mp4Track | null = null
  private videoQueue: TsUnit[] = []
  private audioQueue: TsUnit[] = []
  /** 90 kHz ticks added to the recorder's timeline; null until the first sample after a restart. */
  private offset: number | null = 0
  private lastEnd = 0
  private lastVideoDts = -1
  private lastAudioDts = -1
  private lastTables = -Infinity

  push(meta: RecorderChunkMeta, data: Buffer): PacketizerItem[] {
    const gate = this.gate.check(meta)
    if (gate === 'stale') return []
    const out: PacketizerItem[] = []
    if (gate === 'new') {
      this.drain(true, out)
      this.parser = new Mp4StreamParser()
    }
    for (const item of this.parser.push(data)) {
      if (item.type === 'init') this.onInit(item.init, out)
      else this.onFragment(item.fragment)
    }
    this.drain(false, out)
    return out
  }

  private onInit(init: Mp4Init, out: PacketizerItem[]): void {
    const video = init.tracks.find(t => t.kind === 'video') ?? null
    const audio = init.tracks.find(t => t.kind === 'audio') ?? null
    if (video && !video.avc) throw new Mp4Error(`cannot put ${video.codec} video into a transport stream`)
    if (audio && !audio.aac) throw new Mp4Error(`cannot put ${audio.codec} audio into a transport stream`)
    const first = this.init === null
    const sameTracks = !first && !!this.video === !!video && !!this.audio === !!audio
    this.init = init
    this.video = video
    this.audio = audio
    if (!sameTracks || !this.muxer) this.muxer = new TsMuxer({ video: !!video, audio: !!audio })
    if (!first) this.offset = null
    // New parameter sets are in-band, so any restart with the same kinds of tracks is seamless.
    out.push({ type: 'header', data: null, compatible: sameTracks, first })
  }

  private onFragment(fragment: Mp4Fragment): void {
    for (const run of fragment.runs) {
      const track = run.trackId === this.video?.id ? this.video : run.trackId === this.audio?.id ? this.audio : null
      if (!track || run.samples.length === 0) continue
      const to90k = (v: number): number => Math.round((v * 90000) / track.timescale)
      if (this.offset === null) this.offset = Math.max(0, this.lastEnd - to90k(run.baseTime))
      for (const s of run.samples) {
        let dts = to90k(s.dts) + this.offset
        if (track === this.video) {
          dts = Math.max(dts, this.lastVideoDts + 1)
          this.lastVideoDts = dts
          this.videoQueue.push({
            dts, pts: Math.max(dts, to90k(s.dts + s.cto) + this.offset), end: dts + to90k(s.duration), key: s.key,
            data: toAnnexB(s.data, track.avc!, s.key),
          })
        } else {
          dts = Math.max(dts, this.lastAudioDts + 1)
          this.lastAudioDts = dts
          this.audioQueue.push({ dts, pts: dts, end: dts + to90k(s.duration), key: true, data: s.data })
        }
      }
    }
  }

  /** Writes queued units in decode order; both tracks must be known up to a point unless flushing. */
  private drain(flush: boolean, out: PacketizerItem[]): void {
    const v = this.videoQueue
    const a = this.audioQueue
    for (;;) {
      if (v.length === 0 && a.length === 0) return
      let takeVideo: boolean
      if (v.length && a.length) takeVideo = v[0].dts <= a[0].dts
      else {
        const queue = v.length ? v : a
        const other = v.length ? this.audio : this.video
        if (other && !flush && queue[queue.length - 1].dts - queue[0].dts < MAX_SKEW) return
        takeVideo = v.length > 0
      }
      out.push({ type: 'packet', packet: this.write((takeVideo ? v : a).shift()!, takeVideo) })
    }
  }

  private write(unit: TsUnit, isVideo: boolean): Packet {
    const mux = this.muxer!
    const parts: Buffer[] = []
    let start = false
    if (isVideo ? unit.key : !this.video && unit.dts - this.lastTables >= AUDIO_TABLES_INTERVAL) {
      start = true
      this.lastTables = unit.dts
      parts.push(mux.tables())
    }
    parts.push(
      isVideo
        ? mux.video({ pts: unit.pts, dts: unit.dts, key: unit.key, annexB: unit.data })
        : mux.audio({ pts: unit.pts, aac: this.audio!.aac!, frame: unit.data }),
    )
    this.lastEnd = Math.max(this.lastEnd, unit.end)
    return { data: Buffer.concat(parts), start, time: unit.dts / 90000, end: unit.end / 90000 }
  }
}

// ---- WebM ----------------------------------------------------------------------------------------

/** Audio-only WebM gets a new cluster (a point where receivers can join) this often. */
const AUDIO_CLUSTER_SEC = 0.5

export class WebmPacketizer implements Packetizer {
  private gate = new GenerationGate()
  private parser = new WebmStreamParser()
  private init: WebmInit | null = null
  /** The header receivers were given; stays the same across compatible restarts. */
  private sent: WebmInit | null = null
  /** Ticks. */
  private offset = 0
  private lastTime = 0
  private cluster: number | null = null

  push(meta: RecorderChunkMeta, data: Buffer): PacketizerItem[] {
    const gate = this.gate.check(meta)
    if (gate === 'stale') return []
    if (gate === 'new') this.parser = new WebmStreamParser()
    const out: PacketizerItem[] = []
    for (const item of this.parser.push(data)) {
      if (item.type === 'init') {
        const previous = this.init
        this.init = item.init
        const compatible = previous !== null && previous.signature === item.init.signature
        const frame = 20_000_000 / item.init.timestampScale
        this.offset = compatible ? this.lastTime + frame : 0
        if (!compatible || !this.sent) {
          this.lastTime = 0
          this.sent = item.init
        }
        this.cluster = null
        out.push({ type: 'header', data: this.sent.data, compatible, first: previous === null })
        continue
      }
      const init = this.init
      if (!init) throw new WebmError('block before header')
      const { block } = item
      const time = block.time + this.offset
      const perSec = 1e9 / init.timestampScale
      const isMain = init.videoTrack === null || block.track === init.videoTrack
      const parts: Buffer[] = []
      let start = false
      const age = this.cluster === null ? Infinity : time - this.cluster
      if (
        age === Infinity || age > 30000 || age < -30000 ||
        (isMain && block.key && (init.videoTrack !== null || age >= AUDIO_CLUSTER_SEC * perSec))
      ) {
        this.cluster = Math.max(0, time)
        parts.push(clusterHeader(this.cluster))
        start = isMain && block.key
      }
      const type = init.tracks.get(block.track)
      const number = [...(this.sent ?? init).tracks].find(([, t]) => t === type)?.[0] ?? block.track
      parts.push(retimeBlock(block, time - this.cluster!, number))
      this.lastTime = Math.max(this.lastTime, time)
      const sec = time / perSec
      out.push({ type: 'packet', packet: { data: Buffer.concat(parts), start, time: sec, end: sec } })
    }
    return out
  }
}
