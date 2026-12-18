/*
 * FairPlay SAP primitives: the modified MD5 compression, the proprietary SAP hash and the
 * FairPlay message block cipher (AES rounds with custom round keys).
 *
 * Ported from doubletake (https://github.com/omarroth/doubletake), internal/airplay/
 * fairplay_md5.go, fairplay_sap.go and fairplay_message.go, by the doubletake authors, licensed
 * LGPL-3.0-or-later; conveyed here under GPL-3.0-or-later as part of Farscreen. See
 * THIRD_PARTY_NOTICES.md. Go's byte arithmetic wraps; every expression below masks to 8 or 32 bits
 * and follows Go's operator precedence explicitly (Go: `* / % << >> & &^` bind tighter than
 * `+ - | ^`, which differs from JavaScript).
 */

// -- modified MD5 -------------------------------------------------------------------------------

export const SWAP_MUTATION = 0
export const CYCLE_MUTATION = 1
export const KDF_MUTATION = 2
export type Mutation = 0 | 1 | 2

const MD5_SHIFT = [
  7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
  5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
  4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
  6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
]

const MD5_K = [
  0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
  0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
  0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
  0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
  0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
  0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
  0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
  0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
]

const rotl32 = (x: number, n: number): number => ((x << n) | (x >>> (32 - n))) >>> 0

/** Standard MD5 rounds, but big-endian message words and a schedule mutation after round 31. */
export function md5Compress(state: readonly number[], block: Uint8Array, mutation: Mutation): number[] {
  const message = new Array<number>(16)
  for (let i = 0; i < 16; i++) {
    const o = i * 4
    message[i] = ((block[o] << 24) | (block[o + 1] << 16) | (block[o + 2] << 8) | block[o + 3]) >>> 0
  }
  let a = state[0], b = state[1], c = state[2], d = state[3]
  for (let round = 0; round < 64; round++) {
    let f: number
    let word: number
    if (round < 16) {
      f = (b & c) | (~b & d)
      word = round
    } else if (round < 32) {
      f = (d & b) | (~d & c)
      word = (5 * round + 1) & 15
    } else if (round < 48) {
      f = b ^ c ^ d
      word = (3 * round + 5) & 15
    } else {
      f = c ^ (b | ~d)
      word = (7 * round) & 15
    }
    const sum = (a + (f >>> 0) + MD5_K[round] + message[word]) >>> 0
    const nb = (b + rotl32(sum, MD5_SHIFT[round])) >>> 0
    a = d
    d = c
    c = b
    b = nb
    if (round === 31) mutate(message, a, b, c, d, mutation)
  }
  return [(state[0] + a) >>> 0, (state[1] + b) >>> 0, (state[2] + c) >>> 0, (state[3] + d) >>> 0]
}

function mutate(m: number[], a: number, b: number, c: number, d: number, mutation: Mutation): void {
  const swap = (i: number, j: number): void => {
    const t = m[i]
    m[i] = m[j]
    m[j] = t
  }
  if (mutation === KDF_MUTATION) {
    swap(a & 15, b & 15)
    swap(c & 15, d & 15)
    for (let shift = 4; shift <= 12; shift += 4) swap((a >>> shift) & 15, (b >>> shift) & 15)
    return
  }
  const indices = [a & 15, b & 15, c & 15, d & 15, (a >>> 4) & 15, (b >>> 4) & 15, (c >>> 4) & 15, (d >>> 4) & 15]
  if (mutation === SWAP_MUTATION) {
    for (let i = 0; i < indices.length; i++) swap(i, indices[i])
    return
  }
  const first = m[indices[0]]
  for (let i = 0; i < indices.length - 1; i++) m[indices[i]] = m[indices[i + 1]]
  m[indices[indices.length - 1]] = first
}

export function wordsFromLE(bytes: Uint8Array): number[] {
  const out: number[] = []
  for (let i = 0; i < 4; i++) {
    const o = i * 4
    out.push(((bytes[o + 3] << 24) | (bytes[o + 2] << 16) | (bytes[o + 1] << 8) | bytes[o]) >>> 0)
  }
  return out
}

