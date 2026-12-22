// The notices of the Rust standard library for THIRD_PARTY_NOTICES.md, read from the installed
// toolchain. COPYRIGHT-library.html lists every crate that std uses on any target, but not those
// of its backtrace code, so the crates come from the compiled library itself: one .rmeta file
// each, with the crate's name and version in its source paths.
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync, readdirSync } from 'node:fs'
import { join } from 'node:path'

// Only the test harness (libtest) uses these; it is never linked into a program.
const TEST_ONLY = new Set(['getopts'])
// Parts of std's own source that are not compiled for Windows.
const NOT_WINDOWS = /\/fuchsia\.rs$/

const ENTITIES = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'" }

/** Turns the HTML escapes of the notice files back into text. */
export function unescapeHtml(text) {
  return text.replace(/&(?:#x([0-9a-f]+)|#(\d+)|([a-z]+));/gi, (all, hex, dec, name) => {
    if (hex) return String.fromCodePoint(parseInt(hex, 16))
    if (dec) return String.fromCodePoint(Number(dec))
    return ENTITIES[name.toLowerCase()] ?? all
  })
}

const values = (html, label) => [...html.matchAll(new RegExp(`<b>${label}:</b>\\s*([\\s\\S]*?)</p>`, 'g'))].map(m => unescapeHtml(m[1].replace(/<[^>]*>/g, '')).trim())

/** The crates of a Rust notice file: "name version" to licence, authors and notice files. */
export function parseCrates(html) {
  const crates = new Map()
  const start = html.indexOf('id="out-of-tree-dependencies"')
  if (start < 0) throw new Error('the Rust notice file has no list of out-of-tree dependencies')
  for (const part of html.slice(start).split('<h3>').slice(1)) {
    const m = /^\s*\S+\s+([A-Za-z0-9_-]+?)-(\d+\.\d+\.\d+[^<\s]*)\s*<\/h3>/.exec(part)
    if (!m) throw new Error(`unreadable crate heading in the Rust notice file: ${part.slice(0, 60)}`)
    const files = [...part.matchAll(/<summary><code>([^<]*)<\/code><\/summary>\s*<pre>([\s\S]*?)<\/pre>/g)].map(f => ({ name: unescapeHtml(f[1]), text: unescapeHtml(f[2]) }))
    crates.set(`${m[1]} ${m[2]}`, { name: m[1], version: m[2], license: values(part, 'License')[0] ?? '', authors: values(part, 'Authors')[0] ?? '', files })
  }
  return crates
}

/** The entries for std's own source tree: path (may be empty), licence and copyright lines. */
export function parseInTree(html) {
  const from = html.indexOf('id="in-tree-files"')
  const to = html.indexOf('id="out-of-tree-dependencies"')
  if (from < 0 || to < from) throw new Error('the Rust notice file has no list of in-tree files')
  // Each entry is a <div>; the exceptions inside an entry are named relative to it.
  const open = []
  const entries = []
  for (const part of html.slice(from, to).split(/(?=<div\b)/).slice(1)) {
    const names = [...part.slice(0, part.indexOf('</p>')).matchAll(/<code>([^<]*)<\/code>/g)].map(m => unescapeHtml(m[1]))
    const folder = open.findLast(p => p && p !== '.')
    const path = names.map(n => (folder && !n.startsWith('library/') ? `${folder}/${n}` : n)).join(', ')
    entries.push({ path, license: values(part, 'License')[0] ?? '', copyright: values(part, 'Copyright') })
    open.push(path)
    for (let n = part.split('</div>').length - 1; n > 0; n--) open.pop()
  }
  return entries
}

/** Name and version of the crate that an .rmeta file was compiled from; null for std's own. */
export function crateOfRmeta(bytes) {
  const m = /[\\/]cargo[\\/]registry[\\/][^\\/\0]+[\\/]([A-Za-z0-9_-]+?)-(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]+)?)[\\/]/.exec(Buffer.from(bytes).toString('latin1'))
  return m && { name: m[1], version: m[2] }
}

const byVersion = (a, b) => a.localeCompare(b, 'en', { numeric: true })

/**
 * The notices of one crate from the parsed notice files, the first file that has the version wins.
 * Some versions are in none of them; then the nearest older one speaks for it, or the oldest.
 */
export function noticeFor(crate, sources) {
  const key = `${crate.name} ${crate.version}`
  for (const crates of sources) if (crates.has(key)) return crates.get(key)
  const others = sources.flatMap(crates => [...crates.values()]).filter(c => c.name === crate.name && c.files.length).sort((a, b) => byVersion(a.version, b.version))
  return others.findLast(c => byVersion(c.version, crate.version) < 0) ?? others[0] ?? null
}

/** Reads the toolchain that `rustc` is in `rustDir`; it must be the one that releases use. */
export function readToolchain(rustDir, target, version) {
  const rustc = args => execFileSync('rustc', args, { cwd: rustDir, encoding: 'utf8' }).trim()
  const got = rustc(['--version']).split(' ')[1]
  if (got !== version) throw new Error(`the notices are for Rust ${version}, rustc is ${got}; releases and RUST_VERSION in notices.mjs must use the same`)
  const root = rustc(['--print', 'sysroot'])
  const libs = join(root, 'lib', 'rustlib', target, 'lib')
  const doc = join(root, 'share', 'doc', 'rust')
  for (const p of [libs, join(doc, 'COPYRIGHT-library.html'), join(doc, 'COPYRIGHT.html')]) if (!existsSync(p)) throw new Error(`the Rust toolchain has no ${p}`)
  const library = readFileSync(join(doc, 'COPYRIGHT-library.html'), 'utf8')
  const linked = readdirSync(libs).filter(f => f.endsWith('.rmeta')).map(f => crateOfRmeta(readFileSync(join(libs, f)))).filter(Boolean)
  return {
    linked,
    inTree: parseInTree(library),
    // The compiler's own list has the crates that the library's list leaves out.
    sources: [parseCrates(library), parseCrates(readFileSync(join(doc, 'COPYRIGHT.html'), 'utf8'))],
    licence: id => readFileSync(join(doc, 'licenses', `${id}.txt`), 'utf8'),
  }
}

/** What the notices say about std: its crates with their texts, its own parts and their texts. */
export function stdNotices(toolchain) {
  const crates = toolchain.linked.filter(c => !TEST_ONLY.has(c.name)).sort((a, b) => a.name.localeCompare(b.name)).map(c => {
    const notice = noticeFor(c, toolchain.sources)
    if (!notice?.files.length) throw new Error(`the Rust toolchain has no licence text for ${c.name} ${c.version}`)
    return { ...c, notice, exact: notice.version === c.version }
  })
  // Without its backtrace crates std would be a different library: the search went wrong.
  for (const name of ['hashbrown', 'gimli', 'addr2line']) if (!crates.some(c => c.name === name)) throw new Error(`${name} was not found in the compiled standard library`)
  const inTree = toolchain.inTree.filter(e => !NOT_WINDOWS.test(e.path))
  const ids = new Set(inTree.flatMap(e => e.license.match(/[A-Za-z0-9.+-]+/g) ?? []).filter(t => !['OR', 'AND', 'WITH'].includes(t)))
  const texts = [...ids].sort().map(id => ({ name: `${id}.txt`, text: toolchain.licence(id) }))
  return { crates, inTree, texts }
}
