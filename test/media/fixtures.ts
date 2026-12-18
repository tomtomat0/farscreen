/** Media files written as bytes: just enough structure for the header readers. */

export const u8 = (...n: number[]): Buffer => Buffer.from(n)
export function u16(n: number): Buffer {
  const b = Buffer.alloc(2)
  b.writeUInt16BE(n)
  return b
}
export function u32(n: number): Buffer {
  const b = Buffer.alloc(4)
  b.writeUInt32BE(n >>> 0)
  return b
}
export function u16le(n: number): Buffer {
  const b = Buffer.alloc(2)
  b.writeUInt16LE(n)
  return b
}
export function u32le(n: number): Buffer {
  const b = Buffer.alloc(4)
  b.writeUInt32LE(n >>> 0)
  return b
}
const zeros = (n: number): Buffer => Buffer.alloc(n)
const latin = (s: string): Buffer => Buffer.from(s, 'latin1')

// ---- MP4 ----------------------------------------------------------------------------------------

export function box(type: string, ...parts: Buffer[]): Buffer {
  const body = Buffer.concat(parts)
  return Buffer.concat([u32(8 + body.length), latin(type), body])
}
const full = (type: string, version: number, ...parts: Buffer[]): Buffer => box(type, u8(version, 0, 0, 0), ...parts)

function trak(handler: string, sampleEntry: Buffer, opts: { width?: number; height?: number; language?: string; duration?: number } = {}): Buffer {
  const tkhd = full('tkhd', 0, zeros(20), zeros(8), zeros(8), zeros(36), u32((opts.width ?? 0) * 65536), u32((opts.height ?? 0) * 65536))
  const lang = opts.language ?? 'und'
  const packed = ((lang.charCodeAt(0) - 0x60) << 10) | ((lang.charCodeAt(1) - 0x60) << 5) | (lang.charCodeAt(2) - 0x60)
  const mdhd = full('mdhd', 0, zeros(8), u32(1000), u32(opts.duration ?? 0), u16(packed), zeros(2))
  const hdlr = full('hdlr', 0, zeros(4), latin(handler), zeros(12), latin('x\0'))
  const stsd = full('stsd', 0, u32(1), sampleEntry)
  return box('trak', tkhd, box('mdia', mdhd, hdlr, box('minf', box('stbl', stsd))))
}

export function avc1(width: number, height: number, profile = 100): Buffer {
  return box('avc1', zeros(6), u16(1), zeros(16), u16(width), u16(height), zeros(50), box('avcC', u8(1, profile, 0, 41, 0xff)))
}

function audioEntry(type: string, channels: number, ...children: Buffer[]): Buffer {
  return box(type, zeros(6), u16(1), u16(0), u16(0), zeros(4), u16(channels), u16(16), zeros(4), u32(48000 * 65536), ...children)
}

/** AAC-LC with an AudioSpecificConfig announcing `channels`. */
export function mp4a(channels: number, entryChannels = 2): Buffer {
  const asc = Buffer.from([0x11, 0x80 | (channels << 3)])
  // AOT 2 (00010), freq index 3 (0011), channel config (4 bits), then three zero bits.
  asc[0] = (2 << 3) | (3 >> 1)
  asc[1] = ((3 & 1) << 7) | (channels << 3)
  const dec = Buffer.concat([u8(0x04, 13 + 2 + 2), u8(0x40, 0x15), zeros(3), zeros(4), zeros(4), u8(0x05, 2), asc])
  const es = Buffer.concat([u8(0x03, 3 + dec.length), u16(1), u8(0), dec])
  return audioEntry('mp4a', entryChannels, full('esds', 0, es))
}

/** AC-3 with dac3: acmod 7 (3/2) + LFE = 5.1 */
export function ac3Entry(): Buffer {
  return audioEntry('ac-3', 2, box('dac3', u8(0x10, 0x3d, 0xe0)))
}

export interface Mp4Options {
  video?: boolean
  audio?: 'aac2' | 'aac6' | 'ac3' | 'none'
  durationSec?: number
  title?: string
  cover?: Buffer
  moovAtEnd?: boolean
  brand?: string
  textTrack?: boolean
  highProfile10?: boolean
}

