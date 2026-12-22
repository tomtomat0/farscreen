// Release of the Rust version (ARCHITECTURE.md section 7): packs Farscreen.exe into the same NSIS
// installer that the Electron version uses, so an installed Electron copy upgrades in place.
//
//   node scripts/release-rust.mjs notices [--check]
//       Writes (or with --check only compares) the Rust part of THIRD_PARTY_NOTICES.md.
//   node scripts/release-rust.mjs build --exe <Farscreen.exe> [--out <dir>] [--publish never] [--dry-run]
//       Stages the exe, WebView2Loader.dll, LICENSE.txt and THIRD_PARTY_NOTICES.md in a short temp
//       folder, checks every DLL import, runs electron-builder and checks what it made: the
//       installer, its blockmap and latest.yml (hash and size), the NSIS defines that decide the
//       install folder and the uninstall entry, and that the update check of the Electron versions
//       accepts the result. --dry-run turns the checks that need the finished app (version
//       resource, package.json version, WebView2Loader.dll imported) into warnings.
//   node scripts/release-rust.mjs version
//       Prints the version of rust/Cargo.toml, its channel and the version of package.json.
//   node scripts/release-rust.mjs check-feed <releases.atom file or URL>
//       Fails when the Electron versions would find no release they accept (section 7.1).
//
// Never starts the installer. Needs cargo for `notices` and `build`.
import { execFileSync, spawn } from 'node:child_process'
import { copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, rmdirSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import { gunzipSync } from 'node:zlib'
import { fileURLToPath } from 'node:url'
import { checkFolder, isMingwRuntime } from '../rust/installer/pe.mjs'
import { renderNotices, spliceNotices } from '../rust/installer/notices.mjs'
import { atomFeed, electronUpdateCheck, loadElectronUpdater, sha512 } from '../rust/installer/updater-check.mjs'
import { writeIcons } from './icons.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const rustDir = join(root, 'rust')
const noticesPath = join(root, 'THIRD_PARTY_NOTICES.md')

// What the installed Electron versions know us by (section 7.1). Changing any of these makes the
// new installer a second app beside the old one instead of its upgrade.
export const APP_ID = 'app.farscreen.desktop'
export const APP_GUID = '597c7842-3f17-5941-8eee-2649de727d08'
export const APP_FILENAME = 'farscreen'
export const EXE = 'Farscreen.exe'

// WebView2Loader.dll as Cargo.lock pins it; a new webview2-com-sys needs a new hash here.
export const WEBVIEW2 = { crate: 'webview2-com-sys', version: '0.39.1', sha256: '86545b66cdb0603bc26b626fb9ad610cb6e71f28d468f5ea66df23b03dda96d5' }

// DLLs that the program opens itself with LoadLibrary instead of importing them.
export const LOADED_AT_RUN_TIME = ['WebView2Loader.dll']

const log = (...a) => console.log('[release-rust]', ...a)
const warnings = []
const warn = msg => {
  warnings.push(msg)
  console.warn(`[release-rust] warning: ${msg}`)
}
class Failure extends Error {}
const fail = msg => {
  throw new Failure(msg)
}

/** The version in [workspace.package] of rust/Cargo.toml. */
export function cargoVersion(toml) {
  const section = /\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/.exec(toml)
  const m = section && /^\s*version\s*=\s*"([^"]+)"/m.exec(section[1])
  if (!m) fail('rust/Cargo.toml has no version in [workspace.package]')
  return m[1]
}

/** The channel of a version (section 7.1): the first word of its pre-release part, or null. */
export function channelOf(version) {
  const m = /^\d+\.\d+\.\d+(?:-([0-9A-Za-z-]+)(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z.-]+)?$/.exec(version)
  if (!m) fail(`not a semver version: ${version}`)
  return m[1] ?? null
}

/** True when the Electron versions (alpha.2, alpha.3) take a release of this channel. */
export const electronTakes = channel => channel === null || channel === 'alpha' || channel === 'beta'

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex')
}

function lockedVersion(lock, name) {
  const m = new RegExp(`\\[\\[package\\]\\]\\nname = "${name}"\\nversion = "([^"]+)"`).exec(lock.replace(/\r\n/g, '\n'))
  return m?.[1]
}

function cargoHome() {
  return process.env.CARGO_HOME || join(process.env.USERPROFILE || process.env.HOME || '', '.cargo')
}

