/**
 * Platform integration, Windows first: virtual display detection and control, the Windows Cast
 * (Miracast) panel, a read-only firewall check and pointer/keyboard input for the phone remote.
 * macOS and Linux get graceful no-ops and hints. No Electron imports: everything runs under node.
 */
import { isDeepStrictEqual } from 'node:util'
import { FarscreenError } from '../../shared/model.ts'
import type { Settings, VirtualDisplayInfo } from '../../shared/model.ts'
import { Emitter } from '../core/emitter.ts'
import type { Logger, Notices, PlatformEvents, PlatformService } from '../core/types.ts'
import type { CreatePlatformService } from '../core/wiring.ts'
import { INVENTORY_SCRIPT, deriveVirtualDisplayInfo, isVirtualLabel, parseInventory, virtualAdapters, virtualMonitorNames } from './classify.ts'
import type { Inventory } from './classify.ts'
import { firewallScript, firewallVerdict, parseFirewallFacts } from './firewall.ts'
import { InputHelper } from './input-helper.ts'
import type { InputCommand } from './input-map.ts'
import { defaultSpawn, lastJsonLine, makeScriptRunner, runElevated } from './powershell.ts'
import type { ChildLike, RunScript, SpawnLike } from './powershell.ts'
import { VddClient } from './vdd.ts'

/** Undocumented but long-standing URI of the "Connect to a wireless display" flyout (Win+K). */
export const CAST_URI = 'ms-settings-connectabledevices:devicediscovery'
export const CAST_FALLBACK_URI = 'ms-settings:display'
export const MAC_DISPLAYS_URI = 'x-apple.systempreferences:com.apple.preference.displays'

