// Build script: bundles every process of the app with esbuild and copies static files.
//   node scripts/build.mjs            one-off build into dist/
//   node scripts/build.mjs --watch    rebuild on change
import { build, context } from 'esbuild'
import { cp, mkdir, rm, readdir, stat } from 'node:fs/promises'
import { existsSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { writeIcons } from './icons.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const dist = join(root, 'dist')
const watch = process.argv.includes('--watch')
const dev = watch || process.argv.includes('--dev')

const common = {
  bundle: true,
  sourcemap: dev ? 'inline' : false,
  minify: !dev,
  logLevel: 'info',
  legalComments: 'none',
  define: { 'process.env.FARSCREEN_DEV': JSON.stringify(dev ? '1' : '') },
}

/** Each entry is one esbuild invocation. Entries whose source file does not exist yet are skipped. */
const targets = [
  {
    // Electron main process (Node). CommonJS so that `require('electron')` works everywhere.
    name: 'main',
    entryPoints: { main: 'src/main/main.ts' },
    outdir: 'dist/main',
    platform: 'node',
    format: 'cjs',
    target: 'node22',
    outExtension: { '.js': '.cjs' },
    // electron-updater ships in node_modules (installed by electron-builder), not in the bundle.
    external: ['electron', 'electron-updater', 'bufferutil', 'utf-8-validate'],
  },
  {
    // Sandboxed preload scripts: may only require('electron').
    name: 'preload',
    entryPoints: { ui: 'src/preload/ui.ts', capture: 'src/preload/capture.ts' },
    outdir: 'dist/preload',
    platform: 'node',
    format: 'cjs',
    target: 'chrome140',
    outExtension: { '.js': '.cjs' },
    external: ['electron'],
  },
  {
    // The app's own windows (tray panel, settings).
    name: 'ui',
    entryPoints: { app: 'src/ui/index.tsx' },
    outdir: 'dist/ui',
    platform: 'browser',
    format: 'iife',
    target: 'chrome140',
    jsx: 'automatic',
    jsxImportSource: 'preact',
  },
  {
    // Hidden capture/encode window plus its audio worklet (must be a separate file).
    name: 'capture',
    entryPoints: { capture: 'src/capture/index.ts', 'pcm-worklet': 'src/capture/pcm-worklet.ts' },
    outdir: 'dist/capture',
    platform: 'browser',
    format: 'iife',
    target: 'chrome140',
  },
  {
    // Pages served over HTTP to other devices (TV browsers, phones). Conservative syntax target.
    name: 'web',
    entryPoints: { receiver: 'src/web/receiver/index.ts', remote: 'src/web/remote/index.tsx' },
    outdir: 'dist/web',
    platform: 'browser',
    format: 'iife',
    target: ['es2017', 'chrome69', 'safari14', 'firefox68'],
    jsx: 'automatic',
    jsxImportSource: 'preact',
  },
]

/** Static files copied verbatim: [from, to]. */
const statics = [
  ['src/ui/index.html', 'dist/ui/index.html'],
  ['src/ui/app.css', 'dist/ui/app.css'],
  ['src/capture/capture.html', 'dist/capture/capture.html'],
  ['src/web/receiver/index.html', 'dist/web/receiver.html'],
  ['src/web/receiver/receiver.css', 'dist/web/receiver.css'],
  ['src/web/remote/index.html', 'dist/web/remote.html'],
  ['src/web/remote/remote.css', 'dist/web/remote.css'],
]

function prune(target) {
  const entryPoints = {}
  for (const [name, file] of Object.entries(target.entryPoints)) {
    if (existsSync(join(root, file))) entryPoints[name] = file
    else console.warn(`[build] skipping missing entry ${file}`)
  }
  return { ...target, entryPoints }
}

async function copyStatics() {
  for (const [from, to] of statics) {
    const src = join(root, from)
    if (!existsSync(src)) continue
    await mkdir(dirname(join(root, to)), { recursive: true })
    await cp(src, join(root, to))
  }
  await mkdir(join(dist, 'assets'), { recursive: true })
  await writeIcons(join(dist, 'assets'))
  const assets = join(root, 'assets')
  if (existsSync(assets)) {
    for (const f of await readdir(assets)) {
      if ((await stat(join(assets, f))).isFile()) await cp(join(assets, f), join(dist, 'assets', f))
    }
  }
}

async function main() {
  if (!watch) await rm(dist, { recursive: true, force: true })
  await mkdir(dist, { recursive: true })
  const jobs = targets.map(prune).filter(t => Object.keys(t.entryPoints).length > 0)
  const toOptions = ({ name, ...t }) => ({ ...common, ...t, absWorkingDir: root })
  if (watch) {
    const ctxs = await Promise.all(jobs.map(t => context(toOptions(t))))
    await Promise.all(ctxs.map(c => c.watch()))
    await copyStatics()
    console.log('[build] watching…')
  } else {
    await Promise.all(jobs.map(t => build(toOptions(t))))
    await copyStatics()
    console.log('[build] done')
  }
}

main().catch(err => {
  console.error(err)
  process.exit(1)
})
