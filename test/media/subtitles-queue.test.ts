import { test } from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { decodeSubtitle, findSidecars, shiftVtt, toVtt, uniqueLabels } from '../../src/main/media/subtitles.ts'
import { PlayOrder } from '../../src/main/media/queue.ts'

const SRT = '﻿1\r\n00:00:01,500 --> 00:00:03,000\r\n<font color="red">Hello</font> & <i>welcome</i>\r\n{\\an8}up top\r\n\r\n2\r\n00:01:00,25 --> 00:01:02,000\r\nSecond\r\n\r\n3\r\nbroken --> line\r\nno\r\n'

test('SubRip becomes WebVTT: dots, tags, escaping, BOM', () => {
  const vtt = toVtt(Buffer.from(SRT, 'utf8'), 'srt')
  assert.equal(vtt, 'WEBVTT\n\n00:00:01.500 --> 00:00:03.000\nHello &amp; <i>welcome</i>\nup top\n\n00:01:00.250 --> 00:01:02.000\nSecond\n')
})

test('ASS dialogue lines with commas, overrides and line breaks', () => {
  const ass = [
    '[Script Info]', 'Title: x', '', '[V4+ Styles]', 'Format: Name, Fontname', 'Style: Default,Arial', '',
    '[Events]', 'Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text',
    'Dialogue: 0,0:00:05.10,0:00:07.00,Default,,0,0,0,,{\\i1}Well,{\\i0} hello\\Nthere',
    'Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,not shown',
    'Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,first',
  ].join('\n')
  assert.equal(toVtt(Buffer.from(ass), 'ass'), 'WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nfirst\n\n00:00:05.100 --> 00:00:07.000\nWell, hello\nthere\n')
})

test('shifting for converted streams drops past cues and keeps cue settings', () => {
  const vtt = 'WEBVTT\n\nSTYLE\n::cue {}\n\n00:10.000 --> 00:12.000 line:0\nA\n\n00:00:30.000 --> 00:00:31.000\nB\n'
  assert.equal(shiftVtt(vtt, 11), 'WEBVTT\n\n00:00:00.000 --> 00:00:01.000 line:0\nA\n\n00:00:19.000 --> 00:00:20.000\nB\n')
  assert.equal(shiftVtt(vtt, 0), vtt)
  assert.equal(toVtt(Buffer.from(SRT), 'srt', 100), 'WEBVTT\n')
})

test('text decoding: UTF-16 BOMs and Windows-1252 fallback', () => {
  assert.equal(decodeSubtitle(Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from('Grüße', 'utf16le')])), 'Grüße')
  assert.equal(decodeSubtitle(Buffer.from([0x47, 0x72, 0xfc, 0xdf, 0x65])), 'Grüße')
})

test('sidecar discovery: same base name, language codes, forced, unique labels', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'farscreen-subs-'))
  try {
    for (const name of ['Movie.mkv', 'Movie.srt', 'Movie.en.srt', 'Movie.EN.forced.srt', 'Movie.de.ass', 'Movie.director.vtt', 'Movie2.srt', 'Movie.en.srt.bak', 'Other.srt']) {
      writeFileSync(join(dir, name), name.endsWith('.mkv') ? 'x' : '1\n00:00:01,000 --> 00:00:02,000\nx\n')
    }
    writeFileSync(join(dir, 'Movie.fr.srt'), '') // empty files are skipped
    const found = await findSidecars(join(dir, 'Movie.mkv'))
    assert.deepEqual(found.map(s => [s.label, s.language ?? null, s.format]), [
      ['Subtitles', null, 'srt'],
      ['German', 'de', 'ass'],
      ['English', 'en', 'srt'],
      ['director', null, 'vtt'],
      ['English (forced)', 'en', 'srt'],
    ])
    assert.deepEqual(uniqueLabels([{ label: 'English', language: 'en' }, { label: 'English', language: 'en' }]).map(t => t.label), ['English', 'English (2)'])
    assert.deepEqual(await findSidecars(join(dir, 'missing', 'x.mkv')), [])
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test('play order: repeat modes, ends of the queue, manual skip in repeat one', () => {
  const o = new PlayOrder()
  o.add(['a', 'b', 'c'])
  assert.equal(o.next(false), 'a')
  o.setCurrent('a')
  assert.equal(o.next(false), 'b')
  assert.equal(o.previous(), null)
  o.setCurrent('c')
  assert.equal(o.next(false), null)
  o.repeat = 'all'
  assert.equal(o.next(false), 'a')
  assert.equal(o.previous(), 'b')
  o.setCurrent('a')
  assert.equal(o.previous(), 'c')
  o.repeat = 'one'
  assert.equal(o.next(false), 'a')
  assert.equal(o.next(true), 'b')
  o.setCurrent('c')
  assert.equal(o.next(true), 'a')
  o.repeat = 'off'
  // Unplayable items are skipped.
  o.setCurrent('a')
  assert.equal(o.next(false, id => id !== 'b'), 'c')
})

test('play order: removing the current item continues after it; move', () => {
  const o = new PlayOrder()
  o.add(['a', 'b', 'c', 'd'])
  o.setCurrent('b')
  o.remove('b')
  assert.equal(o.current, null)
  assert.equal(o.next(true), 'c')
  assert.equal(o.previous(), 'a')
  o.remove('c') // the item "next" would have continued with
  assert.equal(o.next(true), 'd')
  o.setCurrent('d')
  o.remove('d')
  assert.equal(o.next(true), null)
  assert.equal(o.previous(), 'a')
  o.repeat = 'all'
  assert.equal(o.next(true), 'a')
  o.add(['x', 'y'])
  assert.equal(o.move('y', 0), true)
  assert.deepEqual(o.ids, ['y', 'a', 'x'])
  assert.equal(o.move('y', 99), true)
  assert.deepEqual(o.ids, ['a', 'x', 'y'])
  assert.equal(o.move('nope', 1), false)
  o.clear()
  assert.equal(o.next(true), null)
})

test('play order: shuffle is stable, starts with the current item and places new items later', () => {
  let seed = 7
  const o = new PlayOrder(max => (seed = (seed * 31 + 11) % 1009) % max)
  const ids = Array.from({ length: 12 }, (_, i) => `i${i}`)
  o.add(ids)
  o.setCurrent('i5')
  o.setShuffle(true)
  const order = o.order()
  assert.equal(order[0], 'i5')
  assert.deepEqual([...order].sort(), [...ids].sort())
  assert.notDeepEqual(order, ids)
  // Walk the whole order: every item exactly once, then the end.
  const seen = ['i5']
  for (let id = o.next(false); id; id = o.next(false)) {
    seen.push(id)
    o.setCurrent(id)
  }
  assert.deepEqual(seen, order)
  o.repeat = 'all'
  assert.equal(o.next(false), order[0]) // same order again
  o.setCurrent(order[3]!)
  o.add(['new'])
  assert.ok(o.order().indexOf('new') > 3)
  o.setShuffle(false)
  assert.deepEqual(o.order(), [...ids, 'new'])
})
