/**
 * The screen mirroring data stream (stream type 110): 128-byte packet headers, the H.264 codec
 * packet, and the two ways receivers expect the pictures to be encrypted.
 *
 * Protocol knowledge from doubletake (https://github.com/omarroth/doubletake, LGPL-3.0-or-later),
 * mirror.go (sendCodecFrame, sendFrame, buildAVCCConfig, deriveVideoKeys, deriveChaChaKey,
 * dataHeartbeatLoop) and client.go (mirrorCipher). Rewritten in TypeScript; this file is
 * distributed under GPL-3.0-or-later as part of Farscreen (see THIRD_PARTY_NOTICES.md).
 *
 * Header (little endian):
 *   [0:4]   payload size (ChaCha: including the 16-byte tag)
 *   [4]     payload type: 0 video, 1 codec configuration, 2 heartbeat
 *   [5]     0x10 for an IDR picture
 *   [6:8]   option: codec packet 0x16 0x01 (H.264), heartbeat 0x1e 0x00
 *   [8:16]  presentation time (compact NTP)
 *   [16:24] codec packet: width, height (float32)
 *   [40:48] video packet: PTP time line id; codec packet: width, height (float32)
 *   [56:64] codec packet: width, height (float32)
 */
import { createCipheriv, createHash, hkdfSync } from 'node:crypto'
import type { Cipheriv } from 'node:crypto'
import { seal } from '../crypto.ts'

export const HEADER_SIZE = 128
export const PACKET_VIDEO = 0
export const PACKET_CODEC = 1
export const PACKET_HEARTBEAT = 2

/** The decoder configuration (avcC) as the receiver expects it: one SPS, one PPS, 4-byte trailer. */
export function codecPayload(sps: Buffer, pps: Buffer): Buffer {
  const avccLength = 8 + sps.length + 3 + pps.length
  const out = Buffer.alloc(avccLength + 4)
  out[0] = 1
  out[1] = sps[1]!
  out[2] = sps[2]!
  out[3] = sps[3]!
  out[4] = 0xff
  out[5] = 0xe1
  out.writeUInt16BE(sps.length, 6)
  sps.copy(out, 8)
  let at = 8 + sps.length
  out[at] = 1
  out.writeUInt16BE(pps.length, at + 1)
  pps.copy(out, at + 3)
  at += 3 + pps.length
  out[at] = 0x02
  return out
}

/** The parameter sets of an AVCDecoderConfigurationRecord, or null when it is malformed. */
export function parseAvcc(avcc: Buffer): { sps: Buffer[]; pps: Buffer[]; nalLengthSize: number } | null {
  if (avcc.length < 7 || avcc[0] !== 1) return null
  const nalLengthSize = (avcc[4]! & 3) + 1
  const sps: Buffer[] = []
  const pps: Buffer[] = []
  let at = 5
  const read = (count: number, into: Buffer[]): boolean => {
    for (let i = 0; i < count; i++) {
      if (at + 2 > avcc.length) return false
      const len = avcc.readUInt16BE(at)
      at += 2
      if (len === 0 || at + len > avcc.length) return false
      into.push(Buffer.from(avcc.subarray(at, at + len)))
      at += len
    }
    return true
  }
  if (!read(avcc[at++]! & 0x1f, sps)) return null
  if (at >= avcc.length) return null
  if (!read(avcc[at++]!, pps)) return null
  if (!sps.length || !pps.length || sps[0]!.length < 4) return null
  return { sps, pps, nalLengthSize }
}

/** Rewrites length-prefixed NAL units with `from`-byte lengths to 4-byte lengths. Null when malformed. */
export function toFourByteLengths(data: Buffer, from: number): Buffer | null {
  if (from === 4) return data
  const parts: Buffer[] = []
  let at = 0
  while (at < data.length) {
    if (at + from > data.length) return null
    const len = data.readUIntBE(at, from)
    at += from
    if (at + len > data.length) return null
    const head = Buffer.alloc(4)
    head.writeUInt32BE(len)
    parts.push(head, data.subarray(at, at + len))
    at += len
  }
  return Buffer.concat(parts)
}

