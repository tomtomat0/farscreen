// Generates the app's icons at build time with no native tools: the mark is drawn from signed
// distance functions and written as PNG (zlib) and ICO (PNG-in-ICO) files.
//
// The Farscreen mark: a rounded screen outline with a filled "beam" wedge leaving its top-right
// corner, i.e. a picture going somewhere else.
import { deflateSync } from 'node:zlib'
import { mkdir, writeFile } from 'node:fs/promises'
import { join } from 'node:path'

const crcTable = (() => {
  const t = new Uint32Array(256)
  for (let n = 0; n < 256; n++) {
    let c = n
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    t[n] = c >>> 0
  }
  return t
})()

function crc32(buf) {
  let c = 0xffffffff
  for (let i = 0; i < buf.length; i++) c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8)
  return (c ^ 0xffffffff) >>> 0
}

function chunk(type, data) {
  const len = Buffer.alloc(4)
  len.writeUInt32BE(data.length)
  const body = Buffer.concat([Buffer.from(type, 'ascii'), data])
  const crc = Buffer.alloc(4)
  crc.writeUInt32BE(crc32(body))
  return Buffer.concat([len, body, crc])
}

/** Encode straight-alpha RGBA pixels as a PNG file. */
export function encodePng(width, height, rgba) {
  const ihdr = Buffer.alloc(13)
  ihdr.writeUInt32BE(width, 0)
  ihdr.writeUInt32BE(height, 4)
  ihdr[8] = 8 // bit depth
  ihdr[9] = 6 // RGBA
  const raw = Buffer.alloc((width * 4 + 1) * height)
  for (let y = 0; y < height; y++) {
    raw[y * (width * 4 + 1)] = 0
    Buffer.from(rgba.buffer, rgba.byteOffset + y * width * 4, width * 4).copy(raw, y * (width * 4 + 1) + 1)
  }
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', deflateSync(raw, { level: 9 })),
    chunk('IEND', Buffer.alloc(0)),
  ])
}

/** Pack PNG images into a Windows .ico container. */
export function encodeIco(images) {
  const header = Buffer.alloc(6)
  header.writeUInt16LE(0, 0)
  header.writeUInt16LE(1, 2)
  header.writeUInt16LE(images.length, 4)
  const entries = []
  let offset = 6 + 16 * images.length
  for (const { size, png } of images) {
    const e = Buffer.alloc(16)
    e[0] = size >= 256 ? 0 : size
    e[1] = size >= 256 ? 0 : size
    e.writeUInt16LE(1, 4)
    e.writeUInt16LE(32, 6)
    e.writeUInt32LE(png.length, 8)
    e.writeUInt32LE(offset, 12)
    offset += png.length
    entries.push(e)
  }
  return Buffer.concat([header, ...entries, ...images.map(i => i.png)])
}

// ---- drawing -------------------------------------------------------------------------------

const clamp01 = v => Math.max(0, Math.min(1, v))

function sdRoundRect(px, py, cx, cy, hw, hh, r) {
  const qx = Math.abs(px - cx) - (hw - r)
  const qy = Math.abs(py - cy) - (hh - r)
  return Math.hypot(Math.max(qx, 0), Math.max(qy, 0)) + Math.min(Math.max(qx, qy), 0) - r
}

/**
 * Renders the mark into an RGBA buffer.
 * whole: with room for the arcs of the beam, which otherwise leave the picture on the right.
 * style: 'app' (coloured tile), 'mono-light' (white glyph), 'mono-dark' (near-black glyph), 'active' (glyph with accent beam).
 */