export function wordsToBE(words: readonly number[]): Uint8Array {
  const out = new Uint8Array(words.length * 4)
  words.forEach((w, i) => {
    out[i * 4] = w >>> 24
    out[i * 4 + 1] = (w >>> 16) & 0xff
    out[i * 4 + 2] = (w >>> 8) & 0xff
    out[i * 4 + 3] = w & 0xff
  })
  return out
}

export const readLE32 = (b: Uint8Array, o: number): number => ((b[o + 3] << 24) | (b[o + 2] << 16) | (b[o + 1] << 8) | b[o]) >>> 0

// -- SAP hash -----------------------------------------------------------------------------------

const SAP_SEED = [0xed, 0x25, 0xd1, 0xbb, 0xbc, 0x27, 0x9f, 0x02, 0xa2, 0xa9, 0x11, 0x00, 0x0c, 0xb3, 0x52, 0xc0, 0xbd, 0xe3, 0x1b, 0x49, 0xc7]
const SAP_HASH0 = [0x96, 0x5f, 0xc6, 0x53, 0xf8, 0x46, 0xcc, 0x18, 0xdf, 0xbe, 0xb2, 0xf8, 0x38, 0x62, 0xec, 0x22, 0x93, 0xd1, 0x20, 0x8f]
const SAP_MATRIX0 = [
  0x43, 0x54, 0x62, 0x7a, 0x18, 0xc3, 0xd6, 0xb3, 0x9a, 0x56, 0xf6, 0x1c, 0x14, 0x3f, 0x0c, 0x1d, 0x3b, 0x36, 0x83, 0xb1,
  0x39, 0x51, 0x4a, 0xaa, 0x09, 0x3e, 0xfe, 0x44, 0xaf, 0xde, 0xc3, 0x20, 0x9d, 0x42, 0xb8,
]

const B = (x: number): number => x & 0xff
/** bits.RotateLeft8: rotation by count mod 8. */
const rotl8 = (x: number, count: number): number => {
  const k = count & 7
  return B((x << k) | (x >>> (8 - k)))
}
const rotateOrZero = (input: number, count: number): number => (B(count) === 0 ? 0 : rotl8(input, B(count)))
function wideSeed(input: number, count: number): number {
  if (count === 0) return SAP_SEED[0]
  const right = 8 - count < 0 ? 0 : input >> (8 - count) // Go: an over-wide byte shift yields 0
  return SAP_SEED[((input << count) | right) % SAP_SEED.length]
}
const majority = (a: number, b: number, c: number): number => B(a ^ ((a ^ b) & (a ^ c)))
const selectBits = (mask: number, ifSet: number, ifClear: number): number => B(ifClear ^ ((ifSet ^ ifClear) & mask))
const square = (v: number): number => B(v * v)
const cube = (v: number): number => B(v * v * v)
const neg = (v: number): number => B(-v)
const not = (v: number): number => B(~v)
const div = (a: number, b: number): number => Math.floor(B(a) / b)

/** FairPlay's proprietary SAP hash of one 64-byte block. Not a standard cryptographic hash. */
export function sapHash(block: Uint8Array): Uint8Array {
  const hash = SAP_HASH0.slice()
  const matrix = SAP_MATRIX0.slice()
  const aux = new Array<number>(10).fill(0)
  const work = new Array<number>(210)
  for (let i = 0; i < 210; i++) work[i] = block[(i & 63) ^ 3]
  for (let i = 0; i < 840; i++) {
    const x = work[((i - 155) >>> 0) % 210]
    const y = work[((i - 57) >>> 0) % 210]
    const z = work[((i - 13) >>> 0) % 210]
    const w = work[i % 210]
    work[i % 210] = B(rotl8(y, 5) + (rotl8(z, 3) ^ w) - rotl8(x, 7))
  }
  nonlinearCircuit(hash, matrix, aux, work)
  const out = new Uint8Array(16)
  out.set(aux.slice(0, 3), 0)
  out.set(aux.slice(3), 4)
  for (let i = 0; i < 16; i++) out[i] = B(out[i] + 0xe1)
  out[3] = 0x3d
  out[11] = 0x3c
  out[10] ^= aux[3] ^ 133
  for (let i = 0; i < 210; i++) {
    let value = work[i]
    if (i < matrix.length) value ^= matrix[i]
    if (i < hash.length) value ^= hash[i]
    out[i & 15] ^= value
  }
  for (let i = 0; i < 256; i++) {
    out[i & 15] ^= rotl8(out[(i - 7) & 15], 1) ^ rotl8(out[(i - 5) & 15], 6) ^ rotl8(out[(i - 1) & 15], 5)
  }
  return out
}

