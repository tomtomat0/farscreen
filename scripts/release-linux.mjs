// Packages of the Linux version (rust/LINUX.md): a .deb, an .rpm and a .tar.gz from the release
// binary, and latest-linux.yml, which names them for the update check.
//
//   node scripts/release-linux.mjs notices [--check]
//       Writes (or with --check only compares) the Linux part of THIRD_PARTY_NOTICES.md. The
//       Windows part comes first: release-rust.mjs notices.
//   node scripts/release-linux.mjs build --bin <rust/target/release/Farscreen> [--out <dir>] [--dry-run]
//       Checks the program (x86_64, stripped, no glibc newer than 2.35, every library found and
//       known), builds the packages, opens them again and compares what is in them. --dry-run turns
//       the checks that need the finished program (version, package.json, notices) into warnings.
//   node scripts/release-linux.mjs check --dir <dir>
//       Compares the packages in a folder with the latest-linux.yml beside them.
//   node scripts/release-linux.mjs files
//       Prints the names of the files that a release of this version has, one per line.
//
// Needs dpkg-deb, rpmbuild and tar. Uses desktop-file-validate and appstreamcli when they are there.
// Never installs anything and needs no root.
import { spawnSync } from 'node:child_process'
import {
  chmodSync, copyFileSync, existsSync, lstatSync, lutimesSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, readlinkSync, rmSync, statSync, writeFileSync,
} from 'node:fs'
import { createHash } from 'node:crypto'
import { tmpdir } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { gzipSync } from 'node:zlib'
import { elfProblems, newestWanted, readElf } from '../rust/installer/elf.mjs'
import { renderLinuxNotices, spliceLinuxNotices } from '../rust/installer/notices.mjs'
import { drawMark, encodePng } from './icons.mjs'
import { cargoVersion, channelOf } from './release-rust.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const rustDir = join(root, 'rust')
const parts = join(rustDir, 'installer', 'linux')
const noticesPath = join(root, 'THIRD_PARTY_NOTICES.md')

const HOMEPAGE = 'https://github.com/tomtomat0/farscreen'
const MAINTAINER = 'tomtomat0 <tomtomat0@users.noreply.github.com>'
const SUMMARY = 'Send your screen, sound and files to devices in your network'
const DESCRIPTION = [
  'Farscreen shows a screen or a window on the TVs and browsers in your',
  'network, plays the sound of the computer on speakers, and sends video,',
  'music and pictures to them: AirPlay, Google Cast and DLNA devices, and',
  'anything with a web browser.',
]
const ICON_SIZES = [16, 22, 24, 32, 48, 64, 128, 256, 512]

/**
 * Debian packages of the libraries that the program may link, by the name in the ELF file. Where
 * Debian 13 and Ubuntu 24.04 renamed one for 64-bit time, both names stand. Versions are those of
 * Ubuntu 22.04, our oldest system, except WebKitGTK: the pages use light-dark() of 2.44, which
 * Ubuntu 22.04 and Debian 12 deliver as a security update.
 */
