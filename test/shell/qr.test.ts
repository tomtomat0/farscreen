import { test } from 'node:test'
import assert from 'node:assert/strict'
import { encodeQr, formatWord, qrSvgPath, reedSolomon, versionWord } from '../../src/shared/qr.ts'
import type { QrCode } from '../../src/shared/qr.ts'

// Published constants, so the tables are not only checked against our own decoder.
test('format and version words match the standard', () => {
  assert.deepEqual([0, 1, 2, 3, 4, 5, 6, 7].map(formatWord), [0x5412, 0x5125, 0x5e7c, 0x5b4b, 0x45f9, 0x40ce, 0x4f97, 0x4aa0])
  assert.deepEqual([7, 8, 9, 10].map(versionWord), [0x07c94, 0x085bc, 0x09a99, 0x0a4d3])
})

test('reed-solomon matches the well-known HELLO WORLD 1-M vector', () => {
  const data = [32, 91, 11, 120, 209, 114, 220, 77, 67, 64, 236, 17, 236, 17, 236, 17]
  assert.deepEqual([...reedSolomon(data, 10)], [196, 35, 39, 119, 235, 215, 231, 226, 93, 23])
})

// ---- independent decoder ----------------------------------------------------------------------
// Written from the reading side of the standard: own reserved-module map, own GF arithmetic, own tables
// (total codewords and blocks), reads format bits by coordinates listed most significant first.

const TOTAL = [26, 44, 70, 100, 134, 172, 196, 242, 292, 346]
const EC = [10, 16, 26, 18, 24, 16, 18, 22, 22, 26]
const BLOCKS = [1, 1, 1, 2, 2, 4, 4, 4, 5, 5]
const CENTRES = [[], [18], [22], [26], [30], [34], [22, 38], [24, 42], [26, 46], [28, 50]]

function mul(a: number, b: number): number {
  let r = 0
  for (; b; b >>= 1) {
    if (b & 1) r ^= a
    a <<= 1
    if (a & 256) a ^= 0x11d
  }
  return r
}

function isFunction(x: number, y: number, n: number, version: number): boolean {
  if (x === 6 || y === 6) return true
  if (x <= 8 && y <= 8) return true
  if (x >= n - 8 && y <= 8) return true
  if (x <= 8 && y >= n - 8) return true
  if (version >= 7 && ((x >= n - 11 && y <= 5) || (y >= n - 11 && x <= 5))) return true
  const cs = [6, ...CENTRES[version - 1]]
  for (const cx of cs) {
    for (const cy of cs) {
      const finder = (cx === 6 && cy === 6) || (cx === 6 && cy === cs[cs.length - 1]) || (cy === 6 && cx === cs[cs.length - 1])
      if (!finder && version > 1 && Math.abs(x - cx) <= 2 && Math.abs(y - cy) <= 2) return true
    }
  }
  return false
}

const MASKS: Array<(i: number, j: number) => boolean> = [
  (i, j) => (i + j) % 2 === 0,
  i => i % 2 === 0,
  (_i, j) => j % 3 === 0,
  (i, j) => (i + j) % 3 === 0,
  (i, j) => ((i >> 1) + Math.trunc(j / 3)) % 2 === 0,
  (i, j) => (i * j) % 6 === 0,
  (i, j) => (((i * j) % 2) + ((i * j) % 3)) % 2 === 0,
  (i, j) => (((i + j) % 2) + ((i * j) % 3)) % 2 === 0,
]

