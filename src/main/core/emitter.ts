/**
 * Minimal typed event emitter. Listener errors are caught and reported so one faulty subscriber
 * can never break the publisher.
 *
 *   type Events = { change: [value: number]; closed: [] }
 *   class Thing extends Emitter<Events> {}
 *   const off = thing.on('change', v => …);  off()
 */
export type EventMap = Record<string, unknown[]>

export type Unsubscribe = () => void

export class Emitter<E extends EventMap> {
  private listeners = new Map<keyof E, Set<(...args: any[]) => void>>()

  on<K extends keyof E>(event: K, listener: (...args: E[K]) => void): Unsubscribe {
    let set = this.listeners.get(event)
    if (!set) {
      set = new Set()
      this.listeners.set(event, set)
    }
    set.add(listener)
    return () => this.off(event, listener)
  }

  once<K extends keyof E>(event: K, listener: (...args: E[K]) => void): Unsubscribe {
    const off = this.on(event, (...args) => {
      off()
      listener(...args)
    })
    return off
  }

  off<K extends keyof E>(event: K, listener: (...args: E[K]) => void): void {
    this.listeners.get(event)?.delete(listener)
  }

  emit<K extends keyof E>(event: K, ...args: E[K]): void {
    const set = this.listeners.get(event)
    if (!set || set.size === 0) return
    for (const listener of [...set]) {
      try {
        listener(...args)
      } catch (err) {
        // eslint-disable-next-line no-console
        console.error(`[emitter] listener for "${String(event)}" threw`, err)
      }
    }
  }

  listenerCount<K extends keyof E>(event: K): number {
    return this.listeners.get(event)?.size ?? 0
  }

  removeAllListeners(): void {
    this.listeners.clear()
  }
}

/** Public, subscribe-only view of an Emitter. */
export interface Subscribable<E extends EventMap> {
  on<K extends keyof E>(event: K, listener: (...args: E[K]) => void): Unsubscribe
  once<K extends keyof E>(event: K, listener: (...args: E[K]) => void): Unsubscribe
  off<K extends keyof E>(event: K, listener: (...args: E[K]) => void): void
}