export const DEB_LIBRARIES = {
  'ld-linux-x86-64.so.2': 'libc6',
  'libatk-1.0.so.0': 'libatk1.0-0t64 | libatk1.0-0',
  'libc.so.6': 'libc6',
  'libcairo-gobject.so.2': 'libcairo-gobject2',
  'libcairo.so.2': 'libcairo2',
  'libdl.so.2': 'libc6',
  'libgcc_s.so.1': 'libgcc-s1',
  'libgdk-3.so.0': 'libgtk-3-0t64 | libgtk-3-0',
  'libgdk_pixbuf-2.0.so.0': 'libgdk-pixbuf-2.0-0',
  'libgio-2.0.so.0': 'libglib2.0-0t64 (>= 2.72) | libglib2.0-0 (>= 2.72)',
  'libglib-2.0.so.0': 'libglib2.0-0t64 (>= 2.72) | libglib2.0-0 (>= 2.72)',
  'libgmodule-2.0.so.0': 'libglib2.0-0t64 (>= 2.72) | libglib2.0-0 (>= 2.72)',
  'libgobject-2.0.so.0': 'libglib2.0-0t64 (>= 2.72) | libglib2.0-0 (>= 2.72)',
  'libgstapp-1.0.so.0': 'libgstreamer-plugins-base1.0-0 (>= 1.20)',
  'libgstaudio-1.0.so.0': 'libgstreamer-plugins-base1.0-0 (>= 1.20)',
  'libgstbase-1.0.so.0': 'libgstreamer1.0-0 (>= 1.20)',
  'libgstpbutils-1.0.so.0': 'libgstreamer-plugins-base1.0-0 (>= 1.20)',
  'libgstreamer-1.0.so.0': 'libgstreamer1.0-0 (>= 1.20)',
  'libgstvideo-1.0.so.0': 'libgstreamer-plugins-base1.0-0 (>= 1.20)',
  'libgtk-3.so.0': 'libgtk-3-0t64 | libgtk-3-0',
  'libharfbuzz.so.0': 'libharfbuzz0b',
  'libjavascriptcoregtk-4.1.so.0': 'libjavascriptcoregtk-4.1-0',
  'libm.so.6': 'libc6',
  'libpango-1.0.so.0': 'libpango-1.0-0',
  'libpangocairo-1.0.so.0': 'libpangocairo-1.0-0',
  'libpthread.so.0': 'libc6',
  'libpulse.so.0': 'libpulse0',
  'librt.so.1': 'libc6',
  'libsoup-3.0.so.0': 'libsoup-3.0-0',
  'libstdc++.so.6': 'libstdc++6',
  'libwebkit2gtk-4.1.so.0': 'libwebkit2gtk-4.1-0 (>= 2.44)',
  'libX11-xcb.so.1': 'libx11-xcb1',
  'libX11.so.6': 'libx11-6',
  'libxcb.so.1': 'libxcb1',
  'libz.so.1': 'zlib1g',
}

/** Needed even if the program opens them itself, when the first window opens, instead of naming them. */
export const ALWAYS = ['libgtk-3.so.0', 'libwebkit2gtk-4.1.so.0']

/** What the program looks up at run time: GStreamer elements and ffmpeg. */
export const DEB_RUNTIME = [
  'gstreamer1.0-plugins-base', 'gstreamer1.0-plugins-good', 'gstreamer1.0-plugins-bad', 'gstreamer1.0-plugins-ugly', 'gstreamer1.0-libav',
  'gstreamer1.0-pipewire', 'ffmpeg',
]
// The extension shows the tray icon in GNOME. Only a suggestion: apt installs recommendations, and
// this one would bring GNOME's shell to a KDE or Xfce computer.
export const DEB_RECOMMENDS = ['xdg-desktop-portal', 'xdg-utils']
// Ubuntu 26.04 has it in a package with others.
export const DEB_SUGGESTS = ['gnome-shell-extension-appindicator | gnome-shell-ubuntu-extensions', 'gstreamer1.0-vaapi']

// Fedora's names, and those of openSUSE where they differ. x264 (in plugins-ugly) and the full
// ffmpeg are in RPM Fusion or Packman, which not everybody has, so they are weak: openh264 from
// Cisco's repository encodes without them. rpmbuild adds the libraries that the ELF file names.
export const RPM_REQUIRES = [
  'libgtk-3.so.0()(64bit)', '(webkit2gtk4.1 >= 2.44 or libwebkit2gtk-4_1-0 >= 2.44)',
  '(gstreamer1-plugins-base >= 1.20 or gstreamer-plugins-base >= 1.20)', '(gstreamer1-plugins-good or gstreamer-plugins-good)',
  '(gstreamer1-plugins-bad-free or gstreamer-plugins-bad)', '(pipewire-gstreamer or gstreamer-plugin-pipewire)',
]
export const RPM_RECOMMENDS = [
  '(gstreamer1-plugin-openh264 or gstreamer-plugin-openh264)', '(gstreamer1-plugins-ugly or gstreamer-plugins-ugly)',
  '(gstreamer1-plugin-libav or gstreamer-plugins-libav)', '/usr/bin/ffmpeg', 'xdg-desktop-portal', 'xdg-utils',
  '(gnome-shell-extension-appindicator if gnome-shell)',
]
// For the message of install.sh in the .tar.gz.
const FEDORA_NAMES = 'gtk3 webkit2gtk4.1 pulseaudio-libs gstreamer1-plugins-base gstreamer1-plugins-good gstreamer1-plugins-bad-free pipewire-gstreamer gstreamer1-plugin-openh264 ffmpeg-free'

