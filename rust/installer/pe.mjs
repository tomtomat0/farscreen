// Reads the DLL imports of Windows programs and checks that a folder to be installed is complete:
// every DLL that the exe (or a DLL beside it) loads is either part of Windows or in the folder.
// Plain Node, no objdump, so the same check runs on any PC and in CI.
import { readFileSync, readdirSync } from 'node:fs'
import { join } from 'node:path'

const MACHINE_X64 = 0x8664

/** Imports of one PE file: normal and delay-loaded DLL names, and the machine type. */
export function readImports(bytes) {
  const buf = Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes)
  const fail = why => {
    throw new Error(`not a valid PE file: ${why}`)
  }
  if (buf.length < 0x40 || buf.readUInt16LE(0) !== 0x5a4d) fail('no MZ header')
  const pe = buf.readUInt32LE(0x3c)
  if (pe + 24 > buf.length || buf.readUInt32LE(pe) !== 0x00004550) fail('no PE signature')
  const machine = buf.readUInt16LE(pe + 4)
  const sectionCount = buf.readUInt16LE(pe + 6)
  const optionalSize = buf.readUInt16LE(pe + 20)
  const opt = pe + 24
  const magic = buf.readUInt16LE(opt)
  if (magic !== 0x10b && magic !== 0x20b) fail(`unknown optional header ${magic.toString(16)}`)
  const plus = magic === 0x20b
  const imageBase = plus ? buf.readBigUInt64LE(opt + 24) : BigInt(buf.readUInt32LE(opt + 28))
  const dirCount = buf.readUInt32LE(opt + (plus ? 108 : 92))
  const dirs = opt + (plus ? 112 : 96)
  const dir = index => (index < dirCount ? { rva: buf.readUInt32LE(dirs + index * 8), size: buf.readUInt32LE(dirs + index * 8 + 4) } : { rva: 0, size: 0 })

  const sections = []
  for (let i = 0, at = opt + optionalSize; i < sectionCount; i++, at += 40) {
    sections.push({
      va: buf.readUInt32LE(at + 12),
      size: Math.max(buf.readUInt32LE(at + 8), buf.readUInt32LE(at + 16)),
      raw: buf.readUInt32LE(at + 20),
    })
  }
  const offset = rva => {
    const s = sections.find(s => rva >= s.va && rva < s.va + s.size)
    if (!s) fail(`address ${rva.toString(16)} is in no section`)
    const at = s.raw + (rva - s.va)
    if (at >= buf.length) fail(`address ${rva.toString(16)} is past the end of the file`)
    return at
  }
  const cString = rva => {
    const at = offset(rva)
    const end = buf.indexOf(0, at)
    if (end < 0 || end - at > 512) fail('unterminated DLL name')
    return buf.toString('latin1', at, end)
  }

  const imports = []
  const normal = dir(1)
  if (normal.rva) {
    // IMAGE_IMPORT_DESCRIPTOR, 20 bytes each, ends with an all-zero entry.
    for (let at = offset(normal.rva); ; at += 20) {
      if (at + 20 > buf.length) fail('import table runs past the end')
      const name = buf.readUInt32LE(at + 12)
      if (name === 0 && buf.readUInt32LE(at) === 0 && buf.readUInt32LE(at + 16) === 0) break
      imports.push(cString(name))
    }
  }
  const delayed = []
  const delay = dir(13)
  if (delay.rva) {
    // IMAGE_DELAYLOAD_DESCRIPTOR, 32 bytes each. Attribute bit 0 clear means old style: addresses are VAs.
    for (let at = offset(delay.rva); ; at += 32) {
      if (at + 32 > buf.length) fail('delay import table runs past the end')
      const attributes = buf.readUInt32LE(at)
      let name = buf.readUInt32LE(at + 4)
      if (name === 0) break
      if ((attributes & 1) === 0) name = Number(BigInt(name) - imageBase)
      delayed.push(cString(name))
    }
  }
  return { machine, imports: unique(imports), delayed: unique(delayed) }
}

function unique(names) {
  const seen = new Map()
  for (const n of names) if (!seen.has(n.toLowerCase())) seen.set(n.toLowerCase(), n)
  return [...seen.values()]
}

