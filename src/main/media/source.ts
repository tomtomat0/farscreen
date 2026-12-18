/**
 * Bounded random access to a file (or a buffer in tests). Parsers only ever see this interface,
 * so a damaged file can never make them read more than they ask for, and never more than MAX_READ.
 */
import { open } from 'node:fs/promises'
import type { FileHandle } from 'node:fs/promises'

/** Largest single read a parser may request. */
export const MAX_READ = 16 * 1024 * 1024

export interface ByteSource {
  readonly size: number
  /** Up to `length` bytes from `position`; shorter at the end of the file, empty past it. */
  read(position: number, length: number): Promise<Buffer>
}

export class BufferSource implements ByteSource {
  readonly size: number
  private readonly data: Buffer
  constructor(data: Buffer) {
    this.data = data
    this.size = data.length
  }
  async read(position: number, length: number): Promise<Buffer> {
    const start = clampPos(position, this.size)
    const end = Math.min(this.size, start + clampLen(length))
    return this.data.subarray(start, end)
  }
}

export class FileSource implements ByteSource {
  readonly size: number
  private readonly handle: FileHandle
  private closed = false

  private constructor(handle: FileHandle, size: number) {
    this.handle = handle
    this.size = size
  }

  static async open(path: string): Promise<FileSource> {
    const handle = await open(path, 'r')
    try {
      const info = await handle.stat()
      return new FileSource(handle, info.size)
    } catch (err) {
      await handle.close().catch(() => undefined)
      throw err
    }
  }

  async read(position: number, length: number): Promise<Buffer> {
    if (this.closed) throw new Error('source closed')
    const start = clampPos(position, this.size)
    const want = Math.min(clampLen(length), this.size - start)
    if (want <= 0) return Buffer.alloc(0)
    const buffer = Buffer.allocUnsafe(want)
    let filled = 0
    while (filled < want) {
      const { bytesRead } = await this.handle.read(buffer, filled, want - filled, start + filled)
      if (bytesRead === 0) break
      filled += bytesRead
    }
    return buffer.subarray(0, filled)
  }

  async close(): Promise<void> {
    if (this.closed) return
    this.closed = true
    await this.handle.close().catch(() => undefined)
  }
}

function clampPos(position: number, size: number): number {
  if (!Number.isFinite(position) || position < 0) return size
  return Math.min(Math.floor(position), size)
}

function clampLen(length: number): number {
  if (!Number.isFinite(length) || length <= 0) return 0
  return Math.min(Math.floor(length), MAX_READ)
}

/** Text helpers shared by the parsers. */
export function ascii(b: Buffer, start: number, end: number): string {
  return b.toString('latin1', Math.max(0, start), Math.min(b.length, end))
}

/** Reads a big-endian unsigned integer of 1..6 bytes; 0 when out of range. */
export function uintBE(b: Buffer, offset: number, bytes: number): number {
  if (offset < 0 || offset + bytes > b.length || bytes < 1) return 0
  let v = 0
  for (let i = 0; i < bytes; i++) v = v * 256 + b[offset + i]!
  return v
}

export function u8(b: Buffer, o: number): number {
  return o >= 0 && o < b.length ? b[o]! : 0
}
export function u16be(b: Buffer, o: number): number {
  return o >= 0 && o + 2 <= b.length ? b.readUInt16BE(o) : 0
}
export function u32be(b: Buffer, o: number): number {
  return o >= 0 && o + 4 <= b.length ? b.readUInt32BE(o) : 0
}
export function u64be(b: Buffer, o: number): number {
  return o >= 0 && o + 8 <= b.length ? Number(b.readBigUInt64BE(o)) : 0
}
export function u16le(b: Buffer, o: number): number {
  return o >= 0 && o + 2 <= b.length ? b.readUInt16LE(o) : 0
}
export function u32le(b: Buffer, o: number): number {
  return o >= 0 && o + 4 <= b.length ? b.readUInt32LE(o) : 0
}
export function u64le(b: Buffer, o: number): number {
  return o >= 0 && o + 8 <= b.length ? Number(b.readBigUInt64LE(o)) : 0
}

/** Finite positive number or undefined. */
export function positive(n: number | undefined): number | undefined {
  return n !== undefined && Number.isFinite(n) && n > 0 ? n : undefined
}
