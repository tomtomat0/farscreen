import assert from 'node:assert/strict'
import { test } from 'node:test'
import { displayOf, isDisplayGone, rememberDisplays } from '../../src/main/engine/display-ids.ts'
import { buildSources, fillDisplayIds } from '../../src/main/engine/source-list.ts'
import type { BuildOptions, RawDisplay, RawSource, Thumbnail } from '../../src/main/engine/source-list.ts'

const display = (id: number, label: string, width: number, height: number, scaleFactor = 1, internal = false): RawDisplay => ({
  id,
  label,
  internal,
  size: { width, height },
  scaleFactor,
})
const screenSource = (n: number, thumb: { width: number; height: number } | undefined, display_id = ''): RawSource => ({
  id: `screen:${n}:0`,
  name: `Screen ${n + 1}`,
  display_id,
  jpeg: Buffer.from(`s${n}`),
  ...(thumb ? { thumbSize: thumb } : {}),
})
const windowSource: RawSource = { id: 'window:100:0', name: 'Notes', display_id: '', jpeg: null, thumbSize: { width: 320, height: 180 } }

// A 16:10 monitor (thumbnail 320x200) and a 3:2 laptop panel at 150% (thumbnail 300x200).
const DISPLAYS = [display(11, 'DELL U2412M', 1920, 1200), display(22, 'LQ144P1JX01', 1600, 1067, 1.5, true), display(33, 'IddSampleDriver', 1280, 720)]
const raw = (): RawSource[] => [
  screenSource(0, { width: 320, height: 200 }),
  screenSource(1, { width: 300, height: 200 }),
  screenSource(2, { width: 320, height: 180 }),
  windowSource,
]
const options = (displays: RawDisplay[] = DISPLAYS): BuildOptions => ({
  displays,
  primaryId: 22,
  ownIds: [],
  isVirtual: name => name.startsWith('Idd'),
  thumbnails: new Map<string, Thumbnail>(),
})

test('empty display ids are filled in by enumeration order when every shape agrees', () => {
  const filled = fillDisplayIds(raw(), DISPLAYS)
  assert.deepEqual(filled.map(s => s.display_id), ['11', '22', '33', ''])

  const list = buildSources(filled, options())
  assert.deepEqual(list.map(s => s.name), ['Built-in display', 'DELL U2412M', 'IddSampleDriver', 'Notes'])
  assert.deepEqual(list.map(s => s.displayId), ['22', '11', '33', undefined])
  assert.equal(list[0]!.primary, true)
  assert.equal(list[1]!.primary, false)
  assert.deepEqual([list[0]!.width, list[0]!.height], [2400, 1601])
  assert.deepEqual([list[1]!.width, list[1]!.height], [1920, 1200])
  assert.equal(list[2]!.virtual, true)
  assert.equal(list[1]!.virtual, undefined)

  rememberDisplays(filled)
  assert.equal(displayOf('screen:0:0'), '11')
  assert.equal(displayOf('screen:1:0'), '22')
  assert.equal(displayOf('screen:2:0'), '33')
  assert.equal(displayOf('window:100:0'), undefined)
  assert.equal(isDisplayGone('screen:1:0', ['11', '22', '33']), false)
  assert.equal(isDisplayGone('screen:1:0', ['11', '33']), true)
})

test('the single laptop panel seen on Windows with Electron 45', () => {
  const panel = [display(1070918925, 'LQ144P1JX01', 1600, 1067, 1.5, true)]
  const found: RawSource[] = [{ id: 'screen:0:0', name: 'Entire screen', display_id: '', jpeg: Buffer.from('x'), thumbSize: { width: 300, height: 200 } }]
  const list = buildSources(fillDisplayIds(found, panel), { ...options(panel), primaryId: 1070918925 })
  assert.deepEqual(list, [{ kind: 'display', sourceId: 'screen:0:0', name: 'Built-in display', thumbVersion: 1, displayId: '1070918925', width: 2400, height: 1601, primary: true }])
})

