/** What every peer shares: its command line, its lines on stdout and its end. */
import { mkdirSync } from 'node:fs'

export const HOST = '127.0.0.1'

export function option(name: string): string | undefined {
  const at = process.argv.indexOf(`--${name}`)
  return at > 0 ? process.argv[at + 1] : undefined
}

export const flag = (name: string): boolean => process.argv.includes(`--${name}`)

/** `--port`, or any free one. */
export const port = Number(option('port') ?? 0)

/** `--out`: where the peer keeps what it was sent. */
export function outFolder(): string {
  const out = option('out')
  if (!out) throw new Error('--out <folder> is missing')
  mkdirSync(out, { recursive: true })
  return out
}

/** One JSON line. Events have the key `event`. */
export function say(event: string, fields: Record<string, unknown> = {}): void {
  process.stdout.write(`${JSON.stringify({ event, ...fields })}\n`)
}

/** Resolves when stdin ends: the peer then says what it saw and leaves. */
export function stdinEnds(): Promise<void> {
  process.stdin.resume()
  return new Promise(resolve => {
    process.stdin.once('end', resolve)
    process.stdin.once('close', resolve)
  })
}

/** The last line. A peer never outlives it, whatever sockets are still open. */
export function finish(summary: Record<string, unknown>): void {
  process.stdout.write(`${JSON.stringify({ event: 'summary', ...summary })}\n`, () => process.exit(0))
}

/** A receiver as `farscreen.json` keeps it when the user added it by address. */
export function pinned(over: Record<string, unknown>): Record<string, unknown> {
  return {
    host: HOST, auth: 'none', paired: false, source: 'manual', online: true, lastSeen: 0, pinned: true, ...over,
  }
}
