/**
 * Numbers recorder output. Reading a Blob is asynchronous, so reads are chained: chunks leave in
 * the order they were recorded, and leftovers of an earlier recorder run are dropped.
 */
import type { RecorderChunkMeta } from '../shared/engine.ts'

export class ChunkOrder {
  private current = -1
  private seq = 0
  private startedAt = 0
  private chain: Promise<void> = Promise.resolve()
  private readonly deliver: (meta: RecorderChunkMeta, data: Uint8Array) => void
  private readonly now: () => number

  constructor(deliver: (meta: RecorderChunkMeta, data: Uint8Array) => void, now: () => number = () => performance.now()) {
    this.deliver = deliver
    this.now = now
  }

  get generation(): number {
    return this.current
  }

  /** Begins a new recorder run and returns its generation number. */
  begin(): number {
    this.seq = 0
    this.startedAt = this.now()
    return ++this.current
  }

  /** Forgets everything still in flight. */
  close(): void {
    this.current = Number.POSITIVE_INFINITY
  }

  push(generation: number, read: () => Promise<ArrayBuffer>): void {
    const timecodeMs = Math.max(0, Math.round(this.now() - this.startedAt))
    const pending = read()
    pending.catch(() => undefined)
    this.chain = this.chain.then(async () => {
      if (generation !== this.current) return
      let data: ArrayBuffer
      try {
        data = await pending
      } catch {
        return
      }
      // Re-check: a restart may have happened while the blob was being read.
      if (generation !== this.current || data.byteLength === 0) return
      const seq = this.seq++
      this.deliver({ seq, generation, init: seq === 0, timecodeMs }, new Uint8Array(data))
    })
  }

  /** Resolves when everything pushed so far was delivered or dropped. */
  settled(): Promise<void> {
    return this.chain
  }
}