// Statement-by-statement translation of doubletake's nonlinearCircuit. Each Go byte expression is
// parenthesised as Go evaluates it; B() applies byte wrap-around where Go would.
function nonlinearCircuit(hash: number[], matrix: number[], aux: number[], work: number[]): void {
  const hi = (i: number): number => hash[B(i) % 20]
  const si = (i: number): number => SAP_SEED[B(i) % 21]
  const h = (i: number): number => hi(work[i])
  const m = (i: number): number => matrix[work[i] % 35]
  const s = (i: number): number => si(work[i])
  const ma = (i: number): number => matrix[aux[i] % 35]

  matrix[12] = B(0x14 + (selectBits(92, work[64], div(work[99], 3)) & wideSeed(s(206), 4)))
  work[4] = B(2 * square(div(work[99], 5)))
  work[153] = B(work[153] ^ B(square(m(203)) * work[190]))
  hash[3] = B(0x13 ^ ((s(205) >> 1) & 0x10))
  work[33] = B(work[33] - (s(36) & ~9))
  aux[5] = B(((m(67) & ~2) | 1 | ((h(181) >> 6) & 2) | (hash[3] & 0x10)) - 15)
  matrix[12] = 0x07
  work[2] = B(work[2] - 64)
  hash[19] = s(58)
  aux[4] = B(92 - m(32))
  aux[9] = B(m(15) + 0x9e)
  work[34] = B(work[34] + div(si(aux[9]), 5))
  hash[19] = B(hash[19] + (0xe6 ^ ((hi(aux[9]) >> 1) & 0x66)))
  work[15] = B(work[15] ^ B(B(3 * rotateOrZero(work[72], neg(s(190)) & 7)) - B(9 * s(126))))
  hash[15] = B(hash[15] ^ cube(m(181)))
  matrix[4] = B(matrix[4] ^ div(work[202], 3))
  matrix[1] = B(matrix[1] + cube(majority(B(92 - hi(aux[4])), not(work[105]), 0xc6)))
  hash[19] = B(hash[19] ^ B(Math.trunc(((224 | (s(92) & 27)) * m(41)) / 3)))
  work[140] = B(work[140] + rotateOrZero(92, neg(work[5]) & 7))
  matrix[12] = B(matrix[12] + majority(not(work[4]) ^ m(12), work[182], 192))
  work[36] = B(work[36] + 125)
  work[124] = rotl8(majority(majority(work[138], hash[15], 74), h(43), 95), 4)
  const auxHash = hi(aux[9])
  aux[1] = B(0x4c & ~(auxHash & B(s(68) << 1)))
  aux[2] = B(222 - majority(B((work[177] + s(79)) >> 1), B(Math.trunc((3 * work[148]) / 5)), matrix[1]))
  matrix[16] = B(matrix[16] + B(((ma(4) & ~0x60) | auxHash | 8) - (rotl8(work[33], 2) | 128)))
  hash[14] = B(hash[14] ^ ma(2))
  work[19] = B(
    work[19] +
      majority(
        rotateOrZero(si(h(201)), B(m(112) << 1) & 6),
        div((h(208) & ~0x7c) | (h(164) & 0x7c), 5),
        37,
      ),
  )
  matrix[8] = B(rotateOrZero(140, neg(square(s(45))) & 7) ^ aux[4])
  work[190] = 56
  work[53] = not(div(h(83) | 204, 5))
  hash[13] = B(hash[13] + h(41))
  hash[10] = div(majority(ma(4), work[2], aux[2]), 15)
  aux[3] = B(92 - square(0x28 | (ma(1) & (0x12 | (s(2) & 4)))))
  const seedBits = si(aux[4])
  matrix[13] = B(matrix[13] ^ seedBits)
  aux[6] = B(92 + square(majority(B(m(179) - 38), aux[2], 177)))
  const expansionBits = majority(B(aux[3] + (aux[4] & 74)), not(seedBits), 121)
  work[47] = B(work[47] ^ B(m(89) + majority(expansionBits ^ 0xa6, aux[4], 4)))
  aux[7] = B(div(seedBits, 3) - ma(9) - (0x14 | (work[151] & ((aux[4] & 0x88) | 0x62)) | (aux[4] & 0x22)))
  const expandedSelector = B(expansionBits ^ ((aux[4] & 0xca) >> 1) ^ 75)
  aux[9] = B(aux[9] + (0x80 | (majority(aux[7], work[151], 0x20) & 0x64) | (seedBits & 0x44) | (ma(9) & 0x1b)))
  matrix[33] = B(matrix[33] ^ work[26])
  matrix[30] = B(B(div(aux[9], 3) - ((aux[4] & ~8) | 0x13)) ^ h(122))
  work[22] = B((m(90) & 0x1b) | 0x44)
  let wide = selectBits(71, matrix[expandedSelector % 35], si(aux[5]))
  matrix[18] = B(matrix[18] + B(Math.floor((wide * wide * wide) / 2)))
  matrix[5] = B(matrix[5] - s(92))
  matrix[18] = B(
    matrix[18] ^
      B(selectBits(aux[3], ma(3), selectBits(16, m(183), work[41])) * selectBits(expandedSelector, h(59), work[17])),
  )
  matrix[22] = B(
    majority(
      selectBits(hash[14] | 28, (work[7] & 28) | 0x82, h(93)),
      rotateOrZero(ma(4), rotateOrZero(work[11], neg(m(28)) & 7) & 7),
      matrix[33],
    ) + 74,
  )
  hash[15] = B(hash[15] - majority(majority(aux[3], aux[4], 214), si(h(39) ^ 217), aux[6]))

  const hash9 = hi(aux[9])
  const indexedHash = hi(
    B(div(aux[4], 3) - (aux[9] | work[22])) ^
      aux[6] ^
      (((m(57) | hash9) & (0x52 | (aux[9] & 0x0d))) | (((m(57) & hash9) | aux[9]) & 0x20)),
  )
  aux[6] = square(square(h(99))) | ma(9)
  aux[1] = B(
    aux[1] +
      B(
        rotateOrZero(h(151) | s(202), h(50) & 7) +
          majority(
            h(4),
            B(Math.trunc((selectBits(matrix[16], indexedHash, m(138)) + selectBits(17, work[33], s(39))) / 5)),
            147,
          ),
      ),
  )
  aux[0] = selectBits(hash[10] & 7, ma(6) & h(209), selectBits(0x47, rotateOrZero(s(127), ma(6) & 7), B(si(ma(5)) << 1)))
  const selectedSquare = selectBits(198, square(m(14)), h(145) ^ aux[0])
  const seed9 = si(aux[9])
  const hash3 = hi(aux[3])
  matrix[2] = B(matrix[2] + ((B(hash3 << 1) & ((work[25] & 0x96) | (seed9 & 8))) | (seed9 & 0x40)))
  matrix[14] = B(matrix[14] - selectBits(34, work[97], ma(3) & (aux[0] ^ m(100))))
  work[23] = B(work[23] ^ B(majority(majority(s(17), hash3, aux[0]), div(work[50], 3), 0x76) << 1))
  hash[17] = 115
  hash[13] = ((majority(hi(aux[7]), work[10], 82) >> 1) & 0x68) | (h(39) & 0x17)
  matrix[33] = B(matrix[33] - (work[113] & 9))
  matrix[28] = B(matrix[28] - ((aux[3] & ~0x20) | ((work[110] >> 1) & 0x20)))
  work[95] = si(aux[3])
  hash[15] = majority(B(work[95] - 48), not(work[184]), 189) & cube(majority(aux[7], si(aux[1]), 0xaa))
  matrix[22] = B(matrix[22] + work[183])
  aux[4] = B(aux[4] ^ B(3 * s(1)))
  aux[5] = B(aux[5] + B(B(B(198 * majority(s(178), ma(1), 209)) * h(13)) * (s(26) >> 1)))
  aux[8] = selectBits(10, ma(3), ma(9))
  matrix[18] = B(matrix[18] - selectBits(hash[15], div(aux[5], 15), cube(hi(aux[6]) | 81)))
  aux[1] = B(aux[1] + B(div(si(hi(aux[1])), 3) - h(160)))
  hash[16] = B(147 - majority(aux[0], majority(s(69), work[172], B(aux[2] - selectedSquare + 77)), 0xc2 | (aux[0] & 5)))
  hash[3] = B(hash[3] - wideSeed(majority(s(155), work[105], 141), majority(s(168), h(29), 6) & 7))
  work[5] = B(rotateOrZero(0x38, neg(div(h(61), 5)) & 7) ^ div(not(ma(8)), 5))
  work[198] = B(work[198] + work[3])
  wide = 162 | ma(9)
  work[164] = B(work[164] + B(Math.floor((wide * wide) / 5)))
  aux[2] = majority(rotateOrZero(139, neg(aux[5]) & 6), hi(aux[3]), 12) | selectBits(95, cube(seed9), hi(aux[7]))
  matrix[12] = B(matrix[12] + div(16 | ((work[103] | 60) & (aux[2] | (work[103] & 32))), 3))
  work[143] = B(
    work[143] -
      (0x12 |
        (selectBits(aux[9], selectBits(matrix[8], work[35], aux[7]), div(aux[8], 3)) & (0x4d | ((work[172] >> 1) & 0x20)))),
  )
  matrix[29] = 162
  hash[15] = B(hash[15] + majority(m(149) ^ square(work[43]), selectBits(95, h(125), si(aux[1])) >> 1, 115))
  aux[9] = B(aux[9] - hi(aux[7]))
  hash[7] = B(hash[7] - square(rotateOrZero(ma(5), B(neg(m(17)) * (m(17) & 1)))))
  matrix[8] = B(matrix[8] + B(cube(s(202)) - work[184]))
  hash[16] = B(m(102) << 1) & 0x84
  aux[6] = B(aux[6] ^ (si(aux[7]) >> 1))
  hash[7] = B(hash[7] - B(h(191) - selectBits(177, si(si(aux[1])), B(s(80) << 1))))
  hash[6] = h(119)
  hash[12] = (hi(aux[8]) ^ B(m(71) + m(15))) & majority((work[118] & ~0x2c) | 2, square(hi(aux[9])), 27)
  const digestIndex = div(selectBits(0xa9, B(s(57) * 231), majority(work[32], ma(1), 23)), 5)
  const seedSample = si(aux[6])
  aux[5] = B(
    majority(
      (seedSample & 0x1c) | (h(82) & 0xa2) | (si(digestIndex) & 0x41),
      majority(cube(hi(aux[7])), work[82], 92),
      192,
    ) ^ digestIndex,
  )
  matrix[25] = B(
    matrix[25] ^ B(B(B(2 * hi(aux[9])) * work[5]) - (rotateOrZero(aux[4], seedSample & 7) & B(aux[3] + 110))),
  )
}

