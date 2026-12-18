import { FarscreenError } from '../../shared/model.ts'

export interface Deferred<T> {
  promise: Promise<T>
  resolve(value: T): void
  reject(reason: unknown): void
}

/** A promise settled from outside. Rejections nobody waits for are not reported as unhandled. */
export function deferred<T = void>(): Deferred<T> {
  let resolve!: (value: T) => void
  let reject!: (reason: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  promise.catch(() => undefined)
  return { promise, resolve, reject }
}

export function cancelled(): FarscreenError {
  return new FarscreenError('cancelled', 'Cancelled.')
}

/**
 * Waits for `work` until `signal` aborts or `ms` passes. A result that arrives after we stopped
 * waiting is handed to `discard`, so nothing opened in the background is ever leaked.
 */
export function guard<T>(
  work: Promise<T>,
  options: { signal: AbortSignal; ms: number; timeout: () => Error; discard?: (value: T) => void },
): Promise<T> {
  const { signal, ms, timeout, discard } = options
  return new Promise<T>((resolve, reject) => {
    let waiting = true
    const leave = (): boolean => {
      if (!waiting) return false
      waiting = false
      clearTimeout(timer)
      signal.removeEventListener('abort', onAbort)
      return true
    }
    const onAbort = (): void => {
      if (leave()) reject(signal.reason ?? cancelled())
    }
    const timer = setTimeout(() => {
      if (leave()) reject(timeout())
    }, ms)
    work.then(
      value => {
        if (leave()) resolve(value)
        else {
          try {
            discard?.(value)
          } catch {
            // it was unwanted anyway
          }
        }
      },
      err => {
        if (leave()) reject(err)
      },
    )
    if (signal.aborted) onAbort()
    else signal.addEventListener('abort', onAbort, { once: true })
  })
}
