/**
 * Telling virtual monitors from physical ones, and the virtual display drivers we know about.
 * Pure functions plus the PowerShell inventory script whose JSON they consume.
 */
import type { VirtualDisplayInfo } from '../../shared/model.ts'

/** EDID monitor names (Electron's Display.label) of known virtual display drivers. */
const VIRTUAL_LABEL = /^(VDD by MTT|ParsecVDA|SudoMakerVDD|IddSampleDriver|Virtual Display)\b/i
/** WMI instance / PnP id prefixes of virtual monitors: VDD (MTT1337), SudoVDA (SMKD1CE), Parsec (PSCCDD0). */
const VIRTUAL_PNP = /^DISPLAY\\(MTT1337|SMKD1CE|PSCCDD0)\\/i
/** Root- or software-enumerated parents are software devices, GPUs are PCI\, USB docks USB\. */
const SOFTWARE_PARENT = /^(ROOT|SWD)\\/i

/** DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY values that matter here. */
const OUT_MIRACAST = 15
const OUT_INDIRECT_WIRED = 16
const OUT_INDIRECT_VIRTUAL = 17
const OUT_INTERNAL = 0x80000000
const OUT_DP_EMBEDDED = 11
const OUT_UDI_EMBEDDED = 13

export type DisplayKind = 'internal' | 'physical' | 'virtual' | 'wireless' | 'unknown'
export type VirtualDriverKind = 'vdd' | 'sudovda' | 'parsec' | 'usbmmidd' | 'other'

export interface InventoryMonitor {
  /** WMI InstanceName, e.g. DISPLAY\MTT1337\5&1a2b&0&UID256_0 */
  instance: string
  manufacturer: string
  product: string
  /** EDID monitor name ('' when the EDID has none). */
  name: string
  outputTechnology: number | null
  active: boolean
  /** PnP instance id of the parent adapter, when it was looked up. */
  parent: string | null
}

export interface InventoryAdapter {
  name: string
  instanceId: string
  /** PnP status: OK, Error (e.g. disabled), Degraded, Unknown. */
  status: string
  /** ConfigManagerErrorCode: 0 = working, 22 = disabled by the user. */
  problem: number
  hardwareIds: string[]
}

export interface Inventory {
  monitors: InventoryMonitor[]
  adapters: InventoryAdapter[]
}

export interface VirtualAdapter {
  kind: VirtualDriverKind
  name: string
  instanceId: string
  enabled: boolean
}

/** True for monitor names that belong to a known virtual display driver. */
export function isVirtualLabel(label: string): boolean {
  return VIRTUAL_LABEL.test(label.trim())
}

/** Software-enumerated adapters that drive real screens (no driver, RDP), not virtual monitors. */
const NOT_VIRTUAL_ADAPTER = /microsoft (basic|remote) display/i

export function classifyMonitor(m: InventoryMonitor, adapters: InventoryAdapter[] = []): DisplayKind {
  const tech = m.outputTechnology
  if (tech === OUT_INTERNAL || tech === OUT_DP_EMBEDDED || tech === OUT_UDI_EMBEDDED) return 'internal'
  if (VIRTUAL_PNP.test(m.instance)) return 'virtual'
  if (m.name && isVirtualLabel(m.name)) return 'virtual'
  if (tech === OUT_INDIRECT_VIRTUAL || tech === OUT_INDIRECT_WIRED) return 'virtual'
  if (tech === OUT_MIRACAST) return 'wireless'
  if (m.parent && SOFTWARE_PARENT.test(m.parent)) {
    const parent = m.parent.toLowerCase()
    const adapter = adapters.find(a => a.instanceId.toLowerCase() === parent)
    return adapter && NOT_VIRTUAL_ADAPTER.test(adapter.name) ? 'physical' : 'virtual'
  }
  return 'physical'
}

/**
 * Classifies an Electron display (label + internal flag) with the help of the inventory, joined by
 * EDID name (there is no shared numeric key).
 */
export function classifyDisplay(d: { label: string; internal: boolean }, inv: Inventory | null): DisplayKind {
  if (d.internal) return 'internal'
  if (isVirtualLabel(d.label)) return 'virtual'
  const m = d.label ? inv?.monitors.find(x => x.name !== '' && x.name === d.label) : undefined
  if (m) return classifyMonitor(m, inv?.adapters)
  return inv ? 'unknown' : 'physical'
}