const log = (...a) => console.log('[release-linux]', ...a)
const warnings = []
const warn = msg => {
  warnings.push(msg)
  console.warn(`[release-linux] warning: ${msg}`)
}
class Failure extends Error {}
const fail = msg => {
  throw new Failure(msg)
}

/**
 * The version as dpkg and rpm order it: `~` sorts before the end, so 0.2.0~alpha.1 is older than
 * 0.2.0. rpm allows no `-` in a version; a second one becomes a dot in both.
 */
export function packageVersion(version) {
  channelOf(version) // refuses what is no semver
  const [, base, pre, build] = /^([\d.]+)(?:-([^+]+))?(\+.+)?$/.exec(version)
  return base + (pre ? `~${pre.replace(/-/g, '.')}` : '') + (build ?? '').replace(/-/g, '.')
}

/** The files of a release, in the order of latest-linux.yml. */
export function releaseFiles(version) {
  return {
    deb: `farscreen_${version}_amd64.deb`,
    rpm: `farscreen-${version}-1.x86_64.rpm`,
    tar: `farscreen-${version}-linux-x86_64.tar.gz`,
    yml: 'latest-linux.yml',
  }
}

/** The Depends line for the libraries `needed`; throws for one that DEB_LIBRARIES does not know. */
export function debDepends(needed, glibc) {
  const names = [...new Set([...needed, ...ALWAYS])]
  const unknown = names.filter(n => !DEB_LIBRARIES[n])
  if (unknown.length) fail(`the program links ${unknown.join(', ')}: add its Debian package to DEB_LIBRARIES`)
  const libraries = names.map(n => (DEB_LIBRARIES[n] === 'libc6' ? `libc6 (>= ${glibc})` : DEB_LIBRARIES[n]))
  return [...[...new Set(libraries)].sort(), ...DEB_RUNTIME].join(', ')
}

export function debControl({ version, depends, installedKb }) {
  return [
    'Package: farscreen',
    `Version: ${packageVersion(version)}`,
    'Architecture: amd64',
    `Maintainer: ${MAINTAINER}`,
    `Installed-Size: ${installedKb}`,
    `Depends: ${depends}`,
    `Recommends: ${DEB_RECOMMENDS.join(', ')}`,
    `Suggests: ${DEB_SUGGESTS.join(', ')}`,
    'Section: video',
    'Priority: optional',
    `Homepage: ${HOMEPAGE}`,
    `Description: ${SUMMARY}`,
    ...DESCRIPTION.map(l => ` ${l}`),
    '',
  ].join('\n')
}

/** `files` are the paths below the root, without a leading slash. */
export function rpmSpec({ version, files, tree }) {
  const quoted = f => `"/${f}"`
  return [
    // The files go in as they are: nothing is stripped, compressed or rewritten on the way.
    '%global debug_package %{nil}',
    '%global __os_install_post %{nil}',
    '%global _build_id_links none',
    '%global _binary_payload w9.xzdio',
    '%global _buildhost farscreen',
    '%global use_source_date_epoch_as_buildtime 1',
    '%global clamp_mtime_to_source_date_epoch 1',
    '',
    'Name: farscreen',
    `Version: ${packageVersion(version)}`,
    'Release: 1',
    `Summary: ${SUMMARY}`,
    'License: GPL-3.0-or-later',
    `URL: ${HOMEPAGE}`,
    ...RPM_REQUIRES.map(r => `Requires: ${r}`),
    ...RPM_RECOMMENDS.map(r => `Recommends: ${r}`),
    '',
    '%description',
    ...DESCRIPTION,
    '',
    '%install',
    `cp -a "${tree}/." "%{buildroot}/"`,
    '',
    '%files',
    '%defattr(-,root,root,-)',
    '%dir "/usr/share/doc/farscreen"',
    ...files.map(f => (f.endsWith('/LICENSE') ? `%license ${quoted(f)}` : f.startsWith('usr/share/doc/') ? `%doc ${quoted(f)}` : quoted(f))),
    '',
  ].join('\n')
}

