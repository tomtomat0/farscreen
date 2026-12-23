// Tests of the Linux packages (scripts/release-linux.mjs). Run: node --test rust/installer/tests
// Nothing is installed on the machine: files go to the temp folder, install.sh gets a home there.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { compareVersions, elfProblems, newestWanted, readElf } from '../elf.mjs'
import { ALLOWED, ALLOWED_LINUX, BEGIN, END, LINUX_BEGIN, LINUX_END, licenceAllowed, printedTexts, spliceLinuxNotices, spliceNotices } from '../notices.mjs'
import {
  DEB_LIBRARIES, DEB_RECOMMENDS, DEB_RUNTIME, checkLatest, compareTrees, debControl, debDepends, latestYml, listFiles, metainfo, packageVersion, releaseFiles, rpmSpec, stageShared,
} from '../../../scripts/release-linux.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', '..')
const parts = join(root, 'rust', 'installer', 'linux')
const linux = process.platform === 'linux'
const has = tool => linux && spawnSync('sh', ['-c', `command -v ${tool}`]).status === 0
const without = (...tools) => {
  if (!linux) return 'needs Linux'
  const missing = tools.filter(t => !has(t))
  return missing.length ? `${missing.join(', ')} not installed` : false
}
const temp = t => {
  const dir = mkdtempSync(join(tmpdir(), 'fsl-test-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  return dir
}

/** A minimal ELF file for x86_64 with the given libraries and the symbol versions wanted from them. */
function fakeElf({ needed = [], versions = {}, runpath = null, symbols = false, machine = 62, interpreter = '/lib64/ld-linux-x86-64.so.2' } = {}) {
  const base = 0x400000
  const buf = Buffer.alloc(0x2000)
  buf.writeUInt32BE(0x7f454c46, 0)
  buf[4] = 2
  buf[5] = 1
  buf.writeUInt16LE(machine, 18)
  buf.writeBigUInt64LE(64n, 32) // program headers
  buf.writeBigUInt64LE(0x1000n, 40) // section headers
  buf.writeUInt16LE(56, 54)
  buf.writeUInt16LE(3, 56)
  buf.writeUInt16LE(64, 58)
  buf.writeUInt16LE(1, 60)
  buf.writeUInt32LE(symbols ? 2 : 1, 0x1004)

  const strtab = 0x400
  let next = strtab + 1
  const put = s => {
    const at = next
    next += buf.write(`${s}\0`, at)
    return at - strtab
  }
  const dynamic = 0x200
  let d = dynamic
  const entry = (tag, value) => {
    buf.writeBigUInt64LE(BigInt(tag), d)
    buf.writeBigUInt64LE(BigInt(value), d + 8)
    d += 16
  }
  entry(5, base + strtab)
  for (const lib of needed) entry(1, put(lib))
  if (runpath) entry(29, put(runpath))
  const libs = Object.entries(versions)
  if (libs.length) {
    let at = 0xc00
    entry(0x6ffffffe, base + at)
    entry(0x6fffffff, libs.length)
    libs.forEach(([lib, names], i) => {
      buf.writeUInt16LE(names.length, at + 2)
      buf.writeUInt32LE(put(lib), at + 4)
      buf.writeUInt32LE(16, at + 8)
      names.forEach((n, k) => {
        buf.writeUInt32LE(put(n), at + 16 + k * 16 + 8)
        buf.writeUInt32LE(k + 1 < names.length ? 16 : 0, at + 16 + k * 16 + 12)
      })
      const size = 16 + names.length * 16
      buf.writeUInt32LE(i + 1 < libs.length ? size : 0, at + 12)
      at += size
    })
  }
  entry(0, 0)
  const interp = 0x1800
  buf.write(`${interpreter ?? ''}\0`, interp)
  const segment = (i, type, offset, size) => {
    const at = 64 + i * 56
    buf.writeUInt32LE(type, at)
    buf.writeBigUInt64LE(BigInt(offset), at + 8)
    buf.writeBigUInt64LE(BigInt(base + offset), at + 16)
    buf.writeBigUInt64LE(BigInt(size), at + 32)
  }
  segment(0, 1, 0, buf.length)
  segment(1, 2, dynamic, d - dynamic)
  segment(2, interpreter ? 3 : 4, interp, 0x40)
  return buf
}

test('the needs of a program are read from its ELF file', () => {
  const elf = readElf(fakeElf({ needed: ['libgtk-3.so.0', 'libc.so.6'], versions: { 'libc.so.6': ['GLIBC_2.2.5', 'GLIBC_2.34'], 'libstdc++.so.6': ['GLIBCXX_3.4.9', 'GLIBCXX_3.4.30'] } }))
  assert.deepEqual(elf.needed, ['libgtk-3.so.0', 'libc.so.6'])
  assert.deepEqual(elf.versions['libc.so.6'], ['GLIBC_2.2.5', 'GLIBC_2.34'])
  assert.equal(newestWanted(elf, 'GLIBC'), '2.34')
  assert.equal(newestWanted(elf, 'GLIBCXX'), '3.4.30')
  assert.equal(newestWanted(elf, 'GCC'), null)
  assert.deepEqual(elfProblems(elf), [])
  assert.throws(() => readElf(Buffer.from('MZ'.padEnd(100))), /not an ELF file/)
  assert.ok(compareVersions('2.4', '2.35') < 0)
})

test('a program that older systems cannot run, or that was not finished, is refused', () => {
  const problems = options => elfProblems(readElf(fakeElf(options))).join('; ')
  assert.match(problems({ versions: { 'libc.so.6': ['GLIBC_2.38', 'GLIBC_2.4'] } }), /needs GLIBC_2\.38 \(libc\.so\.6\); Ubuntu 22\.04 has 2\.35/)
  assert.match(problems({ versions: { 'libstdc++.so.6': ['GLIBCXX_3.4.32'] } }), /GLIBCXX_3\.4\.32/)
  assert.match(problems({ versions: { 'libc.so.6': ['GLIBC_PRIVATE'] } }), /private symbols/)
  assert.match(problems({ symbols: true }), /not stripped/)
  assert.match(problems({ runpath: '/home/runner/lib' }), /\/home\/runner\/lib/)
  assert.match(problems({ machine: 183 }), /x86_64/)
  assert.match(problems({ interpreter: '/lib/ld-musl-x86_64.so.1' }), /ld-musl/)
})

test('a pre-release is older than its release for dpkg and rpm', () => {
  assert.equal(packageVersion('0.2.0'), '0.2.0')
  assert.equal(packageVersion('0.2.0-alpha.1'), '0.2.0~alpha.1')
  assert.equal(packageVersion('0.2.0-beta.1-x'), '0.2.0~beta.1.x')
  assert.throws(() => packageVersion('0.2'))
})

const order = ['0.1.0-rust.3', '0.2.0-alpha.1', '0.2.0-alpha.2', '0.2.0-alpha.10', '0.2.0-beta.1', '0.2.0', '0.2.1-alpha.1', '0.10.0']
test('dpkg sorts our versions as semver does', { skip: without('dpkg') }, () => {
  for (let i = 1; i < order.length; i++) {
    assert.equal(spawnSync('dpkg', ['--compare-versions', packageVersion(order[i - 1]), 'lt', packageVersion(order[i])]).status, 0, `${order[i - 1]} < ${order[i]}`)
  }
})
test('rpm sorts our versions as semver does', { skip: without('rpm') }, () => {
  for (let i = 1; i < order.length; i++) {
    const said = execFileSync('rpm', ['--eval', `%{lua:print(rpm.vercmp('${packageVersion(order[i - 1])}','${packageVersion(order[i])}'))}`], { encoding: 'utf8' })
    assert.equal(said.trim(), '-1', `${order[i - 1]} < ${order[i]}`)
  }
})

test('the files of a release have the names that install.sh and the update check look for', () => {
  assert.deepEqual(releaseFiles('0.2.0-alpha.1'), {
    deb: 'farscreen_0.2.0-alpha.1_amd64.deb',
    rpm: 'farscreen-0.2.0-alpha.1-1.x86_64.rpm',
    tar: 'farscreen-0.2.0-alpha.1-linux-x86_64.tar.gz',
    yml: 'latest-linux.yml',
  })
  const script = readFileSync(join(root, 'install.sh'), 'utf8')
  for (const name of Object.values(releaseFiles('@V@'))) assert.ok(script.includes(name.replace('_@V@_', '_${found}_').replace('@V@', '$found')), name)
})

test('the .deb depends on the libraries of the program under their old and new names', () => {
  const depends = debDepends(['libgtk-3.so.0', 'libgdk-3.so.0', 'libc.so.6', 'libm.so.6', 'libgstreamer-1.0.so.0'], '2.35').split(', ')
  assert.ok(depends.includes('libgtk-3-0t64 | libgtk-3-0'))
  assert.ok(depends.includes('libc6 (>= 2.35)'))
  assert.equal(new Set(depends).size, depends.length)
  // The pages need WebKitGTK also when the program opens the library itself.
  assert.ok(depends.includes('libwebkit2gtk-4.1-0 (>= 2.44)'))
  for (const p of DEB_RUNTIME) assert.ok(depends.includes(p), p)
  assert.throws(() => debDepends(['libnew.so.9'], '2.35'), /libnew\.so\.9/)

  const control = debControl({ version: '0.2.0-alpha.1', depends: depends.join(', '), installedKb: 5 })
  assert.match(control, /^Version: 0\.2\.0~alpha\.1$/m)
  assert.match(control, /^Architecture: amd64$/m)
  // apt installs recommendations: GNOME's shell must not come to a KDE computer that way.
  assert.ok(!DEB_RECOMMENDS.some(p => /gnome/.test(p)))
  assert.match(control, /^Suggests: .*gnome-shell-extension-appindicator/m)
  for (const line of control.trimEnd().split('\n')) assert.match(line, /^(?:[A-Z][A-Za-z-]+: \S| \S)/)
})

test('packages of RPM Fusion are not required', () => {
  const spec = rpmSpec({ version: '0.2.0-alpha.1', files: ['usr/bin/farscreen', 'usr/share/doc/farscreen/LICENSE'], tree: '/t' })
  const requires = spec.split('\n').filter(l => l.startsWith('Requires:')).join('\n')
  assert.doesNotMatch(requires, /ugly|libav|ffmpeg|x264/)
  assert.match(spec, /^Recommends: .*openh264/m)
  assert.match(spec, /^Version: 0\.2\.0~alpha\.1$/m)
  assert.match(spec, /^%license "\/usr\/share\/doc\/farscreen\/LICENSE"$/m)
})

test('the AppStream file names the release', () => {
  const template = readFileSync(join(parts, 'app.farscreen.metainfo.xml'), 'utf8')
  const pre = metainfo(template, '0.2.0-alpha.1', new Date('2026-12-22T10:00:00Z'))
  assert.match(pre, /<release version="0\.2\.0~alpha\.1" date="2026-12-22" type="development">/)
  assert.match(pre, /releases\/tag\/v0\.2\.0-alpha\.1</)
  assert.doesNotMatch(pre, /@|<!--/)
  assert.match(metainfo(template, '0.2.0', new Date('2026-12-22T10:00:00Z')), /<release version="0\.2\.0" date="2026-12-22">/)
})

test('all packages have the menu entry, the icon and the licences', t => {
  const dir = temp(t)
  stageShared(dir, { version: '0.2.0', date: new Date(0) })
  const files = listFiles(dir).map(f => f.replaceAll('\\', '/'))
  for (const f of ['share/applications/app.farscreen.desktop', 'share/metainfo/app.farscreen.metainfo.xml', 'share/icons/hicolor/48x48/apps/app.farscreen.png', 'share/doc/farscreen/LICENSE', 'share/doc/farscreen/THIRD_PARTY_NOTICES.md']) {
    assert.ok(files.includes(f), f)
  }
  const entry = readFileSync(join(dir, 'share/applications/app.farscreen.desktop'), 'utf8')
  assert.match(entry, /^Icon=app\.farscreen$/m)
  assert.match(entry, /^Exec=farscreen/m)
  const png = readFileSync(join(dir, 'share/icons/hicolor/48x48/apps/app.farscreen.png'))
  assert.deepEqual([png.readUInt32BE(16), png.readUInt32BE(20)], [48, 48])

  assert.deepEqual(compareTrees(dir, dir), [])
  const other = temp(t)
  stageShared(other, { version: '0.2.0', date: new Date(0) })
  writeFileSync(join(other, 'share/doc/farscreen/LICENSE'), 'other')
  writeFileSync(join(other, 'extra'), '')
  rmSync(join(other, 'share/doc/farscreen/copyright'))
  assert.equal(compareTrees(dir, other).length, 3)
})

test('latest-linux.yml has the form of latest.yml and is compared with the files', t => {
  const dir = temp(t)
  const names = releaseFiles('1.2.3')
  const hash = 'z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg==' // of nothing
  const files = [names.deb, names.rpm, names.tar].map(name => ({ name, size: 0, sha512: hash }))
  for (const f of files) writeFileSync(join(dir, f.name), '')
  const yml = latestYml({ version: '1.2.3', files, releaseDate: '2026-12-22T10:00:00.000Z' })
  assert.deepEqual(yml.split('\n').slice(0, 5), ['version: 1.2.3', 'files:', '  - url: farscreen_1.2.3_amd64.deb', `    sha512: ${hash}`, '    size: 0'])
  assert.deepEqual(checkLatest(yml, dir, '1.2.3'), [])
  assert.ok(checkLatest(yml, dir, '1.2.4').length)
  writeFileSync(join(dir, names.rpm), 'x')
  assert.match(checkLatest(yml, dir, '1.2.3').join(), /rpm has another hash/)
  rmSync(join(dir, names.rpm))
  assert.match(checkLatest(yml, dir, '1.2.3').join(), /rpm is not there/)
})

test('the notices of the two systems do not disturb each other', () => {
  const file = `# Notices\n\n${BEGIN}\nold\n${END}\n\n## Not included\n`
  const first = spliceLinuxNotices(file, `${LINUX_BEGIN}\nlinux\n${LINUX_END}`)
  assert.equal(first, `# Notices\n\n${BEGIN}\nold\n${END}\n\n${LINUX_BEGIN}\nlinux\n${LINUX_END}\n\n## Not included\n`)
  assert.equal(spliceLinuxNotices(first, `${LINUX_BEGIN}\nnew\n${LINUX_END}`), first.replace('linux\n', 'new\n'))
  assert.equal(spliceNotices(first, `${BEGIN}\nwin\n${END}`), first.replace('old\n', 'win\n'))
  assert.throws(() => spliceLinuxNotices('nothing', ''), /no section/)
  // The Windows version does not get a licence that only Linux needs.
  assert.equal(licenceAllowed('(MIT OR Apache-2.0) AND IJG', ALLOWED), false)
  assert.equal(licenceAllowed('(MIT OR Apache-2.0) AND IJG', ALLOWED_LINUX), true)
  assert.equal(licenceAllowed('GPL-2.0-only', ALLOWED_LINUX), false)
})

test('licence texts that are printed already are found again', () => {
  const printed = printedTexts('### Licence texts\n\n#### MIT: one 1.0.0 (LICENSE), two 2.0.0 (LICENSE)\n\n```text\nPermission\n```\n\n#### ISC: three 3.0.0 (COPYING)\n\n````text\n```\n````\n')
  assert.deepEqual([...printed.values()], ['one 1.0.0', 'three 3.0.0'])
})

// ---- on Linux only --------------------------------------------------------------------------

/** Runs a script of the .tar.gz as an ordinary user with this home; `id` is a stand-in, for tests that run as root. */
function asUser(t, script, home, uid = 1000) {
  const bin = temp(t)
  writeFileSync(join(bin, 'id'), `#!/bin/sh\necho ${uid}\n`)
  chmodSync(join(bin, 'id'), 0o755)
  const env = { PATH: `${bin}${delimiter}${process.env.PATH}`, HOME: home, GST_REGISTRY: join(bin, 'registry'), XDG_CACHE_HOME: join(bin, 'cache') } // caches of GStreamer and fontconfig
  return spawnSync('sh', [script], { encoding: 'utf8', env })
}

function unpacked(t) {
  const dir = temp(t)
  stageShared(dir, { version: '0.2.0', date: new Date(0) })
  mkdirSync(join(dir, 'bin'))
  writeFileSync(join(dir, 'bin', 'farscreen'), '#!/bin/sh\n')
  for (const s of ['install.sh', 'uninstall.sh']) writeFileSync(join(dir, s), readFileSync(join(parts, s)))
  return dir
}

test('install.sh of the .tar.gz installs into the home folder, uninstall.sh leaves only the settings', { skip: !linux && 'needs Linux' }, t => {
  const dir = unpacked(t)
  const home = join(temp(t), 'my "home" $a')
  mkdirSync(join(home, '.config', 'Farscreen'), { recursive: true })
  writeFileSync(join(home, '.config', 'Farscreen', 'settings.json'), '{}')
  for (const round of ['first', 'again']) {
    const r = asUser(t, join(dir, 'install.sh'), home)
    assert.equal(r.status, 0, `${round}: ${r.stderr}`)
  }
  const program = join(home, '.local/bin/farscreen')
  assert.equal(statSync(program).mode & 0o777, 0o755)
  const entry = readFileSync(join(home, '.local/share/applications/app.farscreen.desktop'), 'utf8')
  assert.ok(entry.includes(`Exec="${home.replaceAll('"', '\\\\"').replaceAll('$', '\\\\$')}/.local/bin/farscreen" --show-panel\n`), entry)
  assert.ok(entry.includes(`TryExec=${program}\n`), entry)
  assert.ok(!listFiles(home).some(f => /\.new$|\.cache$/.test(f)))

  mkdirSync(join(home, '.config/autostart'))
  const start = join(home, '.config/autostart/app.farscreen.desktop')
  writeFileSync(start, 'Exec=/usr/bin/farscreen --hidden\n')
  const keep = asUser(t, join(home, '.local/share/farscreen/uninstall.sh'), home)
  assert.equal(keep.status, 0, keep.stderr)
  assert.deepEqual(listFiles(home), ['.config/Farscreen/settings.json', '.config/autostart/app.farscreen.desktop'], 'the entry of a package stays')

  asUser(t, join(dir, 'install.sh'), home)
  writeFileSync(start, `Exec=${program} --hidden\n`)
  asUser(t, join(home, '.local/share/farscreen/uninstall.sh'), home)
  assert.deepEqual(listFiles(home), ['.config/Farscreen/settings.json'])
})

test('install.sh of the .tar.gz names a missing WebKitGTK, and plugins that it cannot check', { skip: !linux && 'needs Linux' }, t => {
  const bin = temp(t)
  // No gst-inspect-1.0 here, as on Ubuntu without gstreamer1.0-tools.
  for (const tool of ['sh', 'dirname', 'uname', 'mkdir', 'cp', 'chmod', 'mv', 'find', 'sed', 'sort', 'grep']) {
    symlinkSync(execFileSync('sh', ['-c', `command -v ${tool}`], { encoding: 'utf8' }).trim(), join(bin, tool))
  }
  const fake = (name, body) => writeFileSync(join(bin, name), `#!/bin/sh\n${body}\n`, { mode: 0o755 })
  fake('id', 'echo 1000')
  fake('ldd', 'exit 0')
  // Its own PATH ends with the system's folders, so these two come first.
  const run = library => {
    fake('ldconfig', `echo '1 libs found'; echo '\tlibgtk-3.so.0 (libc6,x86-64) => /x'; echo '\t${library} (libc6,x86-64) => /x'`)
    return spawnSync('sh', [join(unpacked(t), 'install.sh')], { encoding: 'utf8', env: { PATH: bin, HOME: temp(t) } })
  }
  const without = run('libwebkit2gtk-4.0.so.37')
  assert.equal(without.status, 0, without.stderr)
  assert.match(without.stdout, /WebKitGTK 4\.1 .* is missing/)
  assert.match(without.stdout, /could not be checked[^]*sudo apt install/)
  assert.doesNotMatch(run('libwebkit2gtk-4.1.so.0').stdout, /WebKitGTK/)
})

test('install.sh of the .tar.gz does nothing as root', { skip: !linux && 'needs Linux' }, t => {
  const home = temp(t)
  const r = asUser(t, join(unpacked(t), 'install.sh'), home, 0)
  assert.equal(r.status, 1)
  assert.match(r.stderr, /not as root/)
  assert.deepEqual(readdirSync(home), [])
})

/** A small program that is linked like ours; `version` is in it as text. */
function standIn(dir, { strip = true } = {}) {
  const version = /^version\s*=\s*"([^"]+)"/m.exec(readFileSync(join(root, 'rust', 'Cargo.toml'), 'utf8').split('[workspace.package]')[1])[1]
  writeFileSync(join(dir, 'a.c'), `#include <stdio.h>\nint main(void) { puts("${version}"); return 0; }\n`)
  const bin = join(dir, strip ? 'Farscreen' : 'unstripped')
  execFileSync('cc', [...(strip ? ['-s'] : []), '-o', bin, join(dir, 'a.c')])
  return { bin, version }
}
const builder = join(root, 'scripts', 'release-linux.mjs')

