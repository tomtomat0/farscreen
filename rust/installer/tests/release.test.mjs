// Tests of the release helpers. Run: node --test rust/installer/tests
// Nothing here starts an installer or touches the registry; files go to the temp folder only.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { cpSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { gzipSync } from 'node:zlib'
import { fileURLToPath } from 'node:url'
import { checkFolder, isMingwRuntime, isSystemDll, readImports } from '../pe.mjs'
import { BEGIN, END, kindOf, licenceAllowed, spliceNotices } from '../notices.mjs'
import { atomFeed, electronUpdateCheck, sha512 } from '../updater-check.mjs'
import {
  APP_GUID, cargoVersion, channelOf, checkBlockmap, checkDefines, checkFeed, checkLatestYml, checkTemplates,
  electronTakes, findWebView2Loader, hasVersionResource, parseDefines, stage,
} from '../../../scripts/release-rust.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', '..')
const hasNodeModules = existsSync(join(root, 'node_modules', 'electron-updater'))
const temp = () => mkdtempSync(join(tmpdir(), 'fsr-test-'))

/** A minimal PE32+ file with the given normal and delay-loaded imports. */
function fakePe({ imports = [], delayed = [], machine = 0x8664 }) {
  const buf = Buffer.alloc(0x1000)
  buf.writeUInt16LE(0x5a4d, 0)
  buf.writeUInt32LE(0x80, 0x3c)
  buf.writeUInt32LE(0x4550, 0x80)
  buf.writeUInt16LE(machine, 0x84)
  buf.writeUInt16LE(1, 0x86) // one section
  buf.writeUInt16LE(240, 0x94) // optional header size
  const opt = 0x98
  buf.writeUInt16LE(0x20b, opt)
  buf.writeBigUInt64LE(0x140000000n, opt + 24)
  buf.writeUInt32LE(16, opt + 108)
  const section = opt + 240
  const va = 0x1000
  const raw = 0x200
  buf.writeUInt32LE(0xe00, section + 8)
  buf.writeUInt32LE(va, section + 12)
  buf.writeUInt32LE(0xe00, section + 16)
  buf.writeUInt32LE(raw, section + 20)
  // Layout inside the section: import descriptors at 0, delay descriptors at 0x200, names at 0x400.
  let name = 0x400
  const putName = s => {
    buf.write(`${s}\0`, raw + name, 'latin1')
    const rva = va + name
    name += s.length + 1
    return rva
  }
  imports.forEach((dll, i) => buf.writeUInt32LE(putName(dll), raw + i * 20 + 12))
  delayed.forEach((dll, i) => {
    buf.writeUInt32LE(1, raw + 0x200 + i * 32)
    buf.writeUInt32LE(putName(dll), raw + 0x200 + i * 32 + 4)
  })
  if (imports.length) buf.writeUInt32LE(va, opt + 112 + 8)
  if (delayed.length) buf.writeUInt32LE(va + 0x200, opt + 112 + 13 * 8)
  return buf
}

test('PE imports: normal and delay-loaded, machine type', () => {
  const r = readImports(fakePe({ imports: ['KERNEL32.dll', 'WebView2Loader.dll'], delayed: ['libgcc_s_seh-1.dll'] }))
  assert.equal(r.machine, 0x8664)
  assert.deepEqual(r.imports, ['KERNEL32.dll', 'WebView2Loader.dll'])
  assert.deepEqual(r.delayed, ['libgcc_s_seh-1.dll'])
  assert.throws(() => readImports(Buffer.from('not a program')), /not a valid PE/)
})

test('system DLLs and MinGW runtimes', () => {
  for (const n of ['KERNEL32.dll', 'api-ms-win-crt-heap-l1-1-0.dll', 'ext-ms-win-ntuser-window-l1-1-0.dll', 'WS2_32.dll', 'bcryptprimitives.dll']) assert.ok(isSystemDll(n), n)
  for (const n of ['WebView2Loader.dll', 'libgcc_s_seh-1.dll', 'vcruntime140.dll', 'msvcp140.dll']) assert.ok(!isSystemDll(n), n)
  assert.ok(isMingwRuntime('libwinpthread-1.dll'))
  assert.ok(isMingwRuntime('libstdc++-6.dll'))
  assert.ok(!isMingwRuntime('WebView2Loader.dll'))
})