export function adapterKind(a: { name: string; hardwareIds: string[] }): VirtualDriverKind | null {
  const ids = a.hardwareIds.map(h => h.toLowerCase())
  const has = (id: string): boolean => ids.includes(id)
  const name = a.name.toLowerCase()
  if (has('root\\mttvdd') || has('mttvdd') || name === 'virtual display driver' || name.startsWith('iddsampledriver device hdr')) return 'vdd'
  if (has('root\\sudomaker\\sudovda') || has('sudovda') || name.includes('sudomaker')) return 'sudovda'
  if (has('root\\parsec\\vda') || name.includes('parsec virtual')) return 'parsec'
  if (has('usbmmidd') || name.includes('usb mobile monitor')) return 'usbmmidd'
  if (name.includes('iddsampledriver') || /virtual display/.test(name)) return 'other'
  return null
}

export function virtualAdapters(inv: Inventory): VirtualAdapter[] {
  const out: VirtualAdapter[] = []
  for (const a of inv.adapters) {
    const kind = adapterKind(a)
    if (!kind) continue
    out.push({ kind, name: a.name, instanceId: a.instanceId, enabled: a.problem === 0 && /^ok$/i.test(a.status) })
  }
  return out
}

export function activeVirtualMonitors(inv: Inventory): InventoryMonitor[] {
  return inv.monitors.filter(m => m.active && classifyMonitor(m, inv.adapters) === 'virtual')
}

/** Lower-cased EDID names of active virtual monitors (SudoVDA names monitors after the client). */
export function virtualMonitorNames(inv: Inventory): Set<string> {
  const names = new Set<string>()
  for (const m of activeVirtualMonitors(inv)) if (m.name) names.add(m.name.toLowerCase())
  return names
}

// ---------------------------------------------------------------------------------------------
// Parsing the inventory JSON (untrusted shape: PowerShell turns 1-element arrays into objects)
// ---------------------------------------------------------------------------------------------

const asArray = (v: unknown): unknown[] => (Array.isArray(v) ? v : v == null ? [] : [v])
const str = (v: unknown, max = 512): string => (typeof v === 'string' ? v.slice(0, max) : '')
const num = (v: unknown): number | null => (typeof v === 'number' && Number.isFinite(v) ? v : null)

export function parseInventory(raw: unknown): Inventory | null {
  if (!raw || typeof raw !== 'object') return null
  const o = raw as Record<string, unknown>
  const monitors = asArray(o.monitors)
    .slice(0, 64)
    .flatMap((m): InventoryMonitor[] => {
      if (!m || typeof m !== 'object') return []
      const r = m as Record<string, unknown>
      const instance = str(r.instance)
      if (!instance) return []
      return [
        {
          instance,
          manufacturer: str(r.manufacturer, 16),
          product: str(r.product, 16),
          name: str(r.name, 64).trim(),
          outputTechnology: num(r.outputTechnology),
          active: r.active !== false,
          parent: str(r.parent) || null,
        },
      ]
    })
  const adapters = asArray(o.adapters)
    .slice(0, 64)
    .flatMap((a): InventoryAdapter[] => {
      if (!a || typeof a !== 'object') return []
      const r = a as Record<string, unknown>
      const instanceId = str(r.instanceId)
      if (!instanceId) return []
      return [
        {
          name: str(r.name, 256),
          instanceId,
          status: str(r.status, 32) || 'Unknown',
          problem: num(r.problem) ?? 0,
          hardwareIds: asArray(r.hardwareIds).map(h => str(h)).filter(Boolean).slice(0, 32),
        },
      ]
    })
  return { monitors, adapters }
}

/**
 * One PowerShell run that lists monitors (WMI) and display adapters (PnP). The slow per-device
 * parent lookup only runs for monitors that are not already recognised.
 */