/** WebView2Loader.dll from the cargo registry, checked against the pinned hash. */
export function findWebView2Loader() {
  const lock = readFileSync(join(rustDir, 'Cargo.lock'), 'utf8')
  const locked = lockedVersion(lock, WEBVIEW2.crate)
  if (locked !== WEBVIEW2.version) fail(`Cargo.lock has ${WEBVIEW2.crate} ${locked}, this script knows ${WEBVIEW2.version}: check the new WebView2Loader.dll and update WEBVIEW2`)
  const src = join(cargoHome(), 'registry', 'src')
  const candidates = existsSync(src) ? readdirSync(src).map(d => join(src, d, `${WEBVIEW2.crate}-${WEBVIEW2.version}`, 'x64', 'WebView2Loader.dll')).filter(existsSync) : []
  if (!candidates.length) fail(`WebView2Loader.dll of ${WEBVIEW2.crate} ${WEBVIEW2.version} is not in ${src}; build the app first`)
  for (const c of candidates) if (sha256(readFileSync(c)) === WEBVIEW2.sha256) return c
  fail(`WebView2Loader.dll in ${candidates[0]} does not have SHA-256 ${WEBVIEW2.sha256}`)
}

function mingwBinDirs(extra) {
  const dirs = extra ? [extra] : []
  for (const d of (process.env.PATH ?? '').split(';')) if (d && existsSync(join(d, 'gcc.exe'))) dirs.push(d)
  return dirs
}

/** Writes the notices section, or with check only compares it. Returns true when up to date. */
export function notices({ check }) {
  const { text, registry, withoutFile } = renderNotices(rustDir)
  const current = readFileSync(noticesPath, 'utf8')
  const next = spliceNotices(current, text)
  const same = current.replace(/\r\n/g, '\n') === next
  log(`${registry.length} crates from crates.io; ${withoutFile.length} without a licence file of their own`)
  if (check) {
    if (!same) console.error('[release-rust] THIRD_PARTY_NOTICES.md is out of date: run node scripts/release-rust.mjs notices')
    return same
  }
  if (!same) writeFileSync(noticesPath, next)
  log(same ? 'THIRD_PARTY_NOTICES.md was up to date' : 'THIRD_PARTY_NOTICES.md written')
  return true
}

/** Stages the files to be installed and checks their imports. Returns the DLL report. */
export function stage({ exe, appDir, mingwBin, dryRun }) {
  mkdirSync(appDir, { recursive: true })
  copyFileSync(exe, join(appDir, EXE))
  copyFileSync(findWebView2Loader(), join(appDir, 'WebView2Loader.dll'))
  copyFileSync(join(root, 'LICENSE'), join(appDir, 'LICENSE.txt'))
  copyFileSync(noticesPath, join(appDir, 'THIRD_PARTY_NOTICES.md'))

  let report = checkFolder(appDir, EXE, LOADED_AT_RUN_TIME)
  // MinGW runtime DLLs are copied only when something imports them; which ones depends on the GCC.
  const runtimes = [...new Set(report.missing.map(m => m.dll).filter(isMingwRuntime))]
  if (runtimes.length) {
    const dirs = mingwBinDirs(mingwBin)
    for (const dll of runtimes) {
      const from = dirs.map(d => join(d, dll)).find(existsSync)
      if (!from) fail(`${dll} is imported but was found in no MinGW bin folder (${dirs.join(', ') || 'no gcc on PATH'}); pass --mingw-bin`)
      copyFileSync(from, join(appDir, dll))
      log(`copied ${dll} from ${dirname(from)}`)
    }
    report = checkFolder(appDir, EXE, LOADED_AT_RUN_TIME)
  }
  if (report.loaded.length) log(`${EXE} opens ${report.loaded.join(', ')} itself (LoadLibrary)`)
  for (const [file, info] of Object.entries(report.files)) {
    log(`${file} imports ${[...info.imports, ...info.delayed.map(d => `${d} (delayed)`)].join(', ')}`)
  }
  // The crates open Media Foundation at run time (their mfapi.rs). A call of the windows crate's own
  // MF functions brings the import back.
  if (report.notOnWindowsN.length) {
    fail(`${report.notOnWindowsN.map(m => `${m.dll} (by ${m.by})`).join(', ')} imported normally: the program would not start on Windows N without the Media Feature Pack`)
  }
  if (report.wrongMachine.length) fail(`not x64: ${report.wrongMachine.join(', ')}`)
  if (report.missing.length) fail(`DLLs that are neither part of Windows nor installed: ${report.missing.map(m => `${m.dll} (by ${m.by})`).join(', ')}`)
  if (report.unused.length) {
    const msg = `installed but loaded by nothing: ${report.unused.join(', ')}`
    if (dryRun) warn(msg)
    else fail(msg)
  }
  return report
}

