import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { test } from 'node:test'
import { DEFAULT_SETTINGS } from '../../src/shared/model.ts'
import type { Settings } from '../../src/shared/model.ts'
import type { Logger, Notices, Store } from '../../src/main/core/types.ts'
import { createUpdater } from '../../src/main/shell/updater.ts'
import type { UpdaterBackend, UpdaterDeps } from '../../src/main/shell/updater.ts'

const log: Logger = { debug() {}, info() {}, warn() {}, error() {}, child: () => log } as unknown as Logger

class FakeBackend extends EventEmitter {
  autoDownload = false
  autoInstallOnAppQuit = true
  allowPrerelease = false
  disableWebInstaller = false
  logger: unknown = null
  checks = 0
  installs: Array<[boolean, boolean]> = []
  /** What the next check does. */
  next: 'none' | 'update' | 'fail' = 'none'
  async checkForUpdates(): Promise<unknown> {
    this.checks++
    this.emit('checking-for-update')
    if (this.next === 'fail') {
      const err = new Error('net::ERR_INTERNET_DISCONNECTED')
      this.emit('error', err)
      throw err
    }
    if (this.next === 'none') {
      this.emit('update-not-available', { version: '0.1.0-alpha.1' })
      return null
    }
    this.emit('update-available', { version: '0.1.0-alpha.2' })
    this.emit('download-progress', { percent: 42.7 })
    this.emit('update-downloaded', { version: '0.1.0-alpha.2' })
    return null
  }
  install(isSilent: boolean, isForceRunAfter: boolean): boolean {
    this.installs.push([isSilent, isForceRunAfter])
    return true
  }
}

function setup(overrides: { settings?: Partial<Settings>; version?: string; backend?: FakeBackend | null } = {}) {
  const backend = overrides.backend === undefined ? new FakeBackend() : overrides.backend
  const notices: Array<[string, string]> = []
  let quits = 0
  let changes = 0
  const settings: Settings = { ...DEFAULT_SETTINGS, ...overrides.settings }
  const listeners = new Set<(s: Settings, changed: Array<keyof Settings>) => void>()
  const store = {
    settings,
    on: (_event: 'settings', fn: (s: Settings, changed: Array<keyof Settings>) => void) => (listeners.add(fn), () => void listeners.delete(fn)),
  }
  const change = (next: Partial<Settings>): void => {
    Object.assign(settings, next)
    for (const fn of listeners) fn(settings, Object.keys(next) as Array<keyof Settings>)
  }
  const deps: UpdaterDeps = {
    log,
    store: store as unknown as Store,
    notices: { add: (level: string, text: string) => (notices.push([level, text]), 'n') } as unknown as Notices,
    onChange: () => void changes++,
    version: overrides.version ?? '0.1.0-alpha.1',
    backend: backend as unknown as UpdaterBackend | null,
    quit: () => void quits++,
    firstCheckMs: 10,
    intervalMs: 60_000,
  }
  const updater = createUpdater(deps)
  return { updater, backend, notices, change, listeners, quits: () => quits, changes: () => changes }
}

const wait = (ms: number): Promise<void> => new Promise(r => setTimeout(r, ms))

test('updates: a copy without a backend reports unavailable and never installs', async () => {
  const { updater } = setup({ backend: null })
  assert.equal(updater.info.status, 'unavailable')
  await updater.check(true)
  assert.equal(updater.finishQuit(), false)
  updater.dispose()
})

test('updates: the backend is configured to download, follow pre-releases on alpha builds, and not install on its own', () => {
  const alpha = setup()
  assert.equal(alpha.backend!.autoDownload, true)
  assert.equal(alpha.backend!.autoInstallOnAppQuit, false)
  assert.equal(alpha.backend!.allowPrerelease, true)
  alpha.updater.dispose()
  const stable = setup({ version: '1.0.0' })
  assert.equal(stable.backend!.allowPrerelease, false)
  stable.updater.dispose()
})

