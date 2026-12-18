// Writes examples/state.json from the invented state of src/ui/mock.ts, for the tray example.
// Run from the project root: node rust/crates/shell/scripts/make-state.mjs
import { writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const root = resolve(import.meta.dirname, '../../../..')
const { build } = createRequire(pathToFileURL(`${root}/package.json`))('esbuild')
const { outputFiles } = await build({
  entryPoints: [`${root}/src/ui/mock.ts`], bundle: true, write: false, format: 'esm', platform: 'neutral', logLevel: 'error',
})
const { createMockBridge } = await import(`data:text/javascript;base64,${Buffer.from(outputFiles[0].contents).toString('base64')}`)
const state = await createMockBridge(new URLSearchParams(process.argv[2] ?? '')).getState()
writeFileSync(resolve(import.meta.dirname, '../examples/state.json'), `${JSON.stringify(state, null, 1)}\n`)