// -- FairPlay message cipher --------------------------------------------------------------------

const INV_SBOX = Uint8Array.from(
  ('52096ad53036a538bf40a39e81f3d7fb7ce339829b2fff87348e4344c4dee9cb547b9432a6c2233dee4c950b42fac34e' +
    '082ea16628d924b2765ba2496d8bd12572f8f66486689816d4a45ccc5d65b6926c704850fdedb9da5e154657a78d9d84' +
    '90d8ab008cbcd30af7e45805b8b34506d02c1e8fca3f0f02c1afbd0301138a6b3a9111414f67dcea97f2cfcef0b4e673' +
    '96ac7422e7ad3585e2f937e81c75df6e47f11a711d29c5896fb7620eaa18be1bfc563e4bc6d279209adbc0fe78cd5af4' +
    '1fdda8338807c731b11210592780ec5f60517fa919b54a0d2de57a9f93c99cefa0e03b4dae2af5b0c8ebbb3c83539961' +
    '172b047eba77d626e169146355210c7d').match(/../g)!,
  b => parseInt(b, 16),
)
const SBOX = (() => {
  const t = new Uint8Array(256)
  INV_SBOX.forEach((plain, enc) => (t[plain] = enc))
  return t
})()

const hexBytes = (text: string): Uint8Array => Uint8Array.from(text.match(/../g)!, b => parseInt(b, 16))

