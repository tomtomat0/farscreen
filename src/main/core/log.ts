/**
 * Console + rotating file logger. No Electron imports so it also runs under `node --test`.
 */
import { appendFile, mkdir, rename, stat } from 'node:fs/promises'
import { dirname } from 'node:path'
import { inspect } from 'node:util'
import type { Logger } from './types.ts'

export type LogLevel = 'debug' | 'info' | 'warn' | 'error'

const ORDER: Record<LogLevel, number> = { debug: 10, info: 20, warn: 30, error: 40 }
const MAX_FILE_BYTES = 2 * 1024 * 1024

export interface LoggerOptions {
  /** Minimum level written. Default 'info'. */
  level?: LogLevel
  /** Log file path; omit for console only. */
  file?: string
  /** Set false to silence console output (tests). */
  console?: boolean
}

function format(extra: unknown[]): string {
  if (extra.length === 0) return ''
  return (
    ' ' +
    extra
      .map(e => (e instanceof Error ? (e.stack ?? e.message) : typeof e === 'string' ? e : inspect(e, { depth: 4, breakLength: 160 })))
      .join(' ')
  )
}

class FileSink {
  private queue: string[] = []
  private writing = false
  private size = -1
  private readonly file: string

  constructor(file: string) {
    this.file = file
  }

  write(line: string): void {
    this.queue.push(line)
    if (!this.writing) void this.drain()
  }

  private async drain(): Promise<void> {
    this.writing = true
    try {
      if (this.size < 0) {
        await mkdir(dirname(this.file), { recursive: true })
        this.size = await stat(this.file).then(s => s.size, () => 0)
      }
      while (this.queue.length > 0) {
        const batch = this.queue.splice(0, this.queue.length).join('')
        if (this.size + batch.length > MAX_FILE_BYTES) {
          await rename(this.file, this.file + '.1').catch(() => undefined)
          this.size = 0
        }
        await appendFile(this.file, batch, 'utf8')
        this.size += Buffer.byteLength(batch)
      }
    } catch {
      this.queue.length = 0 // logging must never take the app down
    } finally {
      this.writing = false
    }
  }
}

export function createLogger(options: LoggerOptions = {}): Logger {
  const min = ORDER[options.level ?? 'info']
  const sink = options.file ? new FileSink(options.file) : null
  const toConsole = options.console !== false

  const make = (scope: string): Logger => {
    const emit = (level: LogLevel, message: string, extra: unknown[]): void => {
      if (ORDER[level] < min) return
      const line = `${new Date().toISOString()} ${level.toUpperCase().padEnd(5)} ${scope ? `[${scope}] ` : ''}${message}${format(extra)}`
      if (toConsole) {
        // eslint-disable-next-line no-console
        ;(level === 'error' ? console.error : level === 'warn' ? console.warn : console.log)(line)
      }
      sink?.write(line + '\n')
    }
    return {
      debug: (m, ...e) => emit('debug', m, e),
      info: (m, ...e) => emit('info', m, e),
      warn: (m, ...e) => emit('warn', m, e),
      error: (m, ...e) => emit('error', m, e),
      child: s => make(scope ? `${scope}:${s}` : s),
    }
  }
  return make('')
}

/** Logger that discards everything (handy default in tests). */
export const nullLogger: Logger = {
  debug() {},
  info() {},
  warn() {},
  error() {},
  child() {
    return nullLogger
  },
}