function writeFloats(h: Buffer, offset: number, width: number, height: number): void {
  h.writeFloatLE(width, offset)
  h.writeFloatLE(height, offset + 4)
}

export function codecHeader(payloadSize: number, timestamp: bigint, width: number, height: number): Buffer {
  const h = Buffer.alloc(HEADER_SIZE)
  h.writeUInt32LE(payloadSize, 0)
  h[4] = PACKET_CODEC
  h[6] = 0x16
  h[7] = 0x01
  h.writeBigUInt64LE(timestamp, 8)
  writeFloats(h, 16, width, height)
  writeFloats(h, 40, width, height)
  writeFloats(h, 56, width, height)
  return h
}

export function videoHeader(payloadSize: number, key: boolean, timestamp: bigint, timeline: bigint): Buffer {
  const h = Buffer.alloc(HEADER_SIZE)
  h.writeUInt32LE(payloadSize, 0)
  h[4] = PACKET_VIDEO
  h[5] = key ? 0x10 : 0
  h.writeBigUInt64LE(timestamp, 8)
  h.writeBigUInt64LE(timeline, 40)
  return h
}

export function heartbeatHeader(): Buffer {
  const h = Buffer.alloc(HEADER_SIZE)
  h[4] = PACKET_HEARTBEAT
  h[6] = 0x1e
  return h
}

/** streamConnectionID as the receiver formats it: unsigned decimal. */
const decimal = (id: bigint): string => BigInt.asUintN(64, id).toString(10)

/** AES-CTR key and IV of a video stream, from the stream key (shk) and the stream id. */
export function videoAesKeys(shk: Buffer, streamId: bigint): { key: Buffer; iv: Buffer } {
  const derive = (label: string): Buffer =>
    createHash('sha512').update(Buffer.from(label + decimal(streamId), 'ascii')).update(shk).digest().subarray(0, 16)
  return { key: derive('AirPlayStreamKey'), iv: derive('AirPlayStreamIV') }
}

/** ChaCha20-Poly1305 key of a video stream (CoreUtils receivers), from the pairing secret. */
export function videoChachaKey(secret: Buffer, streamId: bigint): Buffer {
  return Buffer.from(hkdfSync('sha512', secret, Buffer.from('DataStream-Salt' + decimal(streamId), 'ascii'),
    Buffer.from('DataStream-Output-Encryption-Key', 'ascii'), 32))
}

/** Encrypts the pictures of one stream, in order. */
export interface PictureCipher {
  /** Extra bytes per payload (the ChaCha tag). */
  readonly overhead: number
  /** Encrypts `payload`; `header` is the finished 128-byte header (authenticated by ChaCha). */
  encrypt(payload: Buffer, header: Buffer): Buffer
}

/**
 * AES-128-CTR over the concatenated pictures: receivers keep one key stream for the whole
 * stream (a picture that ends inside a block continues the next one in that block).
 */
export class AesCtrPictures implements PictureCipher {
  readonly overhead = 0
  private readonly cipher: Cipheriv

  constructor(key: Buffer, iv: Buffer) {
    this.cipher = createCipheriv('aes-128-ctr', key, iv)
  }

  encrypt(payload: Buffer): Buffer {
    return this.cipher.update(payload)
  }
}

/** ChaCha20-Poly1305 per picture: nonce = 4 zero bytes + 64-bit LE counter, the header as AAD. */
export class ChachaPictures implements PictureCipher {
  readonly overhead = 16
  private readonly key: Buffer
  private counter = 0n

  constructor(key: Buffer) {
    this.key = key
  }

  encrypt(payload: Buffer, header: Buffer): Buffer {
    const nonce = Buffer.alloc(12)
    nonce.writeBigUInt64LE(this.counter++, 4)
    return seal(this.key, nonce, payload, header)
  }
}