const MESSAGE_IV = [
  hexBytes('5752f1b7549d8f870c10485a6088cadb'),
  hexBytes('df7b1563f005587752a90402b9a39295'),
  hexBytes('68b54611fb04de676c968efb8c9db0c9'),
  hexBytes('27078b2123361e7adc9d0b115354690d'),
]
const ROUND_KEY0 = hexBytes('d30dfdb563def72b012ead72884dca25')
const ROUND_KEY10 = hexBytes('cd5ecf47e9af289b51188f68d085eb69')
const MIDDLE_KEYS = [
  [
    '6af008a6ae5118268acccb4357d1e711', 'c6b579e0dfce8114d41d91c868513be3', 'bafc24065ebc9cf6131652de75afd0de',
    '81a8b516836ee6493cccc125db99e0ec', '781b6ceb300cfe8f3c0c54c92dc7e2a3', '594cc871ad4a3dd851a884b0ed048f5c',
    'afea245eae1f2de557bb511b17ddcc3d', '8e7a945569c09856533872ca6a3a00de', 'f3ca31810cb6201b24b5c7e4ee108bc0',
  ],
  [
    '1b9018bea49613e86ab413627c84a766', 'c94c1dc55c8bbb04a940f640f420eba5', 'd5664239df63981372b7a8b2360b160b',
    '462cd7af87b8005a47157e32644557cf', 'f0c0ac26f01988a8573d39e298f97f6a', '9407abf947788ceada25ee558333edb6',
    '3f820f9ed823ce2f7722c4bab1d2e335', '71fca0ff354f8991109961878bfa7cfb', '566c98381eedcfe7954f7213f61fc87e',
  ],
  [
    '2ab2ebe11496a9655dd1b28a9910ee30', '9cbc01d64fa41ca1f705a0ef7fb47934', '08f02908920c5b348d32d3470b07705b',
    '8735404470486fa4a42b04fbfde11e3c', 'd8eba4780f69653dfc7d2b4fbfb1ac68', 'a74a7a6696be42e1b884e1acff1311a4',
    'cc7a007cd8a3f330d3f17ba3437d52cd', '1edeff958a6254b20114cfddc02a48f8', '3a36f4e069e1907b2c8c779be7336c09',
  ],
  [
    'f6a223b4f01d8a7927a7c965de554de0', '0cd1515d43246c87fc2f494364a4cfbc', 'd66e3bdd6c7f1b811f90291984b5eaee',
    '530d7ae85b3040569f13130f18fbb1e5', '0784c47a9fe10f3d5ea5432ecdd9f585', 'b9b0368eb7d134d90ebd1b94b255a4fb',
    'b2a4352534066fdec1ce38db3d8c3b85', '0b317a942520622d89578e9fe5a13fc3', 'bdf569e6befc1d2fc08baf733f1d176a',
  ],
].map(mode => mode.map(hexBytes))