test('updates: the first automatic check runs after the delay, and not when turned off', async () => {
  const on = setup({ settings: { autoUpdate: true } })
  await wait(40)
  assert.equal(on.backend!.checks, 1)
  on.updater.dispose()
  const off = setup({ settings: { autoUpdate: false } })
  await wait(40)
  assert.equal(off.backend!.checks, 0)
  off.updater.dispose()
})

test('updates: off by default, but a manual check still downloads and installs on quit', async () => {
  assert.equal(DEFAULT_SETTINGS.autoUpdate, false)
  const s = setup()
  await wait(40)
  assert.equal(s.backend!.checks, 0)
  s.backend!.next = 'update'
  await s.updater.check(true)
  assert.equal(s.backend!.checks, 1)
  assert.equal(s.updater.info.status, 'ready')
  assert.equal(s.updater.finishQuit(), true)
  assert.deepEqual(s.backend!.installs, [[true, false]])
  s.updater.dispose()
})

test('updates: turning automatic updates on checks soon, not at the next interval', async () => {
  const s = setup()
  await wait(40)
  assert.equal(s.backend!.checks, 0)
  s.change({ showNotifications: false })
  await wait(40)
  assert.equal(s.backend!.checks, 0, 'other settings do not start a check')
  s.change({ autoUpdate: true })
  await wait(40)
  assert.equal(s.backend!.checks, 1)
  s.change({ autoUpdate: false })
  await wait(40)
  assert.equal(s.backend!.checks, 1, 'turning it off starts nothing')
  s.updater.dispose()
  assert.equal(s.listeners.size, 0, 'dispose stops listening')
})

test('updates: a downloaded update is ready, installs silently on quit without reopening', async () => {
  const { updater, backend } = setup()
  backend!.next = 'update'
  await updater.check(false)
  assert.deepEqual({ status: updater.info.status, version: updater.info.version }, { status: 'ready', version: '0.1.0-alpha.2' })
  assert.equal(updater.finishQuit(), true)
  assert.deepEqual(backend!.installs, [[true, false]])
  updater.dispose()
})

test('updates: restart to update quits, then installs and reopens', async () => {
  const s = setup()
  s.backend!.next = 'update'
  await s.updater.check(false)
  s.updater.restartToUpdate()
  assert.equal(s.quits(), 1)
  assert.equal(s.updater.finishQuit(), true)
  assert.deepEqual(s.backend!.installs, [[true, true]])
  s.updater.dispose()
})

test('updates: restart does nothing before an update is ready; quitting without one installs nothing', async () => {
  const s = setup()
  s.updater.restartToUpdate()
  assert.equal(s.quits(), 0)
  assert.equal(s.updater.finishQuit(), false)
  assert.deepEqual(s.backend!.installs, [])
  s.updater.dispose()
})

test('updates: manual checks tell the user the result, automatic ones stay quiet', async () => {
  const s = setup({ settings: { autoUpdate: false } })
  await s.updater.check(false)
  assert.equal(s.notices.length, 0)
  assert.equal(s.updater.info.status, 'idle')
  assert.ok(s.updater.info.checkedAt)
  await s.updater.check(true)
  assert.deepEqual(s.notices.map(n => n[0]), ['info'])
  s.backend!.next = 'fail'
  await s.updater.check(false)
  assert.equal(s.updater.info.status, 'error')
  assert.equal(s.notices.length, 1)
  await s.updater.check(true)
  assert.deepEqual(s.notices.map(n => n[0]), ['info', 'warning'])
  s.updater.dispose()
})

test('updates: an error after the download keeps the update installable', async () => {
  const s = setup()
  s.backend!.next = 'update'
  await s.updater.check(false)
  s.backend!.emit('error', new Error('later failure'))
  assert.equal(s.updater.info.status, 'ready')
  assert.equal(s.updater.finishQuit(), true)
  s.updater.dispose()
})