export function mp4(o: Mp4Options = {}): Buffer {
  const traks: Buffer[] = []
  if (o.video !== false) traks.push(trak('vide', avc1(1920, 1080, o.highProfile10 ? 110 : 100), { width: 1920, height: 1080 }))
  const audio = o.audio ?? 'aac2'
  if (audio === 'aac2') traks.push(trak('soun', mp4a(2), { language: 'eng' }))
  if (audio === 'aac6') traks.push(trak('soun', mp4a(6), { language: 'deu' }))
  if (audio === 'ac3') traks.push(trak('soun', ac3Entry(), { language: 'fra' }))
  if (o.textTrack) traks.push(trak('sbtl', box('tx3g', zeros(40)), { language: 'eng' }))
  const mvhd = full('mvhd', 0, zeros(8), u32(600), u32(Math.round((o.durationSec ?? 61.5) * 600)), zeros(80))
  const ilstItems: Buffer[] = []
  if (o.title) ilstItems.push(box('\xa9nam', box('data', u32(1), u32(0), Buffer.from(o.title, 'utf8'))))
  if (o.cover) ilstItems.push(box('covr', box('data', u32(13), u32(0), o.cover)))
  const udta = ilstItems.length ? [box('udta', full('meta', 0, full('hdlr', 0, zeros(4), latin('mdir'), zeros(12), u8(0)), box('ilst', ...ilstItems)))] : []
  const moov = box('moov', mvhd, ...traks, ...udta)
  const ftyp = box('ftyp', latin(o.brand ?? 'isom'), u32(512), latin('isomiso2avc1mp41'))
  const mdat = box('mdat', Buffer.alloc(4096, 0x55))
  return Buffer.concat(o.moovAtEnd ? [ftyp, mdat, moov] : [ftyp, moov, mdat])
}

// ---- Matroska -----------------------------------------------------------------------------------

function ebmlId(id: number): Buffer {
  const bytes: number[] = []
  let v = id
  while (v > 0) {
    bytes.unshift(v & 0xff)
    v = Math.floor(v / 256)
  }
  return Buffer.from(bytes)
}
function ebmlSize(n: number): Buffer {
  if (n < 0x7f) return u8(0x80 | n)
  return Buffer.concat([u8(0x10), Buffer.from([(n >> 16) & 0xff, (n >> 8) & 0xff, n & 0xff])])
}
export function el(id: number, ...parts: Buffer[]): Buffer {
  const body = Buffer.concat(parts)
  return Buffer.concat([ebmlId(id), ebmlSize(body.length), body])
}
const uel = (id: number, n: number): Buffer => el(id, n < 256 ? u8(n) : n < 65536 ? u16(n) : u32(n))
const sel = (id: number, s: string): Buffer => el(id, Buffer.from(s, 'utf8'))
function fel(id: number, f: number): Buffer {
  const b = Buffer.alloc(8)
  b.writeDoubleBE(f)
  return el(id, b)
}

export interface MkvOptions {
  docType?: 'matroska' | 'webm'
  /** Put Info and Tracks behind the first Cluster, reachable through the SeekHead only. */
  late?: boolean
  unknownSegmentSize?: boolean
  video?: string
  audio?: string
  channels?: number
}

