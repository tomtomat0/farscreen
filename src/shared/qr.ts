/**
 * Small QR code encoder: byte mode (UTF-8), versions 1-10, error correction level M.
 * That holds up to 213 bytes, plenty for the URLs we show. No dependencies, no DOM.
 */

export interface QrCode {
  version: number
  /** Modules per side, quiet zone not included. */
  size: number
  mask: number
  /** True when the module at column x, row y is dark. False outside the symbol. */
  get(x: number, y: number): boolean
}

interface VersionInfo {
  /** Error correction codewords per block. */
  ec: number
  /** Data codewords of every block, short blocks first. */
  blocks: number[]
  /** Alignment pattern centres. */
  align: number[]
}

const rep = (count: number, value: number): number[] => new Array<number>(count).fill(value)

/** ISO/IEC 18004 tables for level M; index = version - 1. */
const VERSIONS: VersionInfo[] = [
  { ec: 10, blocks: [16], align: [] },
  { ec: 16, blocks: [28], align: [6, 18] },
  { ec: 26, blocks: [44], align: [6, 22] },
  { ec: 18, blocks: rep(2, 32), align: [6, 26] },
  { ec: 24, blocks: rep(2, 43), align: [6, 30] },
  { ec: 16, blocks: rep(4, 27), align: [6, 34] },
  { ec: 18, blocks: rep(4, 31), align: [6, 22, 38] },
  { ec: 22, blocks: [...rep(2, 38), ...rep(2, 39)], align: [6, 24, 42] },
  { ec: 22, blocks: [...rep(3, 36), ...rep(2, 37)], align: [6, 26, 46] },
  { ec: 26, blocks: [...rep(4, 43), 44], align: [6, 28, 50] },
]

const EXP = new Uint8Array(512)
const LOG = new Uint8Array(256)
for (let i = 0, x = 1; i < 255; i++) {
  EXP[i] = EXP[i + 255] = x
  LOG[x] = i
  x = x & 0x80 ? (x << 1) ^ 0x11d : x << 1
}

/** Reed-Solomon remainder of `data` with `count` error correction codewords. */
export function reedSolomon(data: ArrayLike<number>, count: number): Uint8Array {
  // Generator polynomial, highest power first, leading 1 omitted.
  let gen = [1]
  for (let i = 0; i < count; i++) {
    const next = rep(gen.length + 1, 0)
    for (let j = 0; j < gen.length; j++) {
      next[j] ^= gen[j]
      if (gen[j]) next[j + 1] ^= EXP[LOG[gen[j]] + i]
    }
    gen = next
  }
  const rem = new Uint8Array(count)
  for (let i = 0; i < data.length; i++) {
    const factor = data[i] ^ rem[0]
    rem.copyWithin(0, 1)
    rem[count - 1] = 0
    if (factor) for (let j = 0; j < count; j++) if (gen[j + 1]) rem[j] ^= EXP[LOG[gen[j + 1]] + LOG[factor]]
  }
  return rem
}

function bch(value: number, generator: number, bits: number): number {
  const top = 31 - Math.clz32(generator)
  let rem = value << bits
  for (let i = 31 - Math.clz32(rem || 1); i >= top; i--) if ((rem >>> i) & 1) rem ^= generator << (i - top)
  return (value << bits) | rem
}

/** 15-bit format word for level M (level bits 00) and `mask`. */
export function formatWord(mask: number): number {
  return bch(mask, 0x537, 10) ^ 0x5412
}

/** 18-bit version word (only drawn for versions 7 and up). */
export function versionWord(version: number): number {
  return bch(version, 0x1f25, 12)
}

/** Whether mask pattern `mask` flips the module at column x, row y. */
function masked(mask: number, x: number, y: number): boolean {
  switch (mask) {
    case 0: return (x + y) % 2 === 0
    case 1: return y % 2 === 0
    case 2: return x % 3 === 0
    case 3: return (x + y) % 3 === 0
    case 4: return (Math.floor(y / 2) + Math.floor(x / 3)) % 2 === 0
    case 5: return ((x * y) % 2) + ((x * y) % 3) === 0
    case 6: return (((x * y) % 2) + ((x * y) % 3)) % 2 === 0
    default: return (((x + y) % 2) + ((x * y) % 3)) % 2 === 0
  }
}