test('the packages of a stand-in program can be opened again and hold what they should', { skip: without('cc', 'dpkg-deb', 'rpmbuild', 'rpm', 'tar') }, t => {
  const dir = temp(t)
  const { bin, version } = standIn(dir)
  const out = join(dir, 'out')
  const r = spawnSync(process.execPath, [builder, 'build', '--dry-run', '--bin', bin, '--out', out], { encoding: 'utf8' })
  assert.equal(r.status, 0, r.stderr)
  const names = releaseFiles(version)
  assert.deepEqual(readdirSync(out).sort(), Object.values(names).sort())
  assert.deepEqual(checkLatest(readFileSync(join(out, names.yml), 'utf8'), out, version), [])

  const inDeb = execFileSync('dpkg-deb', ['--contents', join(out, names.deb)], { encoding: 'utf8' })
  const inRpm = execFileSync('rpm', ['-qpl', join(out, names.rpm)], { encoding: 'utf8' })
  const inTar = execFileSync('tar', ['-tzf', join(out, names.tar)], { encoding: 'utf8' })
  for (const f of ['bin/farscreen', 'share/applications/app.farscreen.desktop', 'share/doc/farscreen/THIRD_PARTY_NOTICES.md']) {
    assert.ok(inDeb.includes(`./usr/${f}\n`), f)
    assert.ok(inRpm.includes(`/usr/${f}\n`), f)
    assert.ok(inTar.includes(`/${f}\n`), f)
  }
  assert.ok(inTar.split('\n').filter(Boolean).every(l => l.startsWith(`farscreen-${version}-linux-x86_64/`)))
  assert.ok(existsSync(join(out, names.yml)))
})

test('a program with symbols left in it makes no packages', { skip: without('cc') }, t => {
  const dir = temp(t)
  const r = spawnSync(process.execPath, [builder, 'build', '--dry-run', '--bin', standIn(dir, { strip: false }).bin, '--out', join(dir, 'out')], { encoding: 'utf8' })
  assert.equal(r.status, 1)
  assert.match(r.stderr, /not stripped/)
  assert.equal(existsSync(join(dir, 'out')), false)
})

test('every library in the table belongs to the package named for it', { skip: without('dpkg') }, () => {
  // Only what is installed here can be asked; CI has the build packages.
  for (const [lib, packages] of Object.entries(DEB_LIBRARIES)) {
    const r = spawnSync('dpkg', ['-S', `x86_64-linux-gnu/${lib}`], { encoding: 'utf8' })
    if (r.status !== 0) continue
    const owners = r.stdout.trim().split('\n').filter(l => l.endsWith(`/${lib}`)).map(l => l.split(':')[0])
    const allowed = packages.split('|').map(p => p.trim().split(' ')[0])
    assert.ok(owners.some(o => allowed.includes(o)), `${lib} is in ${owners.join(', ')}, the table says ${packages}`)
  }
})