export const MODE_COUNT = MESSAGE_IV.length

function xorKey(state: Uint8Array, key: Uint8Array): void {
  for (let i = 0; i < 16; i++) state[i] ^= key[i]
}

function shiftRows(state: Uint8Array, inverse: boolean): void {
  const prev = state.slice()
  for (let row = 0; row < 4; row++) {
    for (let col = 0; col < 4; col++) {
      const from = inverse ? (col - row + 4) & 3 : (col + row) & 3
      state[4 * col + row] = prev[4 * from + row]
    }
  }
}

function gmul(a: number, b: number): number {
  let p = 0
  while (b !== 0) {
    if (b & 1) p ^= a
    const high = a & 0x80
    a = (a << 1) & 0xff
    if (high) a ^= 0x1b
    b >>= 1
  }
  return p
}

function mixColumns(state: Uint8Array, inverse: boolean): void {
  for (let col = 0; col < 4; col++) {
    const o = col * 4
    const a = state[o], b = state[o + 1], c = state[o + 2], d = state[o + 3]
    if (inverse) {
      state[o] = gmul(a, 14) ^ gmul(b, 11) ^ gmul(c, 13) ^ gmul(d, 9)
      state[o + 1] = gmul(a, 9) ^ gmul(b, 14) ^ gmul(c, 11) ^ gmul(d, 13)
      state[o + 2] = gmul(a, 13) ^ gmul(b, 9) ^ gmul(c, 14) ^ gmul(d, 11)
      state[o + 3] = gmul(a, 11) ^ gmul(b, 13) ^ gmul(c, 9) ^ gmul(d, 14)
    } else {
      state[o] = gmul(a, 2) ^ gmul(b, 3) ^ c ^ d
      state[o + 1] = a ^ gmul(b, 2) ^ gmul(c, 3) ^ d
      state[o + 2] = a ^ b ^ gmul(c, 2) ^ gmul(d, 3)
      state[o + 3] = gmul(a, 3) ^ b ^ c ^ gmul(d, 2)
    }
  }
}