export function mkv(o: MkvOptions = {}): Buffer {
  const header = el(0x1a45dfa3, uel(0x4286, 1), sel(0x4282, o.docType ?? 'matroska'))
  const info = el(0x1549a966, uel(0x2ad7b1, 1000000), fel(0x4489, 125000), sel(0x7ba9, 'Big Film'))
  const tracks = el(0x1654ae6b,
    el(0xae, uel(0xd7, 1), uel(0x83, 1), sel(0x86, o.video ?? 'V_MPEG4/ISO/AVC'), el(0xe0, uel(0xb0, 1280), uel(0xba, 720))),
    el(0xae, uel(0xd7, 2), uel(0x83, 2), sel(0x86, o.audio ?? 'A_EAC3'), sel(0x22b59c, 'ger'), uel(0x88, 1), el(0xe1, uel(0x9f, o.channels ?? 6))),
    el(0xae, uel(0xd7, 3), uel(0x83, 17), sel(0x86, 'S_TEXT/UTF8'), sel(0x22b59c, 'eng'), sel(0x536e, 'English SDH')),
    el(0xae, uel(0xd7, 4), uel(0x83, 17), sel(0x86, 'S_HDMV/PGS'), sel(0x22b59c, 'fre')),
  )
  const cluster = el(0x1f43b675, uel(0xe7, 0), Buffer.alloc(200, 0x11))
  let body: Buffer
  if (o.late) {
    // SeekHead with fixed-size entries; positions are relative to the segment data.
    const seekLen = (id: number, pos: number): Buffer => el(0x4dbb, el(0x53ab, ebmlId(id)), el(0x53ac, u32(pos)))
    const probe = el(0x114d9b74, seekLen(0x1549a966, 0), seekLen(0x1654ae6b, 0))
    const infoAt = probe.length + cluster.length
    const tracksAt = infoAt + info.length
    const seek = el(0x114d9b74, seekLen(0x1549a966, infoAt), seekLen(0x1654ae6b, tracksAt))
    body = Buffer.concat([seek, cluster, info, tracks])
  } else {
    body = Buffer.concat([info, tracks, cluster])
  }
  const segmentSize = o.unknownSegmentSize ? u8(0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff) : ebmlSize(body.length)
  return Buffer.concat([header, ebmlId(0x18538067), segmentSize, body])
}

// ---- MP3 ----------------------------------------------------------------------------------------

function syncsafe(n: number): Buffer {
  return u8((n >> 21) & 0x7f, (n >> 14) & 0x7f, (n >> 7) & 0x7f, n & 0x7f)
}

export function id3(title: string, cover?: Buffer): Buffer {
  const frame = (id: string, body: Buffer): Buffer => Buffer.concat([latin(id), u32(body.length), zeros(2), body])
  const frames = [frame('TIT2', Buffer.concat([u8(3), Buffer.from(title, 'utf8')]))]
  if (cover) frames.push(frame('APIC', Buffer.concat([u8(0), latin('image/jpeg\0'), u8(3), latin('front\0'), cover])))
  const body = Buffer.concat([...frames, zeros(32)])
  return Buffer.concat([latin('ID3'), u8(3, 0, 0), syncsafe(body.length), body])
}

const FRAME_LEN = 417 // MPEG-1 layer III, 128 kbit/s, 44.1 kHz, no padding

export function mp3(o: { frames?: number; xingFrames?: number; title?: string; cover?: Buffer } = {}): Buffer {
  const frames: Buffer[] = []
  const count = o.frames ?? 40
  for (let i = 0; i < count; i++) {
    const f = Buffer.alloc(FRAME_LEN)
    f.set([0xff, 0xfb, 0x90, 0x00])
    if (i === 0 && o.xingFrames !== undefined) {
      f.write('Xing', 36, 'latin1')
      f.writeUInt32BE(1, 40)
      f.writeUInt32BE(o.xingFrames, 44)
    }
    frames.push(f)
  }
  return Buffer.concat([o.title ? id3(o.title, o.cover) : Buffer.alloc(0), ...frames])
}

// ---- FLAC, WAV, Ogg, ADTS -----------------------------------------------------------------------

export function flac(o: { rate?: number; channels?: number; seconds?: number; title?: string } = {}): Buffer {
  const rate = o.rate ?? 44100
  const channels = o.channels ?? 2
  const total = BigInt(rate * (o.seconds ?? 10))
  const packed = (BigInt(rate) << 44n) | (BigInt(channels - 1) << 41n) | (15n << 36n) | total
  const bits = Buffer.alloc(8)
  bits.writeBigUInt64BE(packed)
  const streaminfo = Buffer.concat([u16(4096), u16(4096), zeros(3), zeros(3), bits, zeros(16)])
  const comment = Buffer.from(`TITLE=${o.title ?? 'Track'}`, 'utf8')
  const vorbis = Buffer.concat([u32le(3), latin('abc'), u32le(1), u32le(comment.length), comment])
  return Buffer.concat([
    latin('fLaC'), u8(0, 0, 0, 34), streaminfo,
    u8(0x84, (vorbis.length >> 16) & 0xff, (vorbis.length >> 8) & 0xff, vorbis.length & 0xff), vorbis,
    Buffer.alloc(100, 0xaa),
  ])
}