const INVENTORY_TIMEOUT_MS = 30_000
const FIREWALL_TIMEOUT_MS = 20_000
const FIREWALL_CACHE_MS = 60_000
const SWITCH_WAIT_MS = 25_000
const SWITCH_POLL_MS = 1500
const SAFE_INSTANCE_ID = /^[A-Za-z0-9\\&_.#{}-]{1,200}$/

export interface PlatformOptions {
  platform: 'win32' | 'darwin' | 'linux'
  log: Logger
  notices?: Notices
  runScript?: RunScript
  vdd?: VddClient
  spawn?: SpawnLike
  /** Program whose firewall rules are inspected (default process.execPath). */
  execPath?: string
  /** Called when the set of virtual monitor names changed (sources should re-classify). */
  onVirtualNamesChanged?: () => void
  /** Input helper tuning (tests). */
  inputHelper?: InputHelper
  sleep?: (ms: number) => Promise<void>
}

export class Platform extends Emitter<PlatformEvents> implements PlatformService {
  private info: VirtualDisplayInfo
  private inventory: Inventory | null = null
  private names = new Set<string>()
  private refreshing: Promise<VirtualDisplayInfo> | null = null
  private switching: Promise<VirtualDisplayInfo> | null = null
  private firewall: { at: number; reachable: boolean } | null = null
  private firewallRun: Promise<boolean> | null = null
  private readonly helper: InputHelper | null
  private readonly runScript: RunScript
  private readonly vdd: VddClient
  private readonly spawn: SpawnLike
  private readonly log: Logger
  private readonly sleep: (ms: number) => Promise<void>
  private disposed = false
  private readonly o: PlatformOptions

  constructor(options: PlatformOptions) {
    super()
    const o = options
    this.o = o
    this.log = o.log
    this.runScript = o.runScript ?? makeScriptRunner()
    this.vdd = o.vdd ?? new VddClient()
    this.spawn = o.spawn ?? defaultSpawn
    this.sleep = o.sleep ?? (ms => new Promise(r => setTimeout(r, ms)))
    this.info = o.platform === 'win32' ? { driverInstalled: false, controllable: false, active: false } : this.derive()
    this.helper =
      o.platform === 'win32'
        ? (o.inputHelper ??
          new InputHelper({
            log: o.log.child('input'),
            onUnsupported: () =>
              o.notices?.add(
                'warning',
                'Farscreen cannot move the pointer or type on this computer because Windows did not let its input helper start.',
              ),
            onBlocked: () =>
              o.notices?.add(
                'info',
                'Windows ignored input from the remote for the window in front. Programs running as administrator do not accept remote input.',
              ),
          }))
        : null
  }

  get virtualDisplay(): VirtualDisplayInfo {
    return this.info
  }

  // ---- virtual display -----------------------------------------------------------------------

  refreshVirtualDisplay(): Promise<VirtualDisplayInfo> {
    this.refreshing ??= this.doRefresh().finally(() => {
      this.refreshing = null
    })
    return this.refreshing
  }

  private async doRefresh(): Promise<VirtualDisplayInfo> {
    if (this.o.platform !== 'win32' || this.disposed) return this.info
    const [pipe, inventory] = await Promise.all([this.vdd.ping(), this.readInventory()])
    if (this.disposed) return this.info
    if (inventory) this.inventory = inventory
    const names = this.inventory ? virtualMonitorNames(this.inventory) : new Set<string>()
    const namesChanged = !isDeepStrictEqual(names, this.names)
    this.names = names
    this.setInfo(deriveVirtualDisplayInfo({ platform: 'win32', inventory: this.inventory, vddPipe: pipe }))
    if (namesChanged) this.o.onVirtualNamesChanged?.()
    return this.info
  }

  private async readInventory(): Promise<Inventory | null> {
    const result = await this.runScript(INVENTORY_SCRIPT, INVENTORY_TIMEOUT_MS)
    const inv = parseInventory(lastJsonLine(result.stdout))
    if (!inv) this.log.warn(`display inventory unavailable${result.timedOut ? ' (timed out)' : ''}`)
    return inv
  }

  private derive(): VirtualDisplayInfo {
    return deriveVirtualDisplayInfo({ platform: this.o.platform, inventory: this.inventory, vddPipe: false })
  }

  private setInfo(next: VirtualDisplayInfo): void {
    if (isDeepStrictEqual(next, this.info)) return
    this.info = next
    this.emit('virtualDisplay', next)
  }

  setVirtualDisplay(enabled: boolean): Promise<VirtualDisplayInfo> {
    if (this.switching) {
      return Promise.reject(new FarscreenError('busy', 'The virtual display is already being switched. Wait a moment and try again.'))
    }
    this.switching = this.doSwitch(enabled).finally(() => {
      this.switching = null
    })
    return this.switching
  }

  private async doSwitch(enabled: boolean): Promise<VirtualDisplayInfo> {
    if (this.o.platform !== 'win32') {
      throw new FarscreenError('unsupported', 'Virtual displays are available on Windows only.')
    }
    const info = await this.refreshVirtualDisplay()
    if (info.active === enabled) return info
    const adapter = this.inventory ? virtualAdapters(this.inventory).find(a => a.kind === 'vdd') : undefined
    if (!info.driverInstalled || !info.controllable || info.driverName !== 'Virtual Display Driver') {
      throw new FarscreenError('unsupported', info.hint ?? 'No virtual display driver that Farscreen can switch is installed.')
    }
    if (enabled) {
      if (adapter && !adapter.enabled) {
        await this.setAdapter(adapter.instanceId, true)
      } else {
        // The adapter runs but shows no monitor: re-initialise it (it re-reads its settings, at least one screen).
        await this.vdd.reload().catch(err => {
          throw new FarscreenError('unreachable', 'The Virtual Display Driver did not respond. Restart it in Device Manager and try again.', {
            cause: err,
          })
        })
      }
    } else {
      // The driver always keeps at least one screen, so turning it off means switching the adapter off.
      if (!adapter) throw new FarscreenError('unsupported', 'Windows did not report the Virtual Display Driver adapter, so it cannot be switched off from here.')
      await this.setAdapter(adapter.instanceId, false)
    }
    return this.waitForActive(enabled)
  }

  /** pnputil /enable-device | /disable-device, elevated through the UAC prompt (explicit user action only). */
  private async setAdapter(instanceId: string, on: boolean): Promise<void> {
    if (!SAFE_INSTANCE_ID.test(instanceId)) throw new FarscreenError('internal', 'The display adapter has an unexpected name.')
    const root = process.env.SystemRoot || process.env.windir || 'C:\\Windows'
    const result = await runElevated(this.runScript, `${root}\\System32\\pnputil.exe`, `${on ? '/enable-device' : '/disable-device'} "${instanceId}"`)
    if (result === 'cancelled') {
      throw new FarscreenError('cancelled', `The virtual display was not switched ${on ? 'on' : 'off'} because Windows did not get administrator permission.`)
    }
    if (result === 'failed') {
      throw new FarscreenError('rejected', `Windows could not switch the virtual display ${on ? 'on' : 'off'}. Try it in Device Manager under Display adapters.`)
    }
  }

  private async waitForActive(enabled: boolean): Promise<VirtualDisplayInfo> {
    const deadline = Date.now() + SWITCH_WAIT_MS
    for (;;) {
      await this.sleep(SWITCH_POLL_MS)
      if (this.disposed) return this.info
      const info = await this.refreshVirtualDisplay()
      if (info.active === enabled) return info
      if (Date.now() >= deadline) {
        throw new FarscreenError(
          'unreachable',
          enabled
            ? 'The virtual display did not appear. Check the Virtual Display Driver in Device Manager.'
            : 'The virtual display is still attached. Check the Virtual Display Driver in Device Manager.',
        )
      }
    }
  }

  isVirtualMonitorName(name: string): boolean {
    if (typeof name !== 'string' || !name) return false
    return isVirtualLabel(name) || this.names.has(name.trim().toLowerCase())
  }

  // ---- Windows Cast (Miracast) ----------------------------------------------------------------

  async openSystemCast(): Promise<void> {
    if (this.o.platform === 'win32') {
      // explorer.exe starts even for an unknown scheme (and then shows a "find an app" dialog),
      // so check that the scheme is registered before choosing it.
      const registered = (await this.exitCode('reg.exe', ['query', `HKCR\\${CAST_URI.split(':')[0]}`], 5000)) === 0
      if (registered && (await this.launch('explorer.exe', [CAST_URI]))) return
      if (await this.launch('explorer.exe', [CAST_FALLBACK_URI])) return
      throw new FarscreenError('internal', 'Windows did not open the Cast panel. Press Windows+K to open it.')
    }
    if (this.o.platform === 'darwin') {
      if (await this.launch('open', [MAC_DISPLAYS_URI])) return
      throw new FarscreenError('internal', 'System Settings did not open. Choose a display from the Screen Mirroring menu instead.')
    }
    throw new FarscreenError('unsupported', 'Wireless displays (Miracast) can only be opened from Farscreen on Windows.')
  }

  /** Exit code of a short helper program, null when it failed to run or timed out. */
  private exitCode(command: string, args: string[], timeoutMs: number): Promise<number | null> {
    return new Promise(resolve => {
      let settled = false
      const done = (code: number | null): void => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        resolve(code)
      }
      const timer = setTimeout(() => {
        try {
          child?.kill()
        } catch {
          /* gone */
        }
        done(null)
      }, timeoutMs)
      let child: ChildLike | null = null
      try {
        child = this.spawn(command, args, { windowsHide: true, stdio: ['ignore', 'ignore', 'ignore'] })
        child.on('error', () => done(null))
        child.on('exit', code => done(code))
      } catch {
        done(null)
      }
    })
  }

  /** Resolves true once the process started. Its exit code means nothing (explorer.exe returns 1). */
  private launch(command: string, args: string[]): Promise<boolean> {
    return new Promise(resolve => {
      let settled = false
      const done = (ok: boolean): void => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        resolve(ok)
      }
      const timer = setTimeout(() => done(true), 3000)
      try {
        const child = this.spawn(command, args, { windowsHide: false, detached: true, stdio: ['ignore', 'ignore', 'ignore'] })
        child.on('error', err => {
          this.log.warn(`could not start ${command}: ${err.message}`)
          done(false)
        })
        child.on('spawn', () => done(true))
        child.unref?.()
      } catch (err) {
        this.log.warn(`could not start ${command}`, err)
        done(false)
      }
    })
  }

  // ---- input ---------------------------------------------------------------------------------

  input(command: InputCommand): void {
    if (this.disposed || !this.helper) return
    this.helper.handle(command)
  }

  /** The remote's input switch changed. */
  setInputAllowed(allowed: boolean): void {
    if (!this.helper) return
    if (allowed) this.helper.reset()
    else this.helper.stop()
  }

  // ---- firewall ------------------------------------------------------------------------------

  async checkInboundReachable(port: number): Promise<boolean> {
    if (this.o.platform !== 'win32' || this.disposed || !Number.isInteger(port) || port <= 0) return true
    if (this.firewall && Date.now() - this.firewall.at < FIREWALL_CACHE_MS) return this.firewall.reachable
    this.firewallRun ??= this.readFirewall().finally(() => {
      this.firewallRun = null
    })
    return this.firewallRun
  }

  private async readFirewall(): Promise<boolean> {
    try {
      const result = await this.runScript(firewallScript(this.o.execPath ?? process.execPath), FIREWALL_TIMEOUT_MS)
      const facts = parseFirewallFacts(lastJsonLine(result.stdout))
      // Unknown means "do not alarm the user".
      const verdict = facts ? firewallVerdict(facts) : 'undecided'
      if (verdict === 'blocked') this.log.info('Windows Firewall has a rule that blocks incoming connections to Farscreen')
      const reachable = verdict !== 'blocked'
      this.firewall = { at: Date.now(), reachable }
      return reachable
    } catch (err) {
      this.log.debug('firewall check failed', err)
      return true
    }
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.helper?.dispose()
    this.removeAllListeners()
  }
}