/** The text of latest-linux.yml, in the form electron-builder gives latest.yml. */
export function latestYml({ version, files, releaseDate }) {
  return [
    `version: ${version}`,
    'files:',
    ...files.flatMap(f => [`  - url: ${f.name}`, `    sha512: ${f.sha512}`, `    size: ${f.size}`]),
    `path: ${files[0].name}`,
    `sha512: ${files[0].sha512}`,
    `releaseDate: '${releaseDate}'`,
    '',
  ].join('\n')
}

/** The release entry of the AppStream file. */
export function metainfo(template, version, date) {
  const kind = channelOf(version) === null ? '' : ' type="development"'
  const release = `<release version="${packageVersion(version)}" date="${date.toISOString().slice(0, 10)}"${kind}>
      <url type="details">${HOMEPAGE}/releases/tag/v${version}</url>
    </release>`
  if (!template.includes('@RELEASE@')) fail('app.farscreen.metainfo.xml has no @RELEASE@')
  return template.replace(/\r\n/g, '\n').replace(/^ *<!--[\s\S]*?-->\n/gm, '').replace('@RELEASE@', release)
}

const copyright = () => `Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: Farscreen
Source: ${HOMEPAGE}

Files: *
Copyright: Farscreen contributors
License: GPL-3.0-or-later
 The full text is in LICENSE beside this file, and on Debian systems in
 /usr/share/common-licenses/GPL-3. The parts of others in the program, with
 their copyright and licences, are in THIRD_PARTY_NOTICES.md beside this file.
`

// ---- files ----------------------------------------------------------------------------------

/** Writes a file with the mode it has in every package. */
function put(tree, path, content, mode = 0o644) {
  const full = join(tree, path)
  mkdirSync(dirname(full), { recursive: true })
  writeFileSync(full, content)
  chmodSync(full, mode)
}

/** All files below `dir`, sorted, as paths relative to it. */
export function listFiles(dir) {
  return readdirSync(dir, { recursive: true, withFileTypes: true }).filter(e => !e.isDirectory()).map(e => join(e.parentPath ?? e.path, e.name).slice(dir.length + 1)).sort()
}

/** Gives folders 0755 and everything below `dir` the time of the release, so that a second build is the same. */
function settle(dir, date) {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, e.name)
    if (e.isDirectory()) settle(full, date)
    else lutimesSync(full, date, date)
  }
  chmodSync(dir, 0o755)
  lutimesSync(dir, date, date)
}

/** What all three packages contain, below usr/. */
export function stageShared(usr, { version, date }) {
  put(usr, 'share/applications/app.farscreen.desktop', readFileSync(join(parts, 'app.farscreen.desktop')))
  put(usr, 'share/metainfo/app.farscreen.metainfo.xml', metainfo(readFileSync(join(parts, 'app.farscreen.metainfo.xml'), 'utf8'), version, date))
  for (const size of ICON_SIZES) put(usr, `share/icons/hicolor/${size}x${size}/apps/app.farscreen.png`, encodePng(size, size, drawMark(size, 'app')))
  put(usr, 'share/doc/farscreen/copyright', copyright())
  put(usr, 'share/doc/farscreen/LICENSE', readFileSync(join(root, 'LICENSE')))
  put(usr, 'share/doc/farscreen/THIRD_PARTY_NOTICES.md', readFileSync(noticesPath))
}

const quiet = { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], maxBuffer: 64 << 20 }

function run(cmd, args, options = {}) {
  const r = spawnSync(cmd, args, { ...quiet, ...options })
  if (r.error) fail(r.error.code === 'ENOENT' ? `${cmd} is not installed` : `${cmd}: ${r.error.message}`)
  if (r.status !== 0) fail(`${cmd} ended with ${r.status}: ${`${r.stdout}${r.stderr}`.trim().split('\n').slice(-20).join('\n')}`)
  return r.stdout
}

/** Runs a checker that may be missing; its complaints stop the release. */
function validate(cmd, args) {
  const r = spawnSync(cmd, args, quiet)
  if (r.error?.code === 'ENOENT') return warn(`${cmd} is not installed: ${basename(args.at(-1))} was not checked`)
  const said = `${r.stdout ?? ''}${r.stderr ?? ''}`.trim()
  if (r.status !== 0) fail(`${cmd}: ${said}`)
  log(`${cmd}: ${basename(args.at(-1))} is valid${said ? ` (${said.split('\n').at(-1).trim()})` : ''}`)
}