export function wav(o: { channels?: number; rate?: number; bits?: number; dataBytes?: number; extensible?: boolean } = {}): Buffer {
  const channels = o.channels ?? 2
  const rate = o.rate ?? 48000
  const bits = o.bits ?? 16
  const block = (channels * bits) / 8
  const fmt = o.extensible
    ? Buffer.concat([u16le(0xfffe), u16le(channels), u32le(rate), u32le(rate * block), u16le(block), u16le(bits), u16le(22), u16le(bits), u32le(0), u16le(1), zeros(14)])
    : Buffer.concat([u16le(1), u16le(channels), u32le(rate), u32le(rate * block), u16le(block), u16le(bits)])
  const data = Buffer.alloc(o.dataBytes ?? rate * block)
  const chunks = Buffer.concat([latin('fmt '), u32le(fmt.length), fmt, latin('data'), u32le(data.length), data])
  return Buffer.concat([latin('RIFF'), u32le(4 + chunks.length), latin('WAVE'), chunks])
}

function oggPage(headerType: number, granule: bigint, serial: number, seq: number, packet: Buffer): Buffer {
  const g = Buffer.alloc(8)
  g.writeBigInt64LE(granule)
  return Buffer.concat([latin('OggS'), u8(0, headerType), g, u32le(serial), u32le(seq), u32le(0), u8(1, packet.length), packet])
}

export function oggOpus(seconds: number, channels = 2): Buffer {
  const head = Buffer.concat([latin('OpusHead'), u8(1, channels), u16le(312), u32le(48000), u16le(0), u8(0)])
  return Buffer.concat([
    oggPage(2, 0n, 77, 0, head),
    oggPage(0, 0n, 77, 1, Buffer.concat([latin('OpusTags'), zeros(8)])),
    oggPage(0, 1000n, 77, 2, Buffer.alloc(100, 1)),
    oggPage(4, BigInt(seconds * 48000 + 312), 77, 3, Buffer.alloc(100, 2)),
  ])
}

export function oggVorbis(seconds: number): Buffer {
  const head = Buffer.concat([u8(1), latin('vorbis'), u32le(0), u8(2), u32le(44100), zeros(13)])
  return Buffer.concat([oggPage(2, 0n, 5, 0, head), oggPage(4, BigInt(seconds * 44100), 5, 1, Buffer.alloc(50))])
}

export function adts(frames: number, channels = 2): Buffer {
  const out: Buffer[] = []
  const len = 200
  for (let i = 0; i < frames; i++) {
    const f = Buffer.alloc(len)
    f.set([0xff, 0xf1, (1 << 6) | (3 << 2) | (channels >> 2), ((channels & 3) << 6) | (len >> 11), (len >> 3) & 0xff, ((len & 7) << 5) | 0x1f, 0xfc])
    out.push(f)
  }
  return Buffer.concat(out)
}

// ---- MPEG-TS ------------------------------------------------------------------------------------

function tsPacket(pid: number, start: boolean, payload: Buffer): Buffer {
  const p = Buffer.alloc(188, 0xff)
  p.set([0x47, (start ? 0x40 : 0) | ((pid >> 8) & 0x1f), pid & 0xff, 0x10])
  payload.copy(p, 4, 0, Math.min(payload.length, 184))
  return p
}

function pts(value: number): Buffer {
  const v = BigInt(value)
  return u8(
    0x21 | Number((v >> 29n) & 0x0en),
    Number((v >> 22n) & 0xffn),
    0x01 | Number((v >> 14n) & 0xfen),
    Number((v >> 7n) & 0xffn),
    0x01 | Number((v << 1n) & 0xfen),
  )
}

function pes(streamId: number, ptsValue: number): Buffer {
  return Buffer.concat([u8(0, 0, 1, streamId, 0, 0, 0x80, 0x80, 5), pts(ptsValue), Buffer.alloc(20, 0)])
}