test('folder check: follows DLLs beside the exe, reports missing, unused and wrong machine', () => {
  const dir = temp()
  try {
    writeFileSync(join(dir, 'Farscreen.exe'), fakePe({ imports: ['KERNEL32.dll', 'WebView2Loader.dll'], delayed: ['vcruntime140.dll'] }))
    writeFileSync(join(dir, 'WebView2Loader.dll'), fakePe({ imports: ['missing.dll', 'ole32.dll'] }))
    writeFileSync(join(dir, 'extra.dll'), fakePe({ machine: 0x14c }))
    const r = checkFolder(dir, 'Farscreen.exe')
    assert.deepEqual(r.missing.map(m => `${m.dll}<${m.by}`).sort(), ['missing.dll<WebView2Loader.dll', 'vcruntime140.dll<Farscreen.exe'])
    assert.deepEqual(r.unused, ['extra.dll'])
    assert.deepEqual(r.wrongMachine, [])
    writeFileSync(join(dir, 'Farscreen.exe'), fakePe({ imports: ['extra.dll'] }))
    assert.deepEqual(checkFolder(dir, 'Farscreen.exe').wrongMachine, ['extra.dll'])
    // A DLL opened with LoadLibrary counts as used when the exe names it, and its imports are walked.
    const exe = fakePe({ imports: ['KERNEL32.dll'] })
    Buffer.from('WebView2Loader.dll\0', 'utf16le').copy(exe, 0xe00)
    writeFileSync(join(dir, 'Farscreen.exe'), exe)
    const loaded = checkFolder(dir, 'Farscreen.exe', ['WebView2Loader.dll'])
    assert.deepEqual(loaded.loaded, ['WebView2Loader.dll'])
    assert.deepEqual(loaded.missing.map(m => m.dll), ['missing.dll'])
    assert.deepEqual(loaded.unused, ['extra.dll'])
    rmSync(join(dir, 'WebView2Loader.dll'))
    assert.deepEqual(checkFolder(dir, 'Farscreen.exe', ['WebView2Loader.dll']).missing, [{ dll: 'WebView2Loader.dll', by: 'Farscreen.exe (LoadLibrary)' }])
    writeFileSync(join(dir, 'Farscreen.exe'), fakePe({ imports: ['KERNEL32.dll'] }))
    assert.deepEqual(checkFolder(dir, 'Farscreen.exe', ['WebView2Loader.dll']).loaded, [])
    // Media Foundation is missing on Windows N without the Media Feature Pack: a normal import
    // stops the exe from starting there, a delayed one does not.
    writeFileSync(join(dir, 'Farscreen.exe'), fakePe({ imports: ['KERNEL32.dll', 'MFPlat.dll'], delayed: ['mfreadwrite.dll'] }))
    const n = checkFolder(dir, 'Farscreen.exe')
    assert.deepEqual(n.missing, [])
    assert.deepEqual(n.notOnWindowsN, [{ dll: 'MFPlat.dll', by: 'Farscreen.exe' }])
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test('licence expressions', () => {
  for (const ok of ['MIT', 'MIT OR Apache-2.0', 'MIT/Apache-2.0', 'Apache-2.0 WITH LLVM-exception', 'GPL-2.0-only OR MIT',
    '(MIT OR Apache-2.0) AND Unicode-3.0',
    'ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)']) {
    assert.ok(licenceAllowed(ok), ok)
  }
  for (const no of ['GPL-2.0-only', 'MIT AND GPL-2.0-only', 'MPL-2.0', 'SSPL-1.0', '', null]) assert.ok(!licenceAllowed(no), String(no))
  assert.throws(() => licenceAllowed('(MIT OR'), /licence expression/)
  assert.throws(() => licenceAllowed('MIT Apache-2.0'), /licence expression/)
})

test('licence kinds', () => {
  assert.equal(kindOf('Apache License\n   Version 2.0, January 2004'), 'Apache-2.0')
  assert.equal(kindOf('Permission is hereby granted, free of charge, to any person'), 'MIT')
  assert.equal(kindOf('Redistribution and use in source and binary forms'), 'BSD')
})

test('notices: the section goes before "Not included", is replaced in place, needs both markers', () => {
  const base = '# Notices\n\n## doubletake\n\ntext\n\n## Not included\n\nffmpeg\n'
  const first = spliceNotices(base, `${BEGIN}\nA\n${END}`)
  assert.equal(first, `# Notices\n\n## doubletake\n\ntext\n\n${BEGIN}\nA\n${END}\n\n## Not included\n\nffmpeg\n`)
  const second = spliceNotices(first, `${BEGIN}\nB\n${END}`)
  assert.equal(second, first.replace('\nA\n', '\nB\n'))
  assert.throws(() => spliceNotices(`x\n${BEGIN}\n`, `${BEGIN}\n${END}`), /one of the markers/)
})

test('versions and channels (section 7.1)', () => {
  assert.equal(cargoVersion('[workspace]\nresolver = "3"\n\n[workspace.package]\nversion = "0.2.0-alpha.1"\nedition = "2024"\n\n[workspace.dependencies]\nversion = "9"\n'), '0.2.0-alpha.1')
  assert.throws(() => cargoVersion('[package]\nversion = "1.0.0"\n'), /no version/)
  assert.equal(channelOf('0.2.0-alpha.1'), 'alpha')
  assert.equal(channelOf('0.1.0-rust.3'), 'rust')
  assert.equal(channelOf('1.0.0'), null)
  assert.throws(() => channelOf('v1.0'), /semver/)
  assert.ok(electronTakes('alpha') && electronTakes('beta') && electronTakes(null))
  assert.ok(!electronTakes('rust'))
})

test('version resource is looked for in UTF-16', () => {
  const u = s => Buffer.from(s, 'utf16le')
  assert.ok(hasVersionResource(Buffer.concat([u('VS_VERSION_INFO'), u('Farscreen'), u('0.2.0-alpha.1')]), '0.2.0-alpha.1'))
  assert.ok(!hasVersionResource(Buffer.concat([u('VS_VERSION_INFO'), u('Farscreen'), u('0.2.0-alpha.2')]), '0.2.0-alpha.1'))
})

// The form electron-builder 26.18.0 logs with DEBUG=electron-builder:nsis (shortened).
const LOG = `  • building        target=nsis
2026-12-21T21:22:07.423Z electron-builder:nsis {
  APP_ID: 'app.farscreen.desktop',
  APP_GUID: '597c7842-3f17-5941-8eee-2649de727d08',
  UNINSTALL_APP_KEY: '597c7842-3f17-5941-8eee-2649de727d08',
  PRODUCT_NAME: 'Farscreen',
  PRODUCT_FILENAME: 'Farscreen',
  APP_FILENAME: 'farscreen',
  VERSION: '0.2.0-alpha.1',
  PROJECT_DIR: 'C:\\\\Temp\\\\proj',
  APP_PACKAGE_NAME: 'farscreen',
  ONE_CLICK: null,
  RUN_AFTER_FINISH: null,
  SHORTCUT_NAME: 'Farscreen',
  UNINSTALL_DISPLAY_NAME: 'Farscreen',
  ESTIMATED_SIZE: 748,
  COMPRESS: 'auto'
}
2026-12-21T21:22:07.423Z electron-builder:nsis {
  OutFile: '"C:\\\\Temp\\\\out\\\\Farscreen-Setup-0.2.0-alpha.1.exe"',
  VIAddVersionKey: [
    '/LANG=1033 ProductName "Farscreen"'
  ],
  Unicode: true
}
`

test('NSIS defines: parsed from the debug log and checked', () => {
  const runs = parseDefines(LOG)
  assert.equal(runs.length, 1)
  assert.equal(runs[0].PROJECT_DIR, 'C:\\Temp\\proj')
  assert.deepEqual(checkDefines(runs[0], '0.2.0-alpha.1'), [])
  const other = parseDefines(LOG.replace(/597c7842-3f17-5941-8eee-2649de727d08/g, '00000000-0000-0000-0000-000000000000').replace("'farscreen'", "'Farscreen'"))[0]
  const problems = checkDefines(other, '0.2.0-alpha.1')
  assert.ok(problems.some(p => p.startsWith('APP_GUID')))
  assert.ok(problems.some(p => p.startsWith('UNINSTALL_APP_KEY')))
  assert.ok(problems.some(p => p.startsWith('APP_FILENAME')))
  assert.ok(checkDefines({ ...runs[0], DELETE_APP_DATA_ON_UNINSTALL: null }, '0.2.0-alpha.1').includes('DELETE_APP_DATA_ON_UNINSTALL is set'))
  const { ONE_CLICK, ...assisted } = runs[0]
  assert.ok(ONE_CLICK === null && checkDefines(assisted, '0.2.0-alpha.1').includes('ONE_CLICK is not set'))
  assert.ok(checkDefines(runs[0], '0.2.0-alpha.2').some(p => p.startsWith('VERSION')))
  assert.equal(APP_GUID, '597c7842-3f17-5941-8eee-2649de727d08')
})

test('NSIS templates: the upgrade lines are found, and a change is noticed', { skip: !hasNodeModules }, () => {
  const templates = join(root, 'node_modules', 'app-builder-lib', 'templates', 'nsis')
  assert.deepEqual(checkTemplates(templates), [])
  const copy = temp()
  try {
    cpSync(templates, copy, { recursive: true })
    const util = join(copy, 'include', 'installUtil.nsh')
    writeFileSync(util, readFileSync(util, 'utf8').replace('StrCpy $0 "$0 --updated"', 'StrCpy $0 "$0"'))
    assert.deepEqual(checkTemplates(copy), ['installUtil.nsh no longer passes --updated to the old uninstaller'])
  } finally {
    rmSync(copy, { recursive: true, force: true })
  }
})

test('latest.yml and blockmap checks', { skip: !hasNodeModules }, () => {
  const yaml = createRequire(join(root, 'node_modules', 'electron-updater', 'package.json'))('js-yaml')
  const installer = Buffer.from('installer bytes')
  const name = 'Farscreen-Setup-0.2.0-alpha.1.exe'
  const good = `version: 0.2.0-alpha.1\nfiles:\n  - url: ${name}\n    sha512: ${sha512(installer)}\n    size: ${installer.length}\npath: ${name}\nsha512: ${sha512(installer)}\nreleaseDate: '2026-12-21T21:22:11.802Z'\n`
  assert.deepEqual(checkLatestYml({ yml: good, installer, installerName: name, version: '0.2.0-alpha.1', yaml }).problems, [])
  const bad = checkLatestYml({ yml: good.replace(`size: ${installer.length}`, 'size: 1'), installer: Buffer.from('other bytes!!!!'), installerName: name, version: '0.2.0-alpha.1', yaml }).problems
  assert.ok(bad.includes('files[0].sha512 does not match the installer'))
  assert.ok(bad.some(p => p.startsWith('files[0].size')))
  assert.ok(bad.includes('sha512 does not match the installer'))
  const map = sizes => gzipSync(JSON.stringify({ version: '2', files: [{ name: 'file', offset: 0, checksums: sizes.map(() => 'x'), sizes }] }))
  assert.deepEqual(checkBlockmap(map([10, 5]), 15), [])
  assert.equal(checkBlockmap(map([10]), 15).length, 1)
})

// The rows of the channel table of section 7.1 that concern the Electron copies, with
// electron-updater's own code. A row for each kind of release they may see.
test('electron-updater in alpha.2 and alpha.3 takes alpha, beta and stable, skips rust', { skip: !hasNodeModules }, async () => {
  for (const current of ['0.1.0-alpha.2', '0.1.0-alpha.3']) {
    for (const [version, takes] of [['0.2.0-alpha.1', true], ['0.2.0-beta.1', true], ['0.2.0', true], ['0.1.0-rust.1', false]]) {
      const tag = `v${version}`
      const name = `Farscreen-Setup-${version}.exe`
      const yml = `version: ${version}\nfiles:\n  - url: ${name}\n    sha512: abc\n    size: 3\npath: ${name}\nsha512: abc\n`
      const assets = new Map([[`${tag}/latest.yml`, yml], ['v0.1.0-alpha.3/latest.yml', 'version: 0.1.0-alpha.3\npath: a.exe\nsha512: x\n']])
      const r = await electronUpdateCheck({ root, currentVersion: current, feed: atomFeed([tag, 'v0.1.0-alpha.3', 'v0.1.0-alpha.2']), assets })
      if (takes) {
        assert.equal(r.tag, tag, `${current} -> ${version}: ${r.error}`)
        assert.equal(r.newer, true)
        assert.equal(r.files[0].url.href, `https://github.com/tomtomat0/farscreen/releases/download/${tag}/${name}`)
      } else {
        assert.notEqual(r.tag, tag, `${current} must skip ${version}`)
      }
    }
  }
})

test('check-feed: fails when only opt-in builds are left in the feed', { skip: !hasNodeModules }, async () => {
  const dir = temp()
  try {
    const onlyRust = join(dir, 'rust.atom')
    writeFileSync(onlyRust, atomFeed(['v0.1.0-rust.3', 'v0.1.0-rust.2', 'v0.1.0-rust.1']))
    const r = await checkFeed(onlyRust, root)
    assert.equal(r.picked, null)
    assert.equal(r.error, 'ERR_UPDATER_NO_PUBLISHED_VERSIONS')
    const mixed = join(dir, 'mixed.atom')
    writeFileSync(mixed, atomFeed(['v0.1.0-rust.3', 'v0.1.0-alpha.3', 'v0.1.0-alpha.2']))
    assert.equal((await checkFeed(mixed, root)).picked, 'v0.1.0-alpha.3')
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

// Needs gcc (MinGW) and the cargo registry with webview2-com-sys: builds a small C program that
// imports WebView2Loader.dll and two MinGW runtime DLLs, and stages it. The program is not run.
const gcc = (process.env.PATH ?? '').split(';').map(d => join(d, 'gcc.exe')).find(existsSync)
test('staging copies the MinGW DLLs that are imported and finds nothing missing', { skip: !gcc && 'no gcc on PATH' }, () => {
  const dir = temp()
  try {
    const src = join(dir, 't.c')
    writeFileSync(src, `#include <pthread.h>
#include <stdio.h>
long __stdcall GetAvailableCoreWebView2BrowserVersionString(const unsigned short *, unsigned short **);
int main(int argc, char **argv) {
  volatile unsigned __int128 a = argc, b = 7;
  unsigned short *v = 0;
  if (argc > 5) GetAvailableCoreWebView2BrowserVersionString(0, &v);
  printf("%d %p\\n", (int)(a / b), (void *)pthread_self());
  return 0;
}
`)
    const loader = findWebView2Loader()
    const exe = join(dir, 'Farscreen.exe')
    execFileSync(gcc, ['-O1', '-shared-libgcc', src, loader, '-Wl,-Bdynamic', '-lwinpthread', '-o', exe], { stdio: 'pipe' })
    const appDir = join(dir, 'app')
    const report = stage({ exe, appDir, dryRun: false })
    assert.deepEqual(report.missing, [])
    assert.deepEqual(report.unused, [])
    const files = Object.keys(report.files).map(f => f.toLowerCase()).sort()
    assert.ok(files.includes('webview2loader.dll'))
    assert.ok(files.includes('libwinpthread-1.dll'))
    assert.ok(files.some(f => /^libgcc_s_.*\.dll$/.test(f)))
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})