function decryptBlock(state: Uint8Array, mode: number): void {
  xorKey(state, ROUND_KEY10)
  for (let round = 9; round > 0; round--) {
    shiftRows(state, true)
    for (let i = 0; i < 16; i++) state[i] = INV_SBOX[state[i]]
    xorKey(state, MIDDLE_KEYS[mode][round - 1])
    mixColumns(state, true)
  }
  shiftRows(state, true)
  for (let i = 0; i < 16; i++) state[i] = INV_SBOX[state[i]]
  xorKey(state, ROUND_KEY0)
}

function encryptBlock(state: Uint8Array, mode: number): void {
  xorKey(state, ROUND_KEY0)
  for (let i = 0; i < 16; i++) state[i] = SBOX[state[i]]
  shiftRows(state, false)
  for (let round = 0; round < 9; round++) {
    mixColumns(state, false)
    xorKey(state, MIDDLE_KEYS[mode][round])
    for (let i = 0; i < 16; i++) state[i] = SBOX[state[i]]
    shiftRows(state, false)
  }
  xorKey(state, ROUND_KEY10)
}

/** Decrypts the 128-byte SAP body at message[16:144] (mode at message[12]); CBC with a per-mode IV. */
export function decryptMessage(message: Uint8Array): Uint8Array {
  const mode = message[12]
  if (mode >= MODE_COUNT) throw new Error(`unsupported FairPlay mode ${mode}`)
  const plain = new Uint8Array(128)
  for (let block = 0; block < 8; block++) {
    const start = 16 + block * 16
    // A copy: Buffer.slice() would be a view, and decryptBlock works in place.
    const state = new Uint8Array(message.subarray(start, start + 16))
    decryptBlock(state, mode)
    const chain = block > 0 ? message.subarray(start - 16, start) : MESSAGE_IV[mode]
    for (let i = 0; i < 16; i++) plain[block * 16 + i] = state[i] ^ chain[i]
  }
  return plain
}

export function encryptMessage(mode: number, plain: Uint8Array): Uint8Array {
  if (mode >= MODE_COUNT) throw new Error(`unsupported FairPlay mode ${mode}`)
  if (plain.length !== 128) throw new Error('FairPlay message body must be 128 bytes')
  const out = new Uint8Array(128)
  let chain: Uint8Array = MESSAGE_IV[mode]
  for (let block = 0; block < 8; block++) {
    const start = block * 16
    const state = new Uint8Array(16)
    for (let i = 0; i < 16; i++) state[i] = plain[start + i] ^ chain[i]
    encryptBlock(state, mode)
    out.set(state, start)
    chain = out.subarray(start, start + 16)
  }
  return out
}
