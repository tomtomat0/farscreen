// Reads what a Linux program needs from its ELF file, without running it and without binutils:
// the libraries it names, the symbol versions it wants from them, whether symbols are left in it.
// The counterpart of pe.mjs. x86_64 only, which is all we build.

const PT_LOAD = 1
const PT_DYNAMIC = 2
const PT_INTERP = 3
const DT_NEEDED = 1
const DT_STRTAB = 5
const DT_RPATH = 15
const DT_RUNPATH = 29
const DT_VERNEED = 0x6ffffffe
const DT_VERNEEDNUM = 0x6fffffff
const SHT_SYMTAB = 2

/** The newest symbol versions that Ubuntu 22.04 has, our oldest system (LINUX.md, port rule 6). */
export const NEWEST = { GLIBC: '2.35', GLIBCXX: '3.4.30', CXXABI: '1.3.13', GCC: '12.0.0' }

/** Reads `bytes`; throws when it is no 64-bit little-endian ELF file. */
export function readElf(bytes) {
  if (bytes.length < 64 || bytes.readUInt32BE(0) !== 0x7f454c46) throw new Error('not an ELF file')
  if (bytes[4] !== 2 || bytes[5] !== 1) throw new Error('not a 64-bit little-endian ELF file')
  const u16 = at => bytes.readUInt16LE(at)
  const u32 = at => bytes.readUInt32LE(at)
  const u64 = at => Number(bytes.readBigUInt64LE(at))
  const text = at => bytes.toString('utf8', at, bytes.indexOf(0, at))

  const segments = []
  for (let i = 0, at = u64(32); i < u16(56); i++, at += u16(54)) {
    segments.push({ type: u32(at), offset: u64(at + 8), address: u64(at + 16), size: u64(at + 32) })
  }
  const offsetOf = address => {
    const s = segments.find(p => p.type === PT_LOAD && address >= p.address && address < p.address + p.size)
    if (!s) throw new Error(`address 0x${address.toString(16)} is in no segment`)
    return address - s.address + s.offset
  }

  const dynamic = segments.find(p => p.type === PT_DYNAMIC)
  const entries = []
  if (dynamic) {
    for (let at = dynamic.offset; at + 16 <= dynamic.offset + dynamic.size; at += 16) {
      const tag = u64(at)
      if (tag === 0) break
      entries.push([tag, u64(at + 8)])
    }
  }
  const value = tag => entries.find(e => e[0] === tag)?.[1]
  const strings = value(DT_STRTAB) === undefined ? 0 : offsetOf(value(DT_STRTAB))
  const named = tag => entries.filter(e => e[0] === tag).map(e => text(strings + e[1]))

  // Library to the versions wanted from it, for example libc.so.6 to GLIBC_2.34.
  const versions = {}
  if (value(DT_VERNEED) !== undefined) {
    let at = offsetOf(value(DT_VERNEED))
    for (let i = 0; i < (value(DT_VERNEEDNUM) ?? 0); i++) {
      const wanted = (versions[text(strings + u32(at + 4))] ??= [])
      let aux = at + u32(at + 8)
      for (let k = 0; k < u16(at + 2); k++) {
        wanted.push(text(strings + u32(aux + 8)))
        aux += u32(aux + 12)
      }
      at += u32(at + 12)
    }
  }

  let symbols = false
  for (let i = 0, at = u64(40); at > 0 && i < u16(60); i++, at += u16(58)) if (u32(at + 4) === SHT_SYMTAB) symbols = true

  const interpreter = segments.find(p => p.type === PT_INTERP)
  return {
    machine: u16(18),
    interpreter: interpreter ? text(interpreter.offset) : null,
    needed: named(DT_NEEDED),
    searchPaths: [...named(DT_RPATH), ...named(DT_RUNPATH)],
    versions,
    stripped: !symbols,
  }
}

/** Compares dotted numbers: negative when `a` is older. */
export function compareVersions(a, b) {
  const x = a.split('.').map(Number)
  const y = b.split('.').map(Number)
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    const d = (x[i] ?? 0) - (y[i] ?? 0)
    if (d) return d
  }
  return 0
}

/** The newest `family` version (GLIBC, GLIBCXX) that the program wants, or null. */
export function newestWanted(elf, family) {
  const found = Object.values(elf.versions).flat().map(v => new RegExp(`^${family}_(\\d[\\d.]*)$`).exec(v)?.[1]).filter(Boolean)
  return found.sort(compareVersions).at(-1) ?? null
}

/** Why this file cannot be shipped as our program; empty when it can. */
export function elfProblems(elf) {
  const problems = []
  if (elf.machine !== 62) problems.push('not built for x86_64')
  if (elf.interpreter !== '/lib64/ld-linux-x86-64.so.2') problems.push(`its loader is ${elf.interpreter ?? 'missing'}, want /lib64/ld-linux-x86-64.so.2 (glibc)`)
  if (!elf.stripped) problems.push('not stripped: its symbol table is still in it')
  if (elf.searchPaths.length) problems.push(`looks for libraries in ${elf.searchPaths.join(', ')}, a path of the build machine`)
  for (const [family, newest] of Object.entries(NEWEST)) {
    const wanted = newestWanted(elf, family)
    if (wanted && compareVersions(wanted, newest) > 0) {
      const by = Object.entries(elf.versions).filter(([, v]) => v.includes(`${family}_${wanted}`)).map(([lib]) => lib)
      problems.push(`needs ${family}_${wanted} (${by.join(', ')}); Ubuntu 22.04 has ${newest}`)
    }
  }
  // GLIBC_PRIVATE and the like promise nothing beyond the build machine's own glibc.
  const inner = Object.values(elf.versions).flat().filter(v => /_PRIVATE$/.test(v))
  if (inner.length) problems.push(`uses private symbols: ${[...new Set(inner)].join(', ')}`)
  return problems
}
