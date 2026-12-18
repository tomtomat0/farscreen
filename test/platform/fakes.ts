/** Test doubles for the platform module: a fake child process and a mock VDD control pipe. */
import { EventEmitter } from 'node:events'
import { createServer } from 'node:net'
import type { Server } from 'node:net'
import { PassThrough } from 'node:stream'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { randomBytes } from 'node:crypto'
import type { ChildLike, SpawnLike } from '../../src/main/platform/powershell.ts'

/** A child process whose stdin lines the test reads and whose stdout the test writes. */
export class FakeChild extends EventEmitter implements ChildLike {
  readonly stdin = new PassThrough()
  readonly stdout = new PassThrough()
  readonly stderr = new PassThrough()
  readonly pid = 4242
  readonly lines: string[] = []
  killed = false
  ended = false
  exited = false
  private buf = ''

  constructor() {
    super()
    this.stdin.setEncoding('utf8')
    this.stdin.on('data', (d: string) => {
      this.buf += d
      let nl: number
      while ((nl = this.buf.indexOf('\n')) >= 0) {
        this.lines.push(this.buf.slice(0, nl))
        this.buf = this.buf.slice(nl + 1)
      }
    })
    this.stdin.on('end', () => {
      this.ended = true
    })
  }

  /** Event lines (everything after the bootstrap), parsed. */
  events(): Array<Record<string, unknown>> {
    return this.lines.slice(1).map(l => JSON.parse(l) as Record<string, unknown>)
  }

  reply(obj: unknown): void {
    this.stdout.write(JSON.stringify(obj) + '\r\n')
  }

  ready(): void {
    this.reply({ ready: 1, v: 1, size: 40 })
  }

  /** Acks every event line seen so far that has not been acked. */
  ackAll(sent?: number): void {
    for (const e of this.events().slice(this.acked)) {
      this.reply(e.t === 'ping' ? { i: e.i, pong: 1 } : { i: e.i, sent: sent ?? 1, want: 1, err: sent === 0 ? 5 : 0 })
    }
    this.acked = this.events().length
  }
  private acked = 0

  crash(code = 1): void {
    if (this.exited) return
    this.exited = true
    this.emit('exit', code, null)
  }

  kill(): boolean {
    this.killed = true
    queueMicrotask(() => this.crash(1))
    return true
  }

  unref(): void {}
}

export function fakeSpawner(): { spawn: SpawnLike; children: FakeChild[]; calls: Array<{ command: string; args: readonly string[] }> } {
  const children: FakeChild[] = []
  const calls: Array<{ command: string; args: readonly string[] }> = []
  const spawn: SpawnLike = (command, args) => {
    calls.push({ command, args })
    const c = new FakeChild()
    children.push(c)
    queueMicrotask(() => c.emit('spawn'))
    return c
  }
  return { spawn, children, calls }
}

export const tick = (ms = 0): Promise<void> => new Promise(r => setTimeout(r, ms))

/** Waits until `check` returns true (polling), or throws after `ms`. */
export async function until(check: () => boolean, ms = 2000): Promise<void> {
  const end = Date.now() + ms
  while (!check()) {
    if (Date.now() > end) throw new Error('condition not met in time')
    await tick(5)
  }
}

/**
 * Mock of the Virtual Display Driver's control pipe: one UTF-16LE command per connection,
 * PONG and other log-channel answers as raw 8-bit text, then the server closes the connection.
 */
export async function mockVddPipe(onCommand: (cmd: string) => string | null): Promise<{ path: string; commands: string[]; close(): Promise<void> }> {
  const path =
    process.platform === 'win32'
      ? `\\\\.\\pipe\\farscreen-test-${randomBytes(6).toString('hex')}`
      : join(tmpdir(), `farscreen-test-${randomBytes(6).toString('hex')}.sock`)
  const commands: string[] = []
  const server: Server = createServer(sock => {
    sock.once('data', (d: Buffer) => {
      const cmd = d.subarray(0, 254).toString('utf16le').replace(/\0+$/, '')
      commands.push(cmd)
      const reply = onCommand(cmd)
      // Log lines are interleaved in the real driver: send one first.
      if (reply !== null) sock.end(Buffer.from(`[log] handling\n${reply}`, 'latin1'))
      else sock.end()
    })
    sock.on('error', () => undefined)
  })
  await new Promise<void>(resolve => server.listen(path, resolve))
  return {
    path,
    commands,
    close: () => new Promise(resolve => server.close(() => resolve())),
  }
}