export function drawMark(size, style, whole = false) {
  const rgba = new Uint8Array(size * size * 4)
  const ss = size <= 32 ? 4 : 3 // supersampling per axis
  const tile = style === 'app'
  const ink = style === 'mono-dark' || style === 'active-dark' ? [22, 24, 29] : [255, 255, 255]
  const accent = [255, 176, 46] // amber beam
  const bgTop = [35, 52, 110]
  const bgBottom = [20, 26, 58]

  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      let r = 0, g = 0, b = 0, a = 0
      for (let sy = 0; sy < ss; sy++) {
        for (let sx = 0; sx < ss; sx++) {
          const u = (x + (sx + 0.5) / ss) / size
          const v = (y + (sy + 0.5) / ss) / size
          let cr = 0, cg = 0, cb = 0, ca = 0
          const over = (col, alpha) => {
            cr = col[0] * alpha + cr * (1 - alpha)
            cg = col[1] * alpha + cg * (1 - alpha)
            cb = col[2] * alpha + cb * (1 - alpha)
            ca = alpha + ca * (1 - alpha)
          }
          if (tile && sdRoundRect(u, v, 0.5, 0.5, 0.5, 0.5, 0.22) < 0) {
            const t = v
            over([bgTop[0] + (bgBottom[0] - bgTop[0]) * t, bgTop[1] + (bgBottom[1] - bgTop[1]) * t, bgTop[2] + (bgBottom[2] - bgTop[2]) * t], 1)
          }
          // Glyph geometry lives in a box that is inset when drawn on the tile.
          const inset = tile ? 0.2 : 0.04
          const gu = whole ? u * 1.26 - 0.038 : (u - inset) / (1 - 2 * inset)
          const gv = whole ? v * 1.26 - 0.22 : (v - inset) / (1 - 2 * inset)
          // Screen: outline of a rounded rectangle in the lower-left.
          const scr = sdRoundRect(gu, gv, 0.4, 0.6, 0.4, 0.3, 0.1)
          const stroke = size <= 20 ? 0.085 : 0.07
          const inScreenRing = scr < 0 && scr > -stroke * 2
          // Beam: quarter-circle wedge centred on the top-right corner, cut out of the screen and drawn solid.
          const bx = gu - 0.8, by = gv - 0.3
          const dist = Math.hypot(bx, by)
          const gap = dist < 0.42
          const beamDot = dist < 0.2
          const arc = Math.abs(dist - 0.33) < stroke * 0.62 && bx > -0.02 && by < 0.02 && !(bx < 0 && by > 0)
          const arcOutside = Math.abs(dist - 0.33) < stroke * 0.62 && (bx >= 0 || by <= 0)
          if (inScreenRing && !gap) over(ink, 1)
          const beamCol = style.startsWith('active') || tile ? accent : ink
          if (beamDot) over(beamCol, 1)
          if (arc || arcOutside) over(beamCol, 1)
          r += cr; g += cg; b += cb; a += ca
        }
      }
      const n = ss * ss
      const alpha = a / n
      const i = (y * size + x) * 4
      // Un-premultiply.
      rgba[i] = alpha > 0 ? Math.round(clamp01(r / n / alpha / 255) * 255) : 0
      rgba[i + 1] = alpha > 0 ? Math.round(clamp01(g / n / alpha / 255) * 255) : 0
      rgba[i + 2] = alpha > 0 ? Math.round(clamp01(b / n / alpha / 255) * 255) : 0
      rgba[i + 3] = Math.round(clamp01(alpha) * 255)
    }
  }
  return rgba
}

export async function writeIcons(outDir) {
  await mkdir(outDir, { recursive: true })
  const png = (size, style) => encodePng(size, size, drawMark(size, style))
  const icoSizes = [16, 20, 24, 32, 40, 48, 64, 256]
  const files = {
    'icon.png': png(256, 'app'),
    'icon-512.png': png(512, 'app'),
    'icon.ico': encodeIco(icoSizes.map(size => ({ size, png: png(size, 'app') }))),
    // Tray glyphs: idle (follows taskbar theme) and active (amber beam while sending).
    'tray-light.ico': encodeIco([16, 20, 24, 32, 48].map(size => ({ size, png: png(size, 'mono-light') }))),
    'tray-dark.ico': encodeIco([16, 20, 24, 32, 48].map(size => ({ size, png: png(size, 'mono-dark') }))),
    'tray-active.ico': encodeIco([16, 20, 24, 32, 48].map(size => ({ size, png: png(size, 'active') }))),
    // Panels of Linux desktops show the picture alone, and light ones exist while sending too.
    ...Object.fromEntries(
      [['light', 'mono-light'], ['dark', 'mono-dark'], ['active-light', 'active'], ['active-dark', 'active-dark']].map(([name, style]) => [
        `tray-linux-${name}.ico`,
        encodeIco([16, 22, 24, 32, 48].map(size => ({ size, png: encodePng(size, size, drawMark(size, style, true)) }))),
      ]),
    ),
    'tray-light.png': png(32, 'mono-light'),
    'tray-dark.png': png(32, 'mono-dark'),
    'tray-active.png': png(32, 'active'),
    'favicon.png': png(64, 'app'),
  }
  await Promise.all(Object.entries(files).map(([name, data]) => writeFile(join(outDir, name), data)))
}

if (process.argv[1] && process.argv[1].endsWith('icons.mjs')) {
  const out = process.argv[2] ?? 'dist/assets'
  await writeIcons(out)
  console.log('icons written to', out)
}