function codewords(bytes: Uint8Array, version: number): Uint8Array {
  const info = VERSIONS[version - 1]
  const capacity = info.blocks.reduce((a, b) => a + b, 0)
  const bits: number[] = []
  const push = (value: number, length: number): void => {
    for (let i = length - 1; i >= 0; i--) bits.push((value >>> i) & 1)
  }
  push(0b0100, 4)
  push(bytes.length, version < 10 ? 8 : 16)
  for (const b of bytes) push(b, 8)
  push(0, Math.min(4, capacity * 8 - bits.length))
  while (bits.length % 8) bits.push(0)
  const data = new Uint8Array(capacity)
  for (let i = 0; i < bits.length; i++) data[i >> 3] |= bits[i] << (7 - (i & 7))
  for (let i = bits.length / 8, pad = 0; i < capacity; i++, pad++) data[i] = pad % 2 ? 0x11 : 0xec

  const blocks: Uint8Array[] = []
  let at = 0
  for (const length of info.blocks) {
    blocks.push(data.subarray(at, at + length))
    at += length
  }
  const ecs = blocks.map(b => reedSolomon(b, info.ec))
  const out: number[] = []
  for (let i = 0; i < blocks[blocks.length - 1].length; i++) for (const b of blocks) if (i < b.length) out.push(b[i])
  for (let i = 0; i < info.ec; i++) for (const e of ecs) out.push(e[i])
  return Uint8Array.from(out)
}

function penalty(m: Uint8Array, size: number): number {
  let score = 0
  let dark = 0
  const line = new Uint8Array(size)
  const scan = (): void => {
    let run = 1
    for (let i = 1; i <= size; i++) {
      if (i < size && line[i] === line[i - 1]) run++
      else {
        if (run >= 5) score += run - 2
        run = 1
      }
    }
    // 1:1:3:1:1 with four light modules on one side; outside the symbol counts as light.
    const at = (i: number): number => (i >= 0 && i < size ? line[i] : 0)
    for (let i = 0; i + 7 <= size; i++) {
      if (!(line[i] && !line[i + 1] && line[i + 2] && line[i + 3] && line[i + 4] && !line[i + 5] && line[i + 6])) continue
      const before = !at(i - 1) && !at(i - 2) && !at(i - 3) && !at(i - 4)
      const after = !at(i + 7) && !at(i + 8) && !at(i + 9) && !at(i + 10)
      if (before || after) score += 40
    }
  }
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      line[x] = m[y * size + x]
      dark += line[x]
    }
    scan()
  }
  for (let x = 0; x < size; x++) {
    for (let y = 0; y < size; y++) line[y] = m[y * size + x]
    scan()
  }
  for (let y = 0; y < size - 1; y++) {
    for (let x = 0; x < size - 1; x++) {
      const i = y * size + x
      if (m[i] === m[i + 1] && m[i] === m[i + size] && m[i] === m[i + size + 1]) score += 3
    }
  }
  return score + Math.floor(Math.abs((dark * 100) / (size * size) - 50) / 5) * 10
}

/**
 * Encodes `text`. Throws a RangeError when it is longer than 213 UTF-8 bytes.
 * `forceMask` is for tests; normally the mask with the lowest penalty is chosen.
 */