export function ts(seconds: number): Buffer {
  const pat = Buffer.concat([u8(0, 0x00, 0xb0, 13), u16(1), u8(0xc1, 0, 0), u16(1), u16(0xe000 | 0x1000), zeros(4)])
  const esAc3 = Buffer.concat([u8(0x06), u16(0xe000 | 0x101), u16(0xf000 | 9), u8(0x6a, 1, 0), u8(0x0a, 4), latin('eng'), u8(0)])
  const esVideo = Buffer.concat([u8(0x1b), u16(0xe000 | 0x100), u16(0xf000)])
  const pmtBody = Buffer.concat([u16(1), u8(0xc1, 0, 0), u16(0xe000 | 0x100), u16(0xf000), esVideo, esAc3, zeros(4)])
  const pmt = Buffer.concat([u8(0, 0x02), u16(0xb000 | pmtBody.length), pmtBody])
  const packets = [tsPacket(0, true, pat), tsPacket(0x1000, true, pmt), tsPacket(0x100, true, pes(0xe0, 90000))]
  for (let i = 0; i < 20; i++) packets.push(tsPacket(0x101, i === 0, i === 0 ? pes(0xbd, 90000) : Buffer.alloc(184)))
  packets.push(tsPacket(0x100, true, pes(0xe0, 90000 * (1 + seconds))))
  return Buffer.concat(packets)
}

// ---- AVI ----------------------------------------------------------------------------------------

function riffChunk(id: string, body: Buffer): Buffer {
  return Buffer.concat([latin(id), u32le(body.length), body, body.length % 2 ? zeros(1) : Buffer.alloc(0)])
}
const list = (type: string, ...parts: Buffer[]): Buffer => riffChunk('LIST', Buffer.concat([latin(type), ...parts]))

export function avi(seconds: number): Buffer {
  const avih = Buffer.concat([u32le(40000), zeros(12), u32le(seconds * 25), zeros(4), u32le(2), zeros(4), u32le(720), u32le(576), zeros(16)])
  const strh = (type: string, handler: string, scale: number, rate: number, length: number): Buffer =>
    riffChunk('strh', Buffer.concat([latin(type), latin(handler), zeros(12), u32le(scale), u32le(rate), zeros(4), u32le(length), zeros(20)]))
  const bih = Buffer.concat([u32le(40), u32le(720), u32le(576), u16le(1), u16le(24), latin('XVID'), zeros(20)])
  const wfx = Buffer.concat([u16le(0x55), u16le(2), u32le(44100), u32le(16000), u16le(1), u16le(0)])
  const hdrl = list('hdrl', riffChunk('avih', avih),
    list('strl', strh('vids', 'xvid', 1, 25, seconds * 25), riffChunk('strf', bih)),
    list('strl', strh('auds', '\0\0\0\0', 1, 44100, seconds * 44100), riffChunk('strf', wfx)))
  const movi = list('movi', Buffer.alloc(64))
  const body = Buffer.concat([latin('AVI '), hdrl, movi])
  return Buffer.concat([latin('RIFF'), u32le(body.length), body])
}

// ---- pictures -----------------------------------------------------------------------------------

export function jpeg(width: number, height: number): Buffer {
  const app0 = Buffer.concat([u8(0xff, 0xe0), u16(16), latin('JFIF\0'), u8(1, 1, 0), u16(1), u16(1), u8(0, 0)])
  const sof = Buffer.concat([u8(0xff, 0xc0), u16(17), u8(8), u16(height), u16(width), u8(3), zeros(9)])
  return Buffer.concat([u8(0xff, 0xd8), app0, sof, u8(0xff, 0xd9)])
}

export function png(width: number, height: number): Buffer {
  return Buffer.concat([u8(0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a), u32(13), latin('IHDR'), u32(width), u32(height), u8(8, 6, 0, 0, 0), zeros(4)])
}

export function heic(): Buffer {
  return Buffer.concat([box('ftyp', latin('heic'), u32(0), latin('mif1heic')), box('meta', zeros(16))])
}

/** Deterministic pseudo-random bytes. */
export function noise(length: number, seed: number): Buffer {
  const b = Buffer.alloc(length)
  let x = seed >>> 0 || 1
  for (let i = 0; i < length; i++) {
    x ^= x << 13
    x ^= x >>> 17
    x ^= x << 5
    b[i] = x & 0xff
  }
  return b
}