export const createPlatformService: CreatePlatformService = deps => {
  const { app, log, store, state, bus, notices } = deps
  const platform = new Platform({
    platform: app.platform,
    log: log.child('platform'),
    notices,
    onVirtualNamesChanged: () => {
      void bus.execute({ type: 'sources.refresh' }, 'internal').catch(() => undefined)
    },
  })
  state.provide('virtualDisplay', () => platform.virtualDisplay)
  platform.on('virtualDisplay', () => state.invalidate())

  bus.register('virtualDisplay.refresh', async () => {
    await platform.refreshVirtualDisplay()
  })
  bus.register('virtualDisplay.enable', async () => {
    await platform.setVirtualDisplay(true)
  })
  bus.register('virtualDisplay.disable', async () => {
    await platform.setVirtualDisplay(false)
  })
  bus.register('app.openSystemCast', () => platform.openSystemCast())
  const input = (command: InputCommand): void => platform.input(command)
  bus.register('input.pointerMove', input)
  bus.register('input.pointerButton', input)
  bus.register('input.scroll', input)
  bus.register('input.text', input)
  bus.register('input.key', input)

  const offSettings = store.on('settings', (settings: Settings, changed: Array<keyof Settings>) => {
    if (changed.includes('remoteInputEnabled')) platform.setInputAllowed(settings.remoteInputEnabled)
  })
  const dispose = platform.dispose.bind(platform)
  platform.dispose = () => {
    offSettings()
    dispose()
  }
  return platform
}