/** Libraries that the loader does not find for `bin`, here on the build machine. */
export function unresolvedLibraries(bin) {
  const r = spawnSync('ldd', ['-r', bin], quiet)
  if (r.error) fail(`ldd: ${r.error.message}`)
  const lines = `${r.stdout}\n${r.stderr}`.split('\n').map(l => l.trim())
  return lines.filter(l => /not found|undefined symbol|not a dynamic executable/.test(l))
}

/** The checks of the program itself. Returns what its ELF file says. */
export function checkProgram(bin, { version, dryRun }) {
  const bytes = readFileSync(bin)
  const elf = readElf(bytes)
  const problems = elfProblems(elf)
  if (problems.length) fail(`${basename(bin)}: ${problems.join('; ')}`)
  const unresolved = unresolvedLibraries(bin)
  if (unresolved.length) fail(`${basename(bin)}: ${unresolved.join('; ')}`)
  log(`${basename(bin)}: ${bytes.length} bytes, glibc ${newestWanted(elf, 'GLIBC')}, links ${elf.needed.join(', ')}`)
  if (!bytes.includes(Buffer.from(version))) {
    const msg = `${basename(bin)} does not contain the version ${version}: is it from this source?`
    if (dryRun) warn(msg)
    else fail(msg)
  }
  return elf
}

// ---- packages -------------------------------------------------------------------------------

const sha256 = path => createHash('sha256').update(readFileSync(path)).digest('hex')

/** What differs between two trees: names, contents, modes. */
export function compareTrees(want, got) {
  const a = listFiles(want)
  const b = listFiles(got)
  const problems = [...a.filter(f => !b.includes(f)).map(f => `${f} is missing`), ...b.filter(f => !a.includes(f)).map(f => `${f} is not ours`)]
  for (const f of a.filter(f => b.includes(f))) {
    const [x, y] = [lstatSync(join(want, f)), lstatSync(join(got, f))]
    if ((x.mode & 0o7777) !== (y.mode & 0o7777)) problems.push(`${f} has mode ${(y.mode & 0o7777).toString(8)}`)
    if (x.isSymbolicLink() ? !y.isSymbolicLink() || readlinkSync(join(want, f)) !== readlinkSync(join(got, f)) : sha256(join(want, f)) !== sha256(join(got, f))) problems.push(`${f} differs`)
  }
  return problems
}

function buildDeb({ work, tree, version, elf, date, out }) {
  const deb = join(work, 'deb')
  run('cp', ['-a', tree, deb])
  const changelog = `farscreen (${packageVersion(version)}) unstable; urgency=medium\n\n  * See ${HOMEPAGE}/releases/tag/v${version}\n\n -- ${MAINTAINER}  ${date.toUTCString().replace('GMT', '+0000')}\n`
  put(deb, 'usr/share/doc/farscreen/changelog.gz', gzipSync(changelog, { level: 9 }))
  const files = listFiles(deb)
  // As dpkg-gencontrol counts: every file in whole KiB, and one for each folder.
  const folders = readdirSync(deb, { recursive: true, withFileTypes: true }).filter(e => e.isDirectory()).length + 1
  const installedKb = files.reduce((n, f) => n + Math.ceil(statSync(join(deb, f)).size / 1024), folders)
  const md5 = f => createHash('md5').update(readFileSync(join(deb, f))).digest('hex')
  const sums = files.map(f => `${md5(f)}  ${f}\n`).join('')
  put(deb, 'DEBIAN/control', debControl({ version, depends: debDepends(elf.needed, newestWanted(elf, 'GLIBC')), installedKb }))
  put(deb, 'DEBIAN/md5sums', sums)
  settle(deb, date)
  // xz: the dpkg of Debian 11 and older mirrors' tools do not read the zstd that Ubuntu's writes.
  run('dpkg-deb', ['--root-owner-group', '-Zxz', '--build', deb, out], { env: { ...process.env, SOURCE_DATE_EPOCH: String(date / 1000) } })

  const back = join(work, 'deb-back')
  run('dpkg-deb', ['--raw-extract', out, back])
  const problems = compareTrees(deb, back)
  if (problems.length) fail(`${basename(out)}: ${problems.join('; ')}`)
  const owners = run('dpkg-deb', ['--contents', out]).split('\n').filter(l => l && !/^\S+ root\/root /.test(l))
  if (owners.length) fail(`${basename(out)}: not owned by root: ${owners[0]}`)
  log(`${basename(out)}: version ${run('dpkg-deb', ['--field', out, 'Version']).trim()}, ${files.length} files`)
}