export function encodeQr(text: string, forceMask?: number): QrCode {
  const bytes = new TextEncoder().encode(text)
  const version = VERSIONS.findIndex((v, i) => {
    const capacity = v.blocks.reduce((a, b) => a + b, 0)
    return bytes.length <= capacity - (i + 1 < 10 ? 2 : 3)
  }) + 1
  if (version === 0) throw new RangeError('Too much text for a QR code.')

  const size = 17 + 4 * version
  const base = new Uint8Array(size * size)
  const reserved = new Uint8Array(size * size)
  const set = (x: number, y: number, dark: boolean): void => {
    if (x < 0 || y < 0 || x >= size || y >= size) return
    base[y * size + x] = dark ? 1 : 0
    reserved[y * size + x] = 1
  }

  for (let i = 0; i < size; i++) {
    set(i, 6, i % 2 === 0)
    set(6, i, i % 2 === 0)
  }
  const { align } = VERSIONS[version - 1]
  const last = align.length - 1
  for (let a = 0; a <= last; a++) {
    for (let b = 0; b <= last; b++) {
      if ((a === 0 && b === 0) || (a === 0 && b === last) || (a === last && b === 0)) continue
      for (let dy = -2; dy <= 2; dy++) {
        for (let dx = -2; dx <= 2; dx++) set(align[a] + dx, align[b] + dy, Math.max(Math.abs(dx), Math.abs(dy)) !== 1)
      }
    }
  }
  for (const [cx, cy] of [[3, 3], [size - 4, 3], [3, size - 4]]) {
    for (let dy = -4; dy <= 4; dy++) {
      for (let dx = -4; dx <= 4; dx++) {
        const d = Math.max(Math.abs(dx), Math.abs(dy))
        set(cx + dx, cy + dy, d !== 2 && d !== 4)
      }
    }
  }
  if (version >= 7) {
    const word = versionWord(version)
    for (let i = 0; i < 18; i++) {
      const a = size - 11 + (i % 3)
      const b = Math.floor(i / 3)
      set(a, b, ((word >>> i) & 1) === 1)
      set(b, a, ((word >>> i) & 1) === 1)
    }
  }
  const drawFormat = (target: Uint8Array, word: number): void => {
    const put = (x: number, y: number, bit: number): void => {
      target[y * size + x] = bit
      reserved[y * size + x] = 1
    }
    for (let i = 0; i < 15; i++) {
      const bit = (word >>> i) & 1
      // Copy around the top-left finder.
      if (i < 6) put(8, i, bit)
      else if (i < 8) put(8, i + 1, bit)
      else if (i === 8) put(7, 8, bit)
      else put(14 - i, 8, bit)
      // Copy split between the other two finders.
      if (i < 8) put(size - 1 - i, 8, bit)
      else put(8, size - 15 + i, bit)
    }
    put(8, size - 8, 1)
  }
  drawFormat(base, 0)

  const stream = codewords(bytes, version)
  let bitIndex = 0
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5
    const upward = ((right + 1) & 2) === 0
    for (let v = 0; v < size; v++) {
      const y = upward ? size - 1 - v : v
      for (let k = 0; k < 2; k++) {
        const i = y * size + right - k
        if (reserved[i]) continue
        if (bitIndex < stream.length * 8) base[i] = (stream[bitIndex >> 3] >>> (7 - (bitIndex & 7))) & 1
        bitIndex++
      }
    }
  }

  let best: { modules: Uint8Array; mask: number; score: number } | null = null
  for (let mask = 0; mask < 8; mask++) {
    if (forceMask !== undefined && mask !== forceMask) continue
    const modules = base.slice()
    for (let y = 0; y < size; y++) {
      for (let x = 0; x < size; x++) if (!reserved[y * size + x] && masked(mask, x, y)) modules[y * size + x] ^= 1
    }
    drawFormat(modules, formatWord(mask))
    const score = penalty(modules, size)
    if (!best || score < best.score) best = { modules, mask, score }
  }
  if (!best) throw new RangeError('Mask must be between 0 and 7.')
  const { modules, mask } = best
  return { version, size, mask, get: (x, y) => x >= 0 && y >= 0 && x < size && y < size && modules[y * size + x] === 1 }
}

/** SVG path data drawing the dark modules, one unit per module, offset by the quiet zone. */
export function qrSvgPath(qr: QrCode, quiet = 4): string {
  let d = ''
  for (let y = 0; y < qr.size; y++) {
    for (let x = 0; x < qr.size; x++) {
      if (!qr.get(x, y)) continue
      let end = x
      while (qr.get(end + 1, y)) end++
      d += `M${x + quiet} ${y + quiet}h${end - x + 1}v1h-${end - x + 1}z`
      x = end
    }
  }
  return d
}