// DLLs that Windows 10 (1809 or later) and 11 x64 have in System32; the Media Foundation ones
// below are missing on N editions without the Media Feature Pack. Anything else that is imported
// must be installed beside the exe. A file being in System32 on the build PC is no proof: that is
// where other programs drop runtimes that a user's PC may lack.
export const SYSTEM_DLLS = new Set(
  `advapi32 avrt bcrypt bcryptprimitives cfgmgr32 combase comctl32 comdlg32 crypt32 cryptbase
  d2d1 d3d11 d3d12 d3d9 d3dcompiler_47 dbghelp dcomp dnsapi dwmapi dwrite dxgi dxva2 evr gdi32
  gdiplus hid imm32 iphlpapi kernel32 kernelbase ksuser mf mfplat mfreadwrite mmdevapi msimg32
  mswsock msvcp_win msvcrt ncrypt netapi32 ntdll ole32 oleacc oleaut32 powrprof propsys psapi
  rpcrt4 secur32 setupapi shcore shell32 shlwapi sspicli ucrtbase urlmon user32 userenv uxtheme
  version winhttp wininet winmm wintrust wlanapi ws2_32 wtsapi32 windowscodecs bluetoothapis
  bthprops.cpl cryptnet dhcpcsvc fwpuclnt msi normaliz wevtapi wldap32 xinput1_4 mfsensorgroup
  mfcore coremessaging d3d10 d3d10_1 dinput8 hidparse resutils srvcli wkscli windows.storage
  dxcore ninput twinapi.appcore uiautomationcore wer winspool.drv`
    .split(/\s+/)
    .filter(Boolean)
    .map(n => (n.includes('.') ? n : `${n}.dll`)),
)

// Media Foundation, absent on Windows N without the Media Feature Pack. Imported normally (not
// delay-loaded), any of them keeps the exe from starting there at all.
export const NOT_ON_WINDOWS_N = new Set(['mf.dll', 'mfplat.dll', 'mfreadwrite.dll', 'mfcore.dll', 'evr.dll', 'mfsensorgroup.dll'])

/** True for a DLL that comes with Windows itself. */
export function isSystemDll(name) {
  const n = name.toLowerCase()
  return SYSTEM_DLLS.has(n) || /^(api|ext)-ms-win-[a-z0-9-]+\.dll$/.test(n)
}

// Runtime DLLs of MinGW-w64 GCC. They are never part of Windows, whatever System32 holds.
export function isMingwRuntime(name) {
  return /^(libgcc_s_[a-z0-9]+-1|libwinpthread-1|libstdc\+\+-6|libgomp-1|libatomic-1|libssp-0|libquadmath-0)\.dll$/i.test(name)
}

/** True when a program names `dll` as text (ASCII or UTF-16), as a LoadLibrary call needs. */
export function mentions(bytes, dll) {
  const lower = Buffer.from(bytes).toString('latin1').toLowerCase()
  return lower.includes(dll.toLowerCase()) || lower.includes(Buffer.from(dll.toLowerCase(), 'utf16le').toString('latin1'))
}

/**
 * Checks the folder that will be installed. `entry` is the exe's file name. Walks the imports of
 * the exe and of every DLL in the folder that it reaches. `loaded` names DLLs that the exe opens
 * with LoadLibrary (the shell does so for WebView2Loader.dll, so the tray works without it): they
 * count as used when the exe names them, and their imports are walked too. Returns what was found;
 * `missing` lists DLLs that are neither system DLLs nor in the folder, `wrongMachine` files that
 * are not x64, `unused` DLLs in the folder that nothing loads, `notOnWindowsN` normal imports of
 * NOT_ON_WINDOWS_N.
 */
export function checkFolder(folder, entry, loaded = []) {
  const present = new Map(readdirSync(folder).map(f => [f.toLowerCase(), f]))
  const report = { files: {}, missing: [], wrongMachine: [], unused: [], loaded: [], notOnWindowsN: [] }
  const queue = [entry]
  const visited = new Set()
  const entryBytes = readFileSync(join(folder, entry))
  for (const dll of loaded) {
    if (!mentions(entryBytes, dll)) continue
    report.loaded.push(dll)
    const local = present.get(dll.toLowerCase())
    if (local) queue.push(local)
    else report.missing.push({ dll, by: `${entry} (LoadLibrary)` })
  }
  while (queue.length) {
    const file = queue.shift()
    if (visited.has(file.toLowerCase())) continue
    visited.add(file.toLowerCase())
    const info = readImports(readFileSync(join(folder, file)))
    report.files[file] = info
    if (info.machine !== MACHINE_X64) report.wrongMachine.push(file)
    for (const dll of info.imports) if (NOT_ON_WINDOWS_N.has(dll.toLowerCase())) report.notOnWindowsN.push({ dll, by: file })
    for (const dll of [...info.imports, ...info.delayed]) {
      const local = present.get(dll.toLowerCase())
      if (local && !isSystemDll(dll)) queue.push(local)
      else if (!isSystemDll(dll)) report.missing.push({ dll, by: file })
    }
  }
  for (const [lower, name] of present) if (lower.endsWith('.dll') && !visited.has(lower)) report.unused.push(name)
  return report
}