function buildRpm({ work, tree, version, date, out }) {
  const top = join(work, 'rpm')
  mkdirSync(top, { recursive: true })
  const files = listFiles(tree)
  const spec = join(top, 'farscreen.spec')
  writeFileSync(spec, rpmSpec({ version, files, tree }))
  run('rpmbuild', ['-bb', '--target', 'x86_64', '--define', `_topdir ${top}`, '--define', `_tmppath ${join(top, 'tmp')}`, spec], {
    cwd: top, env: { ...process.env, SOURCE_DATE_EPOCH: String(date / 1000), LC_ALL: 'C.UTF-8' },
  })
  const made = listFiles(join(top, 'RPMS'))
  if (made.length !== 1) fail(`rpmbuild made ${made.join(', ') || 'nothing'}`)
  copyFileSync(join(top, 'RPMS', made[0]), out)

  const query = (...a) => run('rpm', ['-qp', '--nosignature', '--nodigest', '--define', `_dbpath ${join(top, 'db')}`, ...a, out]).trim()
  const got = query('--qf', '%{NAME} %{VERSION} %{RELEASE} %{ARCH}')
  const want = `farscreen ${packageVersion(version)} 1 x86_64`
  if (got !== want) fail(`${basename(out)} is ${got}, want ${want}`)
  const digest = new Map(query('--qf', '[%{FILENAMES} %{FILEDIGESTS} %{FILEMODES:octal} %{FILEUSERNAME}\n]').split('\n').map(l => l.split(' ')).map(([n, ...rest]) => [n, rest]))
  const strangers = [...digest.keys()].filter(f => f !== '/usr/share/doc/farscreen' && !files.includes(f.slice(1)))
  if (strangers.length) fail(`${basename(out)} holds ${strangers.join(', ')}, which is not ours`)
  for (const f of files) {
    const [sum, mode, owner] = digest.get(`/${f}`) ?? []
    if (sum !== sha256(join(tree, f))) fail(`${basename(out)}: ${f} is missing or differs`)
    if (mode !== `100${(statSync(join(tree, f)).mode & 0o777).toString(8)}` || owner !== 'root') fail(`${basename(out)}: ${f} has mode ${mode} and owner ${owner}`)
  }
  // Without the ELF dependencies the package would install where its libraries are missing.
  const requires = query('--requires')
  for (const lib of ['libc.so.6(GLIBC_', ...(readElf(readFileSync(join(tree, 'usr/bin/farscreen'))).needed.includes('libgtk-3.so.0') ? ['libgtk-3.so.0()(64bit)'] : [])]) {
    if (!requires.includes(lib)) fail(`${basename(out)}: rpmbuild did not find the libraries of the program (${lib}): is elfdeps of rpm installed?`)
  }
  log(`${basename(out)}: ${got}, ${files.length} files`)
}

function buildTar({ work, tree, version, date, out }) {
  const folder = basename(out).replace(/\.tar\.gz$/, '')
  const dir = join(work, 'tar', folder)
  mkdirSync(dirname(dir), { recursive: true })
  run('cp', ['-a', join(tree, 'usr'), dir])
  const debian = ['libgtk-3-0', 'libwebkit2gtk-4.1-0', 'libpulse0', ...DEB_RUNTIME].join(' ')
  put(dir, 'install.sh', readFileSync(join(parts, 'install.sh'), 'utf8').replace('@DEBIAN@', debian).replace('@FEDORA@', FEDORA_NAMES), 0o755)
  put(dir, 'uninstall.sh', readFileSync(join(parts, 'uninstall.sh')), 0o755)
  settle(dir, date)
  const plain = join(work, 'tar', `${folder}.tar`)
  run('tar', ['--format=ustar', '--sort=name', '--owner=0', '--group=0', '--numeric-owner', `--mtime=@${date / 1000}`, '-C', dirname(dir), '-cf', plain, folder])
  writeFileSync(out, gzipSync(readFileSync(plain), { level: 9 }))

  const back = join(work, 'tar-back')
  mkdirSync(back)
  run('tar', ['-C', back, '-xzpf', out])
  const problems = compareTrees(join(work, 'tar', folder), join(back, folder))
  if (problems.length || readdirSync(back).length !== 1) fail(`${basename(out)}: ${problems.join('; ') || 'more than one folder'}`)
  log(`${basename(out)}: ${listFiles(dir).length} files in ${folder}/`)
}