test('no mapping when the number of screens and displays differ', () => {
  const sources = raw()
  assert.equal(fillDisplayIds(sources, DISPLAYS.slice(0, 2)), sources)
  const fewer = sources.slice(0, 2)
  assert.equal(fillDisplayIds(fewer, DISPLAYS), fewer)
  assert.deepEqual(fewer.map(s => s.display_id), ['', ''])
  assert.deepEqual(fillDisplayIds([windowSource], DISPLAYS), [windowSource])

  const list = buildSources(fillDisplayIds(sources, DISPLAYS.slice(0, 2)), options(DISPLAYS.slice(0, 2)))
  assert.deepEqual(list.map(s => s.name), ['Screen 1', 'Screen 2', 'Screen 3', 'Notes'])
  assert.ok(list.every(s => s.displayId === undefined && s.primary === undefined && s.width === undefined))
  rememberDisplays(fillDisplayIds(sources, DISPLAYS.slice(0, 2)))
  assert.equal(displayOf('screen:0:0'), undefined)
})

test('one thumbnail of the wrong shape cancels the whole mapping', () => {
  // The order is off: the 3:2 panel comes first, the 16:10 monitor second.
  const swapped = [DISPLAYS[1]!, DISPLAYS[0]!, DISPLAYS[2]!]
  const sources = raw()
  assert.equal(fillDisplayIds(sources, swapped), sources)
  // Only the last pair disagrees: still nothing is filled in.
  const wrongLast = [DISPLAYS[0]!, DISPLAYS[1]!, display(33, 'IddSampleDriver', 1024, 768)]
  assert.equal(fillDisplayIds(sources, wrongLast), sources)
  rememberDisplays(fillDisplayIds(sources, wrongLast))
  assert.equal(displayOf('screen:0:0'), undefined)
})

test('empty thumbnails do not veto, small rounding is tolerated', () => {
  const sources = [screenSource(0, { width: 0, height: 0 }), screenSource(1, undefined), screenSource(2, { width: 320, height: 181 })]
  assert.deepEqual(fillDisplayIds(sources, DISPLAYS).map(s => s.display_id), ['11', '22', '33'])
  // A 32:9 screen in a 320x200 box.
  const wide = [display(44, 'Odyssey G9', 5120, 1440)]
  assert.deepEqual(fillDisplayIds([screenSource(0, { width: 320, height: 90 })], wide).map(s => s.display_id), ['44'])
  // A portrait screen.
  const tall = [display(55, 'Portrait', 1080, 1920)]
  assert.deepEqual(fillDisplayIds([screenSource(0, { width: 113, height: 200 })], tall).map(s => s.display_id), ['55'])
  assert.deepEqual(fillDisplayIds([screenSource(0, { width: 320, height: 180 })], tall).map(s => s.display_id), [''])
})

test('a real display id is never overridden', () => {
  // All real: kept as they are, even where the order would say otherwise.
  const real = [screenSource(0, { width: 320, height: 200 }, '22'), screenSource(1, { width: 300, height: 200 }, '11'), screenSource(2, { width: 320, height: 180 }, '33')]
  assert.equal(fillDisplayIds(real, DISPLAYS), real)
  assert.deepEqual(real.map(s => s.display_id), ['22', '11', '33'])
  // Mixed real and empty: nothing is guessed.
  const mixed = [screenSource(0, { width: 320, height: 200 }, '11'), screenSource(1, { width: 300, height: 200 }), screenSource(2, { width: 320, height: 180 })]
  assert.equal(fillDisplayIds(mixed, DISPLAYS), mixed)
  assert.deepEqual(mixed.map(s => s.display_id), ['11', '', ''])
  rememberDisplays(fillDisplayIds(mixed, DISPLAYS))
  assert.equal(displayOf('screen:0:0'), '11')
  assert.equal(displayOf('screen:1:0'), undefined)
})

test('filling in does not change the input', () => {
  const sources = raw()
  const filled = fillDisplayIds(sources, DISPLAYS)
  assert.notEqual(filled, sources)
  assert.deepEqual(sources.map(s => s.display_id), ['', '', '', ''])
  assert.equal(filled[3], sources[3])
})
