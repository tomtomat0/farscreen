/**
 * Try the phone remote in a browser without the app: bundles the page into a temporary folder
 * (same esbuild options as the 'web' target of scripts/build.mjs, dist/ is left alone) and serves
 * it from a fake computer.
 *
 *   node test/remote/serve.ts [port]      then open http://127.0.0.1:<port>/remote#k=PAIRINGKEY_0123456789ab
 *   (or type the code 246810)
 * FARSCREEN_FAKE=wayland gives the computer the sources that Linux lists on Wayland.
 */
import { copyFileSync, mkdirSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { build } from 'esbuild'
import { FakeComputer, sampleState, waylandState } from './fake.ts'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..')
const out = join(tmpdir(), 'farscreen-remote-preview')
mkdirSync(out, { recursive: true })

await build({
  absWorkingDir: root,
  entryPoints: { remote: 'src/web/remote/index.tsx' },
  outdir: out,
  bundle: true,
  platform: 'browser',
  format: 'iife',
  target: ['es2017', 'chrome69', 'safari14', 'firefox68'],
  jsx: 'automatic',
  jsxImportSource: 'preact',
  minify: process.argv.includes('--minify'),
  sourcemap: process.argv.includes('--minify') ? false : 'inline',
  logLevel: 'warning',
  define: { 'process.env.FARSCREEN_DEV': '"1"' },
})
copyFileSync(join(root, 'src/web/remote/index.html'), join(out, 'remote.html'))
copyFileSync(join(root, 'src/web/remote/remote.css'), join(out, 'remote.css'))

const port = Number(process.argv.find(a => /^\d+$/.test(a)) ?? 4805)
const fake = await new FakeComputer({ port, staticDir: out, state: process.env.FARSCREEN_FAKE === 'wayland' ? waylandState() : sampleState(), log: process.argv.includes('--log') }).start()
fake.update(s => {
  s.notices = [{ id: 'n1', level: 'warning', text: 'Bedroom TV asks for a code. Type it on the computer.', at: Date.now() }]
})
console.log(`fake computer on http://127.0.0.1:${fake.port}/remote#k=${fake.pairingKey}  (code ${fake.code})  bundle in ${out}`)