/** Reads latest-linux.yml back and compares it with the files beside it. */
export function checkLatest(yml, dir, version) {
  const problems = []
  if (/^version: (.*)$/m.exec(yml)?.[1] !== version) problems.push(`version is not ${version}`)
  const entries = [...yml.matchAll(/^ {2}- url: (\S+)\n {4}sha512: (\S+)\n {4}size: (\d+)$/gm)]
  const { yml: _, ...names } = releaseFiles(version)
  if (entries.map(e => e[1]).join() !== Object.values(names).join()) problems.push(`files are ${entries.map(e => e[1]).join(', ')}`)
  for (const [, name, hash, size] of entries) {
    const bytes = existsSync(join(dir, name)) ? readFileSync(join(dir, name)) : null
    if (!bytes) problems.push(`${name} is not there`)
    else if (createHash('sha512').update(bytes).digest('base64') !== hash || bytes.length !== Number(size)) problems.push(`${name} has another hash or size`)
  }
  if (Number.isNaN(Date.parse(/^releaseDate: '(.*)'$/m.exec(yml)?.[1]))) problems.push('releaseDate is missing')
  return problems
}

/** When the release was made: the last commit, so that building it again gives the same packages. */
function releaseDate() {
  const set = Number(process.env.SOURCE_DATE_EPOCH)
  if (Number.isInteger(set) && set > 0) return new Date(set * 1000)
  const r = spawnSync('git', ['log', '-1', '--format=%ct'], { ...quiet, cwd: root })
  const seconds = Number(r.stdout)
  return new Date((r.status === 0 && seconds > 0 ? seconds : Math.floor(Date.now() / 1000)) * 1000)
}

/** Writes the Linux section of the notices, or with check only compares it. Returns true when up to date. */
export function notices({ check }) {
  const current = readFileSync(noticesPath, 'utf8')
  const { text, registry, own, withoutFile } = renderLinuxNotices(rustDir, current)
  const next = spliceLinuxNotices(current, text)
  const same = current.replace(/\r\n/g, '\n') === next
  log(`${registry.length} crates from crates.io, ${own.length} of them only on Linux; ${withoutFile.length} of those without a licence file of their own`)
  if (check) {
    if (!same) console.error('[release-linux] THIRD_PARTY_NOTICES.md is out of date: run node scripts/release-linux.mjs notices')
    return same
  }
  if (!same) writeFileSync(noticesPath, next)
  log(same ? 'THIRD_PARTY_NOTICES.md was up to date' : 'THIRD_PARTY_NOTICES.md written')
  return true
}

const workspaceVersion = () => cargoVersion(readFileSync(join(rustDir, 'Cargo.toml'), 'utf8'))