function decode(qr: QrCode): string {
  const n = qr.size
  const version = (n - 17) / 4
  const bit = (x: number, y: number): number => (qr.get(x, y) ? 1 : 0)
  const read = (coords: number[][]): number => coords.reduce((v, [x, y]) => (v << 1) | bit(x, y), 0)

  // Finder patterns: the 1:1:3:1:1 row through each centre.
  for (const [ox, oy] of [[0, 0], [n - 7, 0], [0, n - 7]]) {
    assert.equal(read([0, 1, 2, 3, 4, 5, 6].map(i => [ox + i, oy + 3])), 0b1011101)
    assert.equal(read([0, 1, 2, 3, 4, 5, 6].map(i => [ox + i, oy])), 0b1111111)
  }
  assert.equal(bit(8, n - 8), 1, 'dark module')

  // Bit 14 first. Copy 1: row 8 left to right, then column 8 upwards. Copy 2: column 8 from the bottom, then row 8 to the right.
  const copy1 = read([[0, 8], [1, 8], [2, 8], [3, 8], [4, 8], [5, 8], [7, 8], [8, 8], [8, 7], [8, 5], [8, 4], [8, 3], [8, 2], [8, 1], [8, 0]])
  const copy2 = read([
    ...[1, 2, 3, 4, 5, 6, 7].map(i => [8, n - i]),
    ...[8, 7, 6, 5, 4, 3, 2, 1].map(i => [n - i, 8]),
  ])
  assert.equal(copy1, copy2, 'both format copies agree')
  const format = copy1 ^ 0x5412
  assert.equal(format >> 13, 0, 'level M')
  const mask = (format >> 10) & 7

  if (version >= 7) {
    let a = 0
    let b = 0
    for (let i = 17; i >= 0; i--) {
      a = (a << 1) | bit(n - 11 + (i % 3), Math.trunc(i / 3))
      b = (b << 1) | bit(Math.trunc(i / 3), n - 11 + (i % 3))
    }
    assert.equal(a, b)
    assert.equal(a >> 12, version)
  }

  const bits: number[] = []
  let up = true
  for (let x = n - 1; x > 0; x -= 2) {
    if (x === 6) x--
    for (let s = 0; s < n; s++) {
      const y = up ? n - 1 - s : s
      for (const cx of [x, x - 1]) {
        if (!isFunction(cx, y, n, version)) bits.push(bit(cx, y) ^ (MASKS[mask](y, cx) ? 1 : 0))
      }
    }
    up = !up
  }
  const total = TOTAL[version - 1]
  assert.equal(bits.length >> 3, total, 'number of data modules')
  const words: number[] = []
  for (let i = 0; i < total; i++) words.push(parseInt(bits.slice(i * 8, i * 8 + 8).join(''), 2))

  const blocks = BLOCKS[version - 1]
  const ec = EC[version - 1]
  const dataTotal = total - ec * blocks
  const short = Math.trunc(dataTotal / blocks)
  const longs = dataTotal % blocks
  const lengths = Array.from({ length: blocks }, (_, i) => (i >= blocks - longs ? short + 1 : short))
  const data: number[][] = lengths.map(() => [])
  let p = 0
  for (let c = 0; c <= short; c++) for (let b = 0; b < blocks; b++) if (c < lengths[b]) data[b].push(words[p++])
  const full = data.map(d => d.slice())
  for (let c = 0; c < ec; c++) for (let b = 0; b < blocks; b++) full[b].push(words[p++])
  for (const block of full) {
    let root = 1
    for (let i = 0; i < ec; i++) {
      assert.equal(block.reduce((acc, w) => mul(acc, root) ^ w, 0), 0, 'syndrome is zero')
      root = mul(root, 2)
    }
  }

  const stream = data.flat().map(w => w.toString(2).padStart(8, '0')).join('')
  assert.equal(stream.slice(0, 4), '0100')
  const countBits = version < 10 ? 8 : 16
  const count = parseInt(stream.slice(4, 4 + countBits), 2)
  const out = new Uint8Array(count)
  for (let i = 0; i < count; i++) out[i] = parseInt(stream.slice(4 + countBits + i * 8, 12 + countBits + i * 8), 2)
  return new TextDecoder().decode(out)
}

test('every version and mask decodes back', () => {
  const capacity = [14, 26, 42, 62, 84, 106, 122, 152, 180, 213]
  capacity.forEach((cap, i) => {
    const low = i === 0 ? 1 : capacity[i - 1] + 1
    for (const length of [low, Math.trunc((low + cap) / 2), cap]) {
      const text = Array.from({ length }, (_, k) => String.fromCharCode(33 + ((k * 7 + length) % 90))).join('')
      for (let mask = 0; mask < 8; mask++) {
        const qr = encodeQr(text, mask)
        assert.equal(qr.version, i + 1)
        assert.equal(qr.mask, mask)
        assert.equal(decode(qr), text)
      }
    }
  })
})

test('realistic addresses, UTF-8 and limits', () => {
  for (const text of ['http://192.168.1.23:4747/', 'http://192.168.100.200:49152/remote?k=3mJ0yV9cQb7eXw2LrT5uZA', 'Wohnzimmer für Opa']) {
    assert.equal(decode(encodeQr(text)), text)
  }
  assert.equal(decode(encodeQr('')), '')
  assert.throws(() => encodeQr('x'.repeat(214)), RangeError)
})

test('svg path covers exactly the dark modules', () => {
  const qr = encodeQr('http://10.0.0.2:4747/')
  let dark = 0
  for (let y = 0; y < qr.size; y++) for (let x = 0; x < qr.size; x++) if (qr.get(x, y)) dark++
  const widths = [...qrSvgPath(qr).matchAll(/h(\d+)v1/g)].reduce((n, m) => n + Number(m[1]), 0)
  assert.equal(widths, dark)
})
