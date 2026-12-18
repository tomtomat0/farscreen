import type { EngineEvent } from '../shared/engine.ts'

/** An error whose message may be shown to users as it is. */
export class EngineError extends Error {}

export type LogLevel = Extract<EngineEvent, { ev: 'log' }>['level']

export function log(level: LogLevel, message: string, err?: unknown): void {
  const detail = err === undefined ? '' : `: ${err instanceof Error ? `${err.name}: ${err.message}` : String(err)}`
  window.farscreenEngine.sendEvent({ ev: 'log', level, message: message + detail })
}

export const sleep = (ms: number): Promise<void> => new Promise(resolve => setTimeout(resolve, ms))

/** Rejects with `message` (a sentence for users) when `promise` takes longer than `ms`. */
export function within<T>(promise: Promise<T>, ms: number, message: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new EngineError(message)), ms)
    promise.then(resolve, reject).finally(() => clearTimeout(timer))
  })
}

/** Runs async tasks one after the other; a failing task does not affect the next one. */
export class Serial {
  private tail: Promise<unknown> = Promise.resolve()

  run<T>(task: () => Promise<T>): Promise<T> {
    const result = this.tail.then(task)
    this.tail = result.catch(() => undefined)
    return result
  }
}

export function friendlyError(err: unknown, fallback: string): string {
  return err instanceof EngineError ? err.message : fallback
}
