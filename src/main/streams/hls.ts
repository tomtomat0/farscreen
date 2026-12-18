/** Live HLS window: cuts packets into segments and renders the rolling media playlist. Pure. */
import type { Packet } from './packets.ts'

export interface HlsOptions {
  /** Aim for segments of this length; cuts happen at key frames. */
  segmentSec?: number
  /** Segments listed in the playlist. */
  listed?: number
  /** Segments kept after they left the playlist, for receivers that are behind. */
  grace?: number
}

interface Segment {
  seq: number
  durationSec: number
  data: Buffer
  /** Which init segment it needs. */
  map: number
  discontinuity: boolean
  independent: boolean
}

export class HlsWindow {
  private readonly segmentSec: number
  private readonly listed: number
  private readonly grace: number
  private readonly ext: 'm4s' | 'ts'
  private segments: Segment[] = []
  private maps = new Map<number, Buffer>()
  private mapIndex = -1
  private nextSeq = 0
  private discontinuityNext = false
  /** Discontinuities that slid out of the playlist. */
  private discontinuitySeq = 0
  private targetSec: number
  private current: { parts: Buffer[]; start: number; end: number; independent: boolean } | null = null

  constructor(kind: 'fmp4' | 'mpegts', options: HlsOptions = {}) {
    this.ext = kind === 'fmp4' ? 'm4s' : 'ts'
    this.segmentSec = options.segmentSec ?? 2
    this.listed = options.listed ?? 6
    this.grace = options.grace ?? 6
    this.targetSec = Math.ceil(this.segmentSec) + 1
  }

  /** Number of complete segments in the playlist. */
  get size(): number {
    return Math.min(this.segments.length, this.listed)
  }

  /** The recorder restarted: what follows is a new encoding with (maybe) a new init segment. */
  header(init: Buffer | null): void {
    this.cut(null)
    if (this.nextSeq > 0) this.discontinuityNext = true
    if (init) this.maps.set(++this.mapIndex, init)
  }

  /** Returns true when a segment was completed. */
  push(packet: Packet): boolean {
    let done = false
    if (this.current) {
      const length = packet.time - this.current.start
      // 0.25 s of slack: key frames rarely fall exactly on the target.
      if (packet.start && length >= this.segmentSec - 0.25) done = this.cut(packet.time)
      // No key frame in sight: an unaligned cut is better than breaking the announced duration.
      else if (Math.max(packet.end - this.current.start, length) > this.targetSec + 0.49 && length >= 1) done = this.cut(packet.time)
    }
    if (!this.current) {
      // The very first segment of an encoding must be decodable on its own.
      if (!packet.start && (this.nextSeq === 0 || this.discontinuityNext)) return done
      this.current = { parts: [], start: packet.time, end: packet.end, independent: packet.start }
    }
    this.current.parts.push(packet.data)
    this.current.end = Math.max(this.current.end, packet.end)
    return done
  }

  private cut(at: number | null): boolean {
    const c = this.current
    this.current = null
    if (!c) return false
    const durationSec = Math.max(0.001, (at ?? c.end) - c.start)
    this.targetSec = Math.max(this.targetSec, Math.round(durationSec))
    this.segments.push({
      seq: this.nextSeq++, durationSec, data: Buffer.concat(c.parts), map: this.mapIndex,
      discontinuity: this.discontinuityNext, independent: c.independent,
    })
    this.discontinuityNext = false
    // A segment sliding out takes its discontinuity tag with it, which the counter must reflect.
    const out = this.segments[this.segments.length - this.listed - 1]
    if (out?.discontinuity) this.discontinuitySeq++
    while (this.segments.length > this.listed + this.grace) this.segments.shift()
    const oldest = this.segments[0].map
    for (const key of this.maps.keys()) if (key < oldest) this.maps.delete(key)
    return true
  }

  playlist(): string {
    const list = this.segments.slice(-this.listed)
    const lines = [
      '#EXTM3U', '#EXT-X-VERSION:7', `#EXT-X-TARGETDURATION:${this.targetSec}`,
      `#EXT-X-MEDIA-SEQUENCE:${list[0]?.seq ?? 0}`, `#EXT-X-DISCONTINUITY-SEQUENCE:${this.discontinuitySeq}`,
    ]
    if (list.length > 0 && list.every(s => s.independent)) lines.push('#EXT-X-INDEPENDENT-SEGMENTS')
    let map = -1
    for (const s of list) {
      if (s.discontinuity) lines.push('#EXT-X-DISCONTINUITY')
      if (s.map !== map && s.map >= 0) {
        lines.push(`#EXT-X-MAP:URI="${initName(s.map)}"`)
        map = s.map
      }
      lines.push(`#EXTINF:${s.durationSec.toFixed(3)},`, `seg-${s.seq}.${this.ext}`)
    }
    return lines.join('\n') + '\n'
  }

  /** Segment or init data by file name, null when unknown (or long gone). */
  file(name: string): Buffer | null {
    const seg = /^seg-(\d{1,12})\.(m4s|ts)$/.exec(name)
    if (seg && seg[2] === this.ext) return this.segments.find(s => s.seq === Number(seg[1]))?.data ?? null
    const init = /^init(?:-(\d{1,9}))?\.mp4$/.exec(name)
    if (init) return this.maps.get(Number(init[1] ?? 0)) ?? null
    return null
  }
}

function initName(index: number): string {
  return index === 0 ? 'init.mp4' : `init-${index}.mp4`
}
