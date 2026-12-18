/**
 * Client for the control pipe of the MIT-licensed "Virtual Display Driver" (MttVDD).
 * Protocol: one UTF-16LE command per connection; replies are 8-bit or UTF-16LE text, possibly
 * interleaved with log lines, so we search the received bytes for the expected token.
 */
import { connect as netConnect } from 'node:net'
import type { Duplex } from 'node:stream'

export const VDD_PIPE = '\\\\.\\pipe\\MTTVirtualDisplayPipe'
/** The driver reads at most 127 UTF-16 code units. */
const MAX_COMMAND = 120
const MAX_REPLY = 64 * 1024

export type PipeConnect = (path: string) => Duplex

export class VddClient {
  private readonly connect: PipeConnect
  private readonly path: string
  /** The driver serves one client at a time: commands run strictly one after another. */
  private chain: Promise<unknown> = Promise.resolve()

  constructor(options: { connect?: PipeConnect; path?: string } = {}) {
    this.connect = options.connect ?? (p => netConnect(p))
    this.path = options.path ?? VDD_PIPE
  }

  /** Resolves with what the driver wrote back (NULs dropped). Rejects when the pipe is missing. */
  command(cmd: string, waitFor?: RegExp, timeoutMs = 3000): Promise<string> {
    if (!/^[A-Z_]+( [0-9]{1,3})?$/.test(cmd) || cmd.length > MAX_COMMAND) {
      return Promise.reject(new Error('invalid VDD command'))
    }
    const run = (): Promise<string> => this.once(cmd, waitFor, timeoutMs)
    const result = this.chain.then(run, run)
    this.chain = result.catch(() => undefined)
    return result
  }

  /** True when the driver is loaded and answers. */
  async ping(timeoutMs = 1500): Promise<boolean> {
    try {
      // Reaching the pipe at all proves the driver is loaded; PONG just ends the wait early.
      await this.command('PING', /PONG/, timeoutMs)
      return true
    } catch {
      return false
    }
  }

  /** Re-initialises the adapter: virtual monitors depart and re-arrive (count from the XML, at least 1). */
  async reload(): Promise<void> {
    await this.commandWithRetry('RELOAD_DRIVER', 5000)
  }

  /** Sets the number of virtual monitors (1..16; the driver turns 0 into 1 on its next load). */
  async setCount(n: number): Promise<void> {
    const count = Math.min(16, Math.max(1, Math.floor(n) || 1))
    await this.commandWithRetry(`SETDISPLAYCOUNT ${count}`, 5000)
  }

  /** ENOENT/EBUSY right after a re-initialisation are transient: retry a few times. */
  private async commandWithRetry(cmd: string, timeoutMs: number): Promise<string> {
    let last: unknown
    for (let attempt = 0; attempt < 5; attempt++) {
      try {
        return await this.command(cmd, undefined, timeoutMs)
      } catch (err) {
        last = err
        const code = (err as NodeJS.ErrnoException).code
        if (code !== 'ENOENT' && code !== 'EBUSY' && code !== 'EPIPE') break
        await new Promise(r => setTimeout(r, 250))
      }
    }
    throw last
  }

  private once(cmd: string, waitFor: RegExp | undefined, timeoutMs: number): Promise<string> {
    return new Promise((resolve, reject) => {
      let sock: Duplex
      try {
        sock = this.connect(this.path)
      } catch (err) {
        reject(err)
        return
      }
      const chunks: Buffer[] = []
      let size = 0
      let done = false
      const text = (): string => Buffer.concat(chunks).toString('latin1').replace(/\0/g, '')
      const finish = (err?: Error): void => {
        if (done) return
        done = true
        clearTimeout(timer)
        sock.destroy()
        if (err) reject(err)
        else resolve(text())
      }
      // A silent driver is not an error: the command was delivered.
      const timer = setTimeout(() => finish(), timeoutMs)
      sock.once('connect', () => sock.write(Buffer.from(cmd, 'utf16le')))
      sock.on('data', (d: Buffer) => {
        if (size + d.length > MAX_REPLY) return finish()
        chunks.push(d)
        size += d.length
        if (waitFor?.test(text())) finish()
      })
      sock.once('error', err => finish(err))
      sock.once('close', () => finish())
    })
  }
}