/** True when the exe carries a version resource with our name and this version (from app's build.rs). */
export function hasVersionResource(bytes, version) {
  const utf16 = s => Buffer.from(s, 'utf16le')
  return bytes.includes(utf16('VS_VERSION_INFO')) && bytes.includes(utf16('Farscreen')) && bytes.includes(utf16(version))
}

/** Parses `debug('electron-builder:nsis')` output into the defines of each makensis run. */
export function parseDefines(logText) {
  const runs = []
  let current = null
  for (const line of logText.split(/\r?\n/)) {
    if (/electron-builder:nsis \{/.test(line)) {
      current = {}
      runs.push(current)
      continue
    }
    if (!current) continue
    if (/^\s*\}/.test(line)) {
      current = null
      continue
    }
    const m = /^\s+([A-Za-z0-9_]+): (.*?),?$/.exec(line)
    if (!m) continue
    let v = m[2]
    if (/^'.*'$/.test(v)) v = v.slice(1, -1).replace(/\\\\/g, '\\').replace(/\\'/g, "'")
    else if (v === 'null' || v === 'undefined') v = null
    current[m[1]] = v
  }
  // Only the define objects: the commands object that is logged after each has OutFile.
  return runs.filter(r => 'APP_ID' in r)
}

/** The checks on the defines of the final installer run that keep the upgrade in place. */
export function checkDefines(defines, version) {
  const want = {
    APP_ID,
    APP_GUID,
    UNINSTALL_APP_KEY: APP_GUID,
    APP_FILENAME,
    APP_PACKAGE_NAME: APP_FILENAME,
    PRODUCT_NAME: 'Farscreen',
    PRODUCT_FILENAME: 'Farscreen',
    UNINSTALL_DISPLAY_NAME: 'Farscreen',
    SHORTCUT_NAME: 'Farscreen',
    VERSION: version,
  }
  const problems = []
  for (const [k, v] of Object.entries(want)) if (defines[k] !== v) problems.push(`${k} is ${JSON.stringify(defines[k])}, want ${JSON.stringify(v)}`)
  if (!('ONE_CLICK' in defines)) problems.push('ONE_CLICK is not set')
  for (const k of ['INSTALL_MODE_PER_ALL_USERS', 'INSTALL_MODE_PER_ALL_USERS_REQUIRED', 'DELETE_APP_DATA_ON_UNINSTALL', 'BUILD_UNINSTALLER']) {
    if (k in defines) problems.push(`${k} is set`)
  }
  return problems
}

/** The template lines that run the old uninstaller and pick the folder (section 7.1). */
export function checkTemplates(templatesDir) {
  const problems = []
  const read = f => readFileSync(join(templatesDir, f), 'utf8')
  const util = read('include/installUtil.nsh')
  if (!util.includes(`ExecWait '"$uninstallerFileNameTemp" /S /KEEP_APP_DATA $0 _?=$installationDir' $R0`)) problems.push('installUtil.nsh no longer runs the old uninstaller with /S /KEEP_APP_DATA')
  if (!util.includes('StrCpy $0 "$0 --updated"')) problems.push('installUtil.nsh no longer passes --updated to the old uninstaller')
  if (!/readReg \$uninstallString "\$rootKey" "\$\{UNINSTALL_REGISTRY_KEY\}" UninstallString/.test(util)) problems.push('installUtil.nsh no longer finds the old uninstaller by the uninstall key')
  const common = read('common.nsh')
  // The exe and uninstaller names come from PRODUCT_FILENAME; update looks for "Uninstall Farscreen.exe".
  if (!common.includes('!define APP_EXECUTABLE_FILENAME "${PRODUCT_FILENAME}.exe"')) problems.push('common.nsh changed the name of the exe')
  if (!common.includes('!define UNINSTALL_FILENAME "Uninstall ${PRODUCT_FILENAME}.exe"')) problems.push('common.nsh changed the name of the uninstaller')
  const multi = read('multiUser.nsh')
  if (!multi.includes('!define /ifndef UNINSTALL_REGISTRY_KEY "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${UNINSTALL_APP_KEY}"')) problems.push('multiUser.nsh changed the uninstall key')
  if (!multi.includes('ReadRegStr $perUserInstallationFolder HKCU "${INSTALL_REGISTRY_KEY}" InstallLocation')) problems.push('multiUser.nsh no longer reuses the folder of the installed copy')
  if (!multi.includes('StrCpy $INSTDIR "$0\\${APP_FILENAME}"')) problems.push('multiUser.nsh changed the default folder')
  const un = read('uninstaller.nsh')
  if (!/\$\{if\} \$\{isUpdated\}[\s\S]*RMDir \/r \$INSTDIR/.test(un)) problems.push('uninstaller.nsh no longer empties the folder on update')
  if (!/!ifdef DELETE_APP_DATA_ON_UNINSTALL/.test(un)) problems.push('uninstaller.nsh: app data removal is no longer behind DELETE_APP_DATA_ON_UNINSTALL')
  return problems
}

/** Minimal reader for latest.yml as electron-builder writes it, checked with js-yaml when present. */
export function checkLatestYml({ yml, installer, installerName, version, yaml }) {
  const info = yaml.load(yml)
  const problems = []
  const hash = sha512(installer)
  if (info.version !== version) problems.push(`version is ${info.version}, want ${version}`)
  if (!Array.isArray(info.files) || info.files.length !== 1) problems.push('files must hold exactly the installer')
  const f = info.files?.[0] ?? {}
  if (f.url !== installerName) problems.push(`files[0].url is ${f.url}, want ${installerName}`)
  if (f.sha512 !== hash) problems.push('files[0].sha512 does not match the installer')
  if (f.size !== installer.length) problems.push(`files[0].size is ${f.size}, the installer has ${installer.length} bytes`)
  if (info.path !== installerName) problems.push(`path is ${info.path}, want ${installerName}`)
  if (info.sha512 !== hash) problems.push('sha512 does not match the installer')
  if (!info.releaseDate || Number.isNaN(Date.parse(info.releaseDate))) problems.push('releaseDate is missing')
  return { info, problems, hash }
}

/** The blockmap electron-updater fetches beside the installer: gzip JSON whose blocks cover the file. */
export function checkBlockmap(blockmap, installerLength) {
  const map = JSON.parse(gunzipSync(blockmap).toString('utf8'))
  const file = map.files?.[0]
  const total = (file?.sizes ?? []).reduce((a, b) => a + b, 0)
  const problems = []
  if (map.files?.length !== 1) problems.push('blockmap must describe one file')
  if (file && file.sizes.length !== file.checksums.length) problems.push('blockmap sizes and checksums differ in count')
  if (total + (file?.offset ?? 0) !== installerLength) problems.push(`blockmap covers ${total + (file?.offset ?? 0)} bytes, the installer has ${installerLength}`)
  return problems
}

function find7z() {
  const candidates = [
    ...(process.env.PATH ?? '').split(';').filter(Boolean).map(d => join(d, '7z.exe')),
    join(process.env.ProgramFiles ?? 'C:\\Program Files', '7-Zip', '7z.exe'),
  ]
  return candidates.find(existsSync) ?? null
}

/**
 * Unpacks the app archive from the installer with 7-Zip (never runs it) and compares it with the
 * staged folder file by file. Returns the problems, or null when 7-Zip is not installed.
 */
export function checkInstallerContents(installer, appDir, scratch) {
  const sevenZip = find7z()
  if (!sevenZip) return null
  const quiet = { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true }
  mkdirSync(scratch, { recursive: true })
  execFileSync(sevenZip, ['e', `-o${scratch}`, '-y', installer, '$PLUGINSDIR\\app-64.7z'], quiet)
  const unpacked = join(scratch, 'app')
  execFileSync(sevenZip, ['x', `-o${unpacked}`, '-y', join(scratch, 'app-64.7z')], quiet)
  const list = dir => readdirSync(dir, { recursive: true, withFileTypes: true }).filter(e => e.isFile()).map(e => join(e.parentPath ?? e.path, e.name).slice(dir.length + 1)).sort()
  const want = list(appDir)
  const got = list(unpacked)
  const problems = []
  if (want.join('|') !== got.join('|')) problems.push(`installer holds ${got.join(', ')}; staged were ${want.join(', ')}`)
  for (const f of want.filter(f => got.includes(f))) {
    if (sha256(readFileSync(join(appDir, f))) !== sha256(readFileSync(join(unpacked, f)))) problems.push(`${f} differs from the staged file`)
  }
  return problems
}

function run(cmd, args, options) {
  return new Promise((resolvePromise, reject) => {
    const child = spawn(cmd, args, { ...options, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true })
    let out = ''
    child.stdout.on('data', d => {
      out += d
      process.stdout.write(d)
    })
    // stderr holds the long debug output (defines, script); it goes to the log only.
    child.stderr.on('data', d => {
      out += d
    })
    child.on('error', reject)
    child.on('close', code => resolvePromise({ code, out }))
  })
}

// makensis cannot open templates below a long path (this working copy is one), so electron-builder
// runs through a short junction to node_modules; --preserve-symlinks keeps its paths on that side.
function linkNodeModules(work) {
  // Named node_modules so that Node finds electron-builder's dependencies beside it.
  const link = join(work, 'node_modules')
  symlinkSync(join(root, 'node_modules'), link, 'junction')
  return link
}

function unlinkJunction(link) {
  if (!existsSync(link) && !isLink(link)) return
  if (!isLink(link)) fail(`${link} is not a junction; not removing it`)
  try {
    unlinkSync(link)
  } catch {
    rmdirSync(link)
  }
}

function isLink(p) {
  try {
    return lstatSync(p).isSymbolicLink()
  } catch {
    return false
  }
}

async function build(opts) {
  const dryRun = !!opts['dry-run']
  if ((opts.publish ?? 'never') !== 'never') fail('only --publish never: the workflow uploads with gh')
  if (!opts.exe) fail('--exe <path to Farscreen.exe> is required')
  const exe = resolve(opts.exe)
  if (!existsSync(exe)) fail(`${exe} does not exist`)

  const version = cargoVersion(readFileSync(join(rustDir, 'Cargo.toml'), 'utf8'))
  const channel = channelOf(version)
  const pkg = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'))
  log(`version ${version} (channel ${channel ?? 'stable'})`)
  if (pkg.version !== version) {
    const msg = `package.json has ${pkg.version}, rust/Cargo.toml ${version}; the release takes the Cargo version`
    if (dryRun) warn(msg)
    else fail(msg)
  }
  if (!['alpha', 'beta', 'rust', null].includes(channel)) fail(`channel ${channel} is none of alpha, beta, rust or stable (section 7.1)`)

  if (!notices({ check: true })) fail('THIRD_PARTY_NOTICES.md is out of date')

  const exeBytes = readFileSync(exe)
  if (!hasVersionResource(exeBytes, version)) {
    const msg = `${basename(exe)} has no version resource naming Farscreen ${version} (app's build.rs)`
    if (dryRun) warn(msg)
    else fail(msg)
  }

  const work = mkdtempSync(join(tmpdir(), 'fsr-'))
  const appDir = join(work, 'app')
  const projDir = join(work, 'proj')
  const builtDir = join(work, 'out')
  const outDir = resolve(opts.out ?? join(tmpdir(), 'farscreen-release', version))
  let link = null
  let ok = false
  try {
    log(`working in ${work}`)
    stage({ exe, appDir, mingwBin: opts['mingw-bin'], dryRun })

    mkdirSync(projDir, { recursive: true })
    const icons = join(work, 'icons')
    await writeIcons(icons)
    copyFileSync(join(icons, 'icon.ico'), join(projDir, 'icon.ico'))
    // The name gives the install folder (APP_FILENAME) and must stay "farscreen".
    const projPkg = {
      name: APP_FILENAME,
      productName: 'Farscreen',
      version,
      description: pkg.description,
      license: pkg.license,
      author: pkg.author,
      homepage: pkg.homepage,
      repository: pkg.repository,
      private: true,
    }
    writeFileSync(join(projDir, 'package.json'), `${JSON.stringify(projPkg, null, 2)}\n`)
    const config = JSON.parse(readFileSync(join(rustDir, 'installer', 'builder.json'), 'utf8'))
    config.directories = { ...config.directories, output: builtDir }
    writeFileSync(join(projDir, 'builder.json'), `${JSON.stringify(config, null, 2)}\n`)

    link = linkNodeModules(work)
    const builderVersion = JSON.parse(readFileSync(join(link, 'electron-builder', 'package.json'), 'utf8')).version
    const templates = join(link, 'app-builder-lib', 'templates', 'nsis')
    log(`electron-builder ${builderVersion}`)
    const templateProblems = checkTemplates(templates)
    if (templateProblems.length) fail(`NSIS templates of electron-builder ${builderVersion}: ${templateProblems.join('; ')}`)

    const args = [
      '--preserve-symlinks', '--preserve-symlinks-main', join(link, 'electron-builder', 'cli.js'),
      '--win', 'nsis', '--x64', '--prepackaged', appDir, '--projectDir', projDir,
      '--config', join(projDir, 'builder.json'), '--publish', 'never',
    ]
    // DEBUG makes electron-builder log the NSIS defines and write builder-debug.yml with the script.
    const env = { ...process.env, DEBUG: 'electron-builder,electron-builder:nsis', DEBUG_COLORS: 'no', CSC_IDENTITY_AUTO_DISCOVERY: 'false' }
    delete env.GH_TOKEN
    delete env.GITHUB_TOKEN
    const { code, out } = await run(process.execPath, args, { cwd: projDir, env })
    writeFileSync(join(work, 'electron-builder.log'), out)
    if (opts.logs) {
      mkdirSync(resolve(opts.logs), { recursive: true })
      copyFileSync(join(work, 'electron-builder.log'), join(resolve(opts.logs), 'electron-builder.log'))
      if (existsSync(join(builtDir, 'builder-debug.yml'))) copyFileSync(join(builtDir, 'builder-debug.yml'), join(resolve(opts.logs), 'builder-debug.yml'))
    }
    if (code !== 0) {
      console.error(out.split(/\r?\n/).slice(-30).join('\n'))
      fail(`electron-builder ended with ${code}; log in ${join(work, 'electron-builder.log')}`)
    }

    const runs = parseDefines(out)
    const final = runs.filter(r => !('BUILD_UNINSTALLER' in r)).at(-1)
    if (!final) fail('no NSIS defines in the electron-builder log (DEBUG=electron-builder:nsis)')
    const defineProblems = checkDefines(final, version)
    if (defineProblems.length) fail(`NSIS defines: ${defineProblems.join('; ')}`)
    log(`NSIS: ${APP_ID}, uninstall key ${final.UNINSTALL_APP_KEY}, folder Programs\\${final.APP_FILENAME}\\${final.PRODUCT_FILENAME}.exe, one-click, per user`)

    // Three files and nothing else that a release would upload.
    const installerName = `Farscreen-Setup-${version}.exe`
    const expected = [installerName, `${installerName}.blockmap`, 'latest.yml']
    for (const f of expected) if (!existsSync(join(builtDir, f))) fail(`electron-builder did not write ${f}`)
    const installer = readFileSync(join(builtDir, installerName))
    const yml = readFileSync(join(builtDir, 'latest.yml'), 'utf8')
    const yaml = createRequire(join(root, 'node_modules', 'electron-updater', 'package.json'))('js-yaml')
    const latest = checkLatestYml({ yml, installer, installerName, version, yaml })
    if (latest.problems.length) fail(`latest.yml: ${latest.problems.join('; ')}`)
    const blockProblems = checkBlockmap(readFileSync(join(builtDir, `${installerName}.blockmap`)), installer.length)
    if (blockProblems.length) fail(`blockmap: ${blockProblems.join('; ')}`)
    const contents = checkInstallerContents(join(builtDir, installerName), appDir, join(work, 'unpacked'))
    if (contents === null) warn('7-Zip not found: the files inside the installer were not compared with the staged ones')
    else if (contents.length) fail(`installer contents: ${contents.join('; ')}`)
    else log(`installer holds exactly the staged files: ${readdirSync(appDir).join(', ')}`)

    // The Electron versions against this release, with its files served from memory.
    const tag = `v${version}`
    const assets = new Map([[`${tag}/latest.yml`, yml]])
    const updater = loadElectronUpdater(root)
    for (const current of ['0.1.0-alpha.2', '0.1.0-alpha.3']) {
      const r = await electronUpdateCheck({ root, currentVersion: current, feed: atomFeed([tag, 'v0.1.0-alpha.3', 'v0.1.0-alpha.2']), assets })
      const takes = electronTakes(channel)
      if (takes) {
        if (r.error || r.tag !== tag || !r.newer) fail(`electron-updater ${updater.version} as ${current} does not take ${tag}: ${r.error ?? `picked ${r.tag}, newer ${r.newer}`}`)
        const file = r.files[0]
        if (file.url.href !== `https://github.com/tomtomat0/farscreen/releases/download/${tag}/${installerName}`) fail(`electron-updater would download ${file.url.href}`)
        if (file.info.sha512 !== latest.hash || file.info.size !== installer.length) fail('electron-updater reads another hash or size')
        log(`electron-updater ${updater.version} as ${current}: takes ${tag}, downloads ${installerName}`)
      } else {
        if (r.tag === tag) fail(`electron-updater as ${current} would take the opt-in build ${tag}`)
        log(`electron-updater ${updater.version} as ${current}: skips ${tag} (channel ${channel}), as section 7.1 wants`)
      }
    }

    mkdirSync(outDir, { recursive: true })
    for (const f of expected) copyFileSync(join(builtDir, f), join(outDir, f))
    log(`installer ${installer.length} bytes, sha512 ${latest.hash}`)
    log(`wrote ${expected.map(f => join(outDir, f)).join(', ')}`)
    ok = true
  } finally {
    // The junction goes first and alone: a recursive delete must never reach node_modules.
    let linkGone = true
    if (link) {
      try {
        unlinkJunction(link)
      } catch (e) {
        linkGone = false
        warn(`could not remove the junction ${link}: ${e.message}`)
      }
    }
    if (ok && linkGone && !opts['keep-work'] && !(link && (existsSync(link) || isLink(link)))) rmSync(work, { recursive: true, force: true })
    else log(`work folder kept: ${work}`)
  }
  if (warnings.length) log(`${warnings.length} warning(s); a real release (without --dry-run) fails on them`)
}

/** Section 7.1: the feed must still hold a release that alpha.2 takes. */
export async function checkFeed(source, root_ = root) {
  const feed = /^https:\/\//.test(source) ? await (await fetch(source)).text() : readFileSync(source, 'utf8')
  const tags = [...feed.matchAll(/<link[^>]*href="[^"]*\/releases\/tag\/(v?[^"/]+)"/g)].map(m => m[1])
  // Every tag has some latest.yml here: this checks the choice of release, not the files in it.
  const assets = new Map(tags.map(t => [`${t}/latest.yml`, `version: ${t.replace(/^v/, '')}\npath: Farscreen-Setup.exe\nsha512: x\n`]))
  const r = await electronUpdateCheck({ root: root_, currentVersion: '0.1.0-alpha.2', feed, assets })
  return { tags, picked: r.tag ?? null, error: r.error ?? null }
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

async function main() {
  const opts = parseArgs(process.argv.slice(2))
  const command = opts._[0]
  if (command === 'notices') {
    if (!notices({ check: !!opts.check })) process.exitCode = 1
  } else if (command === 'build') {
    await build(opts)
  } else if (command === 'version') {
    const version = cargoVersion(readFileSync(join(rustDir, 'Cargo.toml'), 'utf8'))
    const packageJson = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')).version
    console.log(`version=${version}\nchannel=${channelOf(version) ?? 'stable'}\npackage=${packageJson}`)
  } else if (command === 'check-feed') {
    if (!opts._[1]) fail('check-feed <releases.atom file or URL>')
    const r = await checkFeed(opts._[1])
    log(`feed: ${r.tags.join(', ') || 'no entries'}`)
    if (!r.picked) fail(`alpha.2 would find no release it takes (${r.error}). Remove old opt-in releases (section 7.1).`)
    log(`alpha.2 would look at ${r.picked}`)
  } else {
    console.log('usage: node scripts/release-rust.mjs notices [--check] | version | build --exe <path> [--out <dir>] [--logs <dir>] [--publish never] [--dry-run] [--keep-work] [--mingw-bin <dir>] | check-feed <file or URL>')
    process.exitCode = 2
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch(e => {
    console.error(`[release-rust] ${e instanceof Failure ? e.message : e.stack}`)
    process.exitCode = 1
  })
}