function build(opts) {
  const dryRun = !!opts['dry-run']
  const must = (ok, msg) => ok || (dryRun ? warn(msg) : fail(msg))
  if (process.platform !== 'linux') fail('the Linux packages are built on Linux')
  if (!opts.bin) fail('--bin <path to the program> is required')
  const bin = resolve(opts.bin)
  if (!existsSync(bin)) fail(`${bin} does not exist`)

  const version = workspaceVersion()
  const channel = channelOf(version)
  log(`version ${version} (channel ${channel ?? 'stable'}), in the packages ${packageVersion(version)}`)
  if (!['alpha', 'beta', 'rust', null].includes(channel)) fail(`channel ${channel} is none of alpha, beta, rust or stable (ARCHITECTURE.md, section 7.1)`)
  const pkg = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')).version
  must(pkg === version, `package.json has ${pkg}, rust/Cargo.toml ${version}`)
  let upToDate = false
  try {
    upToDate = notices({ check: true })
  } catch (e) {
    if (!dryRun) throw e
    warn(`notices: ${e.message.split('\n')[0]}`)
  }
  must(upToDate, 'THIRD_PARTY_NOTICES.md is out of date')
  const elf = checkProgram(bin, { version, dryRun })

  const date = releaseDate()
  const names = releaseFiles(version)
  const outDir = resolve(opts.out ?? join(root, 'out', 'release-linux'))
  const work = mkdtempSync(join(tmpdir(), 'fsl-'))
  try {
    const tree = join(work, 'tree')
    stageShared(join(tree, 'usr'), { version, date })
    put(tree, 'usr/bin/farscreen', readFileSync(bin), 0o755)
    settle(tree, date)
    validate('desktop-file-validate', [join(tree, 'usr/share/applications/app.farscreen.desktop')])
    validate('appstreamcli', ['validate', '--no-net', join(tree, 'usr/share/metainfo/app.farscreen.metainfo.xml')])

    const made = join(work, 'made')
    mkdirSync(made)
    const common = { work, tree, version, elf, date }
    buildDeb({ ...common, out: join(made, names.deb) })
    buildRpm({ ...common, out: join(made, names.rpm) })
    buildTar({ ...common, out: join(made, names.tar) })

    const files = [names.deb, names.rpm, names.tar].map(name => {
      const bytes = readFileSync(join(made, name))
      return { name, size: bytes.length, sha512: createHash('sha512').update(bytes).digest('base64') }
    })
    writeFileSync(join(made, names.yml), latestYml({ version, files, releaseDate: new Date().toISOString() }))
    const problems = checkLatest(readFileSync(join(made, names.yml), 'utf8'), made, version)
    if (problems.length) fail(`${names.yml}: ${problems.join('; ')}`)

    // The folder gets exactly the files of this release: one that is left from another would be uploaded too.
    mkdirSync(outDir, { recursive: true })
    const strangers = readdirSync(outDir).filter(f => !Object.values(names).includes(f))
    if (strangers.length) fail(`${outDir} holds other files: ${strangers.join(', ')}`)
    for (const name of Object.values(names)) copyFileSync(join(made, name), join(outDir, name))
    for (const f of files) log(`${f.name} ${f.size} bytes`)
    log(`wrote ${outDir}`)
  } finally {
    if (opts['keep-work']) log(`work folder kept: ${work}`)
    else rmSync(work, { recursive: true, force: true })
  }
  if (warnings.length) log(`${warnings.length} warning(s)${dryRun ? '; a real release (without --dry-run) fails on some of them' : ''}`)
}

function parseArgs(argv) {
  const opts = { _: [] }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (!a.startsWith('--')) opts._.push(a)
    else if (['--check', '--dry-run', '--keep-work'].includes(a)) opts[a.slice(2)] = true
    else if (i + 1 < argv.length) opts[a.slice(2)] = argv[++i]
    else fail(`${a} needs a value`)
  }
  return opts
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  const command = opts._[0]
  if (command === 'notices') {
    if (!notices({ check: !!opts.check })) process.exitCode = 1
  } else if (command === 'build') {
    build(opts)
  } else if (command === 'check') {
    if (!opts.dir) fail('--dir <folder> is required')
    const dir = resolve(opts.dir)
    const version = workspaceVersion()
    const { yml } = releaseFiles(version)
    if (!existsSync(join(dir, yml))) fail(`${yml} is not in ${dir}`)
    const problems = checkLatest(readFileSync(join(dir, yml), 'utf8'), dir, version)
    if (problems.length) fail(`${yml}: ${problems.join('; ')}`)
    log(`${yml} of ${version} fits the files beside it`)
  } else if (command === 'files') {
    console.log(Object.values(releaseFiles(workspaceVersion())).join('\n'))
  } else {
    console.log('usage: node scripts/release-linux.mjs notices [--check] | build --bin <path> [--out <dir>] [--dry-run] [--keep-work] | check --dir <dir> | files')
    process.exitCode = 2
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main()
  } catch (e) {
    console.error(`[release-linux] ${e instanceof Failure ? e.message : e.stack}`)
    process.exitCode = 1
  }
}