export const INVENTORY_SCRIPT = `
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$dec = { param($a) -join ($a | Where-Object { $_ -ne 0 } | ForEach-Object { [char]$_ }) }
$conn = @{}
Get-CimInstance -Namespace root\\wmi -ClassName WmiMonitorConnectionParams | ForEach-Object { $conn[$_.InstanceName] = [int64]$_.VideoOutputTechnology }
$mons = @(Get-CimInstance -Namespace root\\wmi -ClassName WmiMonitorID | ForEach-Object {
  $inst = $_.InstanceName; $pnp = $inst -replace '_\\d+$',''
  $tech = $conn[$inst]
  $parent = $null
  if ($inst -notmatch '^DISPLAY\\\\(MTT1337|SMKD1CE|PSCCDD0)\\\\' -and $tech -ne 2147483648) {
    $parent = (Get-PnpDeviceProperty -InstanceId $pnp -KeyName DEVPKEY_Device_Parent).Data
  }
  [pscustomobject]@{
    instance = $inst; manufacturer = (& $dec $_.ManufacturerName); product = (& $dec $_.ProductCodeID)
    name = (& $dec $_.UserFriendlyName); outputTechnology = $tech; active = [bool]$_.Active; parent = $parent
  }
})
$adapters = @(Get-PnpDevice -Class Display -PresentOnly | ForEach-Object {
  [pscustomobject]@{
    name = $_.FriendlyName; instanceId = $_.InstanceId; status = "$($_.Status)"
    problem = [int]$_.ConfigManagerErrorCode; hardwareIds = @($_.HardwareID)
  }
})
[pscustomobject]@{ monitors = $mons; adapters = $adapters } | ConvertTo-Json -Depth 4 -Compress
`

// ---------------------------------------------------------------------------------------------
// User-facing state
// ---------------------------------------------------------------------------------------------

export const VDD_WINGET = 'winget install --id VirtualDrivers.Virtual-Display-Driver -e'

const DRIVER_NAMES: Record<VirtualDriverKind, string> = {
  vdd: 'Virtual Display Driver',
  sudovda: 'SudoVDA (Apollo)',
  parsec: 'Parsec Virtual Display',
  usbmmidd: 'USB Mobile Monitor Virtual Display',
  other: 'Virtual display driver',
}

export interface DeriveInput {
  platform: 'win32' | 'darwin' | 'linux'
  /** null when the inventory could not be read. */
  inventory: Inventory | null
  /** The VDD control pipe answered. */
  vddPipe: boolean
}

export function deriveVirtualDisplayInfo({ platform, inventory, vddPipe }: DeriveInput): VirtualDisplayInfo {
  if (platform !== 'win32') {
    return {
      driverInstalled: false,
      controllable: false,
      active: false,
      hint:
        platform === 'darwin'
          ? 'Extending the desktop to a virtual display is available on Windows only. On a Mac, use Displays in System Settings.'
          : 'Extending the desktop to a virtual display is available on Windows only.',
    }
  }
  const adapters = inventory ? virtualAdapters(inventory) : []
  const active = inventory ? activeVirtualMonitors(inventory).length > 0 : false
  const vdd = adapters.find(a => a.kind === 'vdd')
  if (vdd || vddPipe) {
    const enabled = vddPipe || (vdd?.enabled ?? false)
    let hint: string
    if (!enabled) {
      hint =
        'The Virtual Display Driver is switched off. Turn the virtual display on here (Windows asks for administrator permission) or enable it in Device Manager.'
    } else if (active) {
      hint = 'Windows treats the virtual display as an extra screen. If it shows the same picture as your main screen, press Windows+P and choose Extend.'
    } else {
      hint = 'The Virtual Display Driver is installed but shows no screen right now. Turn the virtual display on to add one.'
    }
    // Switching needs the adapter's instance id (pnputil) or the control pipe.
    return { driverInstalled: true, driverName: DRIVER_NAMES.vdd, controllable: !!vdd || vddPipe, active, hint }
  }
  const other = adapters[0]
  if (other) {
    const hints: Record<VirtualDriverKind, string> = {
      vdd: '',
      sudovda: 'Apollo creates its virtual displays itself while it streams. Start it in Apollo and the display shows up here.',
      parsec: 'Parsec adds its virtual display while a Parsec session uses it. Add it in Parsec and it shows up here.',
      usbmmidd: 'Add or remove screens of this driver with its own tools. Farscreen lists them when they are attached.',
      other: 'Add or remove screens of this driver with its own tools. Farscreen lists them when they are attached.',
    }
    return { driverInstalled: true, driverName: DRIVER_NAMES[other.kind], controllable: false, active, hint: hints[other.kind] }
  }
  if (active) {
    return {
      driverInstalled: true,
      driverName: DRIVER_NAMES.other,
      controllable: false,
      active: true,
      hint: 'A virtual display is attached. Farscreen lists it with your screens.',
    }
  }
  return {
    driverInstalled: false,
    controllable: false,
    active: false,
    hint:
      'Windows needs a display driver to add an extra screen, and Farscreen does not install drivers. ' +
      `To add one, install the free Virtual Display Driver, for example with: ${VDD_WINGET}`,
  }
}
