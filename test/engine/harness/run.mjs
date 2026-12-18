// Builds the engine into its own folder and runs the harness against the real screen:
//   node test/engine/harness/run.mjs              everything (about three minutes)
//   node test/engine/harness/run.mjs mp4,webrtc   only some scenarios, see main.ts
// Shows a small test window, plays very quiet tones and exits by itself.
import { build } from 'esbuild'
import { spawn } from 'node:child_process'
import { cp, mkdir, mkdtemp, rm } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../../..')
const out = await mkdtemp(join(tmpdir(), 'farscreen-harness-'))
const electron = createRequire(import.meta.url)('electron')

const common = { absWorkingDir: root, bundle: true, logLevel: 'warning', minify: true, target: 'chrome140' }
const cjs = { platform: 'node', format: 'cjs', external: ['electron'], outExtension: { '.js': '.cjs' } }
let code = 1
try {
  await Promise.all([
    build({ ...common, ...cjs, entryPoints: { main: 'test/engine/harness/main.ts' }, outdir: join(out, 'main') }),
    build({ ...common, ...cjs, entryPoints: { capture: 'src/preload/capture.ts' }, outdir: join(out, 'preload') }),
    build({
      ...common,
      platform: 'browser',
      format: 'iife',
      entryPoints: { capture: 'src/capture/index.ts', 'pcm-worklet': 'src/capture/pcm-worklet.ts' },
      outdir: join(out, 'capture'),
    }),
  ])
  await cp(join(root, 'src/capture/capture.html'), join(out, 'capture/capture.html'))
  await mkdir(join(out, 'pages'))
  for (const page of ['target.html', 'viewer.html']) await cp(join(here, page), join(out, 'pages', page))

  const child = spawn(electron, [join(out, 'main/main.cjs'), `--user-data-dir=${join(out, 'profile')}`], {
    stdio: 'inherit',
    env: { ...process.env, FARSCREEN_HARNESS: out, FARSCREEN_ONLY: process.argv[2] ?? '' },
  })
  code = await new Promise(done => child.on('exit', c => done(c ?? 1)))
} finally {
  await rm(out, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }).catch(() => undefined)
}
process.exit(code)
