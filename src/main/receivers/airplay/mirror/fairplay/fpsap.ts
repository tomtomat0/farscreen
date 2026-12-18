/*
 * FairPlay SAP (encryption type 32) as used by AirPlay screen mirroring: the m1..m4 exchange of
 * POST /fp-setup and the 72-byte `ekey` record that carries the stream key to the receiver.
 *
 * Ported from doubletake (https://github.com/omarroth/doubletake), internal/airplay/fpsap.go,
 * fairplay_crypto.go, fairplay.go and receiver_fairplay.go, by the doubletake authors, licensed
 * LGPL-3.0-or-later; conveyed here under GPL-3.0-or-later as part of Farscreen. See
 * THIRD_PARTY_NOTICES.md.
 */
import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes, timingSafeEqual } from 'node:crypto'
import {
  CYCLE_MUTATION, KDF_MUTATION, MODE_COUNT, SWAP_MUTATION, decryptMessage, encryptMessage, md5Compress, readLE32, sapHash,
  wordsFromLE, wordsToBE,
} from './primitives.ts'
import { FIRST_INPUT_MASK, FIRST_TABLES, SECOND_OUTPUT_MASK, SECOND_TABLES, mix, substitute } from './tables.ts'
import type { NetworkTables } from './tables.ts'

const hex = (text: string): Uint8Array => Uint8Array.from(text.match(/../g)!, b => parseInt(b, 16))

const M1_PAYLOAD = Uint8Array.from([0x02, 0x00, 0x03, 0xbb])
export const M3_LABEL = Uint8Array.from([0x8f, 0x1a, 0x9c])
const DESCRIPTOR_PREFIX = hex('a0449c4d09e4bd7f6ec5d0cc359da7467a')
const DESCRIPTOR_SUFFIX = hex('97b50f84e2155a9c24991cf43a09635547')
const FIXED_BLOCK = hex('afc22ba049effcfbfe67ac5ebef6fbcb')
const FIRST_POSITIONS = [0, 5, 10, 15, 4, 9, 14, 3, 8, 13, 2, 7, 12, 1, 6, 11]
const SECOND_POSITIONS = [0, 13, 10, 7, 4, 1, 14, 11, 8, 5, 2, 15, 12, 9, 6, 3]
const INITIAL_SESSION_KEY = hex('dcdcf3b90b74dcfb867ff76016729051')
const KDF_PREFIX = hex('fa9cad4d4b68268c7ff38899de922e951e')
const KDF_SUFFIX = hex('ec4e275efdf2e83097ae70fbe0003f1c39')
const EKEY_HEADER = Uint8Array.from([0x46, 0x50, 0x4c, 0x59, 0x01, 0x02, 0x01, 0x00, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x00, 0x00, 0x00])

/** The value of the X-Apple-ET header for this FairPlay variant. */
export const FAIRPLAY_ENCRYPTION_TYPE = '32'

export function newRecord(type: number, payloadLength: number): Uint8Array {
  const r = new Uint8Array(12 + payloadLength)
  r.set([0x46, 0x50, 0x4c, 0x59, 3, 1, type, 0])
  new DataView(r.buffer).setUint32(8, payloadLength)
  return r
}

export function validateRecord(record: Uint8Array, type: number, payloadLength: number): void {
  if (record.length !== 12 + payloadLength) throw new Error(`FPLY length ${record.length}, want ${12 + payloadLength}`)
  if (record[0] !== 0x46 || record[1] !== 0x50 || record[2] !== 0x4c || record[3] !== 0x59) throw new Error('not an FPLY record')
  if (record[4] !== 3 || record[5] !== 1 || record[6] !== type || record[7] !== 0) throw new Error('unexpected FPLY version/type')
  const declared = new DataView(record.buffer, record.byteOffset, record.byteLength).getUint32(8)
  if (declared !== payloadLength) throw new Error(`FPLY declared length ${declared}, want ${payloadLength}`)
}

/** Decrypts a 128-byte SAP body with `mode`. */
export function decryptBody(mode: number, body: Uint8Array): Uint8Array {
  const message = new Uint8Array(144)
  message[12] = mode
  message.set(body.subarray(0, 128), 16)
  return decryptMessage(message)
}

/** Modified-MD5 over a padded 320-byte record whose blocks are also SAP-hashed. */
function paddedRecord(prefix: Uint8Array, a: Uint8Array, b: Uint8Array, suffix: Uint8Array): Uint8Array {
  const padded = new Uint8Array(320)
  let o = 0
  for (const part of [prefix, a, b, suffix]) {
    padded.set(part, o)
    o += part.length
  }
  padded[o] = 0x80
  new DataView(padded.buffer).setBigUint64(312, BigInt(o * 8), true)
  return padded
}

export function descriptorForSAP(m3SAP: Uint8Array, m2SAP: Uint8Array): Uint8Array {
  const padded = paddedRecord(DESCRIPTOR_PREFIX, m3SAP, m2SAP, DESCRIPTOR_SUFFIX)
  let state = wordsFromLE(INITIAL_SESSION_KEY)
  let firstFinal = state
  for (let offset = 0; offset < 320; offset += 64) {
    const block = padded.subarray(offset, offset + 64)
    const add = sapHash(block)
    state = state.map((w, i) => (w + readLE32(add, i * 4)) >>> 0)
    state = md5Compress(state, block, CYCLE_MUTATION)
    if (offset === 320 - 64) {
      firstFinal = state
      state = md5Compress(state, block, CYCLE_MUTATION)
    }
  }
  const out = new Uint8Array(20)
  out.set(wordsToBE([firstFinal[0]]), 0)
  out.set(wordsToBE(state), 4)
  return out
}

function masksFor(seed: Uint8Array): Uint8Array[] {
  const state = [0x1d4a4587, 0x92f39fcc, 0x1d87d836, 0xcdc86697]
  const suffix = hex('57d8eecbdefbcf591c27a2cfbeb089')
  const masks: Uint8Array[] = []
  for (let i = 0; i < 9; i++) {
    const block = new Uint8Array(64)
    block.set(seed.subarray(0, 20), 0)
    block[20] = i
    block.set(suffix, 21)
    block[36] = 0x80
    new DataView(block.buffer).setUint32(56, 0x320, true)
    masks.push(wordsToBE(md5Compress(state, block, SWAP_MUTATION)))
  }
  return masks
}

function digest32(left: Uint8Array, right: Uint8Array): Uint8Array {
  const block = new Uint8Array(64)
  block.set(left, 0)
  block.set(right, 16)
  block[32] = 0x80
  new DataView(block.buffer).setUint32(56, 0x100, true)
  return wordsToBE(md5Compress([0xb9f3dcdc, 0xfbdc740b, 0x60f77f86, 0x51907216], block, SWAP_MUTATION))
}

function mixState(tables: NetworkTables, state: Uint8Array, substituted: Uint8Array): void {
  for (let word = 0; word < 4; word++) {
    const o = word * 4
    for (let outByte = 0; outByte < 4; outByte++) {
      let mixed = 0
      for (let inByte = 0; inByte < 4; inByte++) mixed ^= mix(tables.mixColumns[inByte][outByte], substituted[o + inByte])
      state[o + outByte] = mixed
    }
  }
}

function firstNetwork(masks: Uint8Array[]): Uint8Array {
  const state = FIXED_BLOCK.slice()
  for (let i = 0; i < 16; i++) state[i] ^= FIRST_INPUT_MASK[i]
  for (let bank = 0; bank < 9; bank++) {
    const substituted = new Uint8Array(16)
    FIRST_POSITIONS.forEach((input, output) => {
      substituted[output] = substitute(FIRST_TABLES.roundSubstitution[bank][input], state[input])
    })
    mixState(FIRST_TABLES, state, substituted)
    for (let i = 0; i < 16; i++) state[i] ^= masks[bank][i]
  }
  const out = new Uint8Array(16)
  FIRST_POSITIONS.forEach((input, output) => {
    out[output] = substitute(FIRST_TABLES.finalSubstitution[input], state[input])
  })
  return out
}

function secondNetwork(initial: Uint8Array, masks: Uint8Array[]): Uint8Array {
  const state = new Uint8Array(initial)
  for (let bank = 8; bank >= 0; bank--) {
    const substituted = new Uint8Array(16)
    SECOND_POSITIONS.forEach((input, output) => {
      substituted[output] = substitute(SECOND_TABLES.roundSubstitution[bank][output], state[input]) ^ masks[bank][output]
    })
    mixState(SECOND_TABLES, state, substituted)
  }
  const out = new Uint8Array(16)
  SECOND_POSITIONS.forEach((input, output) => {
    out[output] = substitute(SECOND_TABLES.finalSubstitution[output], state[input]) ^ SECOND_OUTPUT_MASK[output]
  })
  return out
}

/** The 20-byte confirmation carried at m3[144:164] and echoed by m4. */
export function exchangeForSAP(m3SAP: Uint8Array, m2SAP: Uint8Array): Uint8Array {
  const masks = masksFor(descriptorForSAP(m3SAP, m2SAP))
  const intermediate = firstNetwork(masks)
  const left = digest32(intermediate, FIXED_BLOCK)
  const whitebox = secondNetwork(left, masks)
  const digest = digest32(left, whitebox)
  const out = new Uint8Array(20)
  out.set(whitebox.subarray(0, 4), 0)
  out.set(digest, 4)
  return out
}

/** AES key that wraps the stream key inside `ekey`. `message` is m3 (its SAP is decrypted here). */
export function deriveWrappingKey(receiverSAP: Uint8Array, message: Uint8Array): Uint8Array {
  const decrypted = decryptMessage(message)
  const material = paddedRecord(KDF_PREFIX, decrypted, receiverSAP, KDF_SUFFIX)
  let state = wordsFromLE(INITIAL_SESSION_KEY)
  for (let offset = 0; offset < 320; offset += 64) {
    const block = material.subarray(offset, offset + 64)
    const modified = md5Compress(state, block, KDF_MUTATION)
    const hashed = sapHash(block)
    state = modified.map((w, i) => (w + readLE32(hashed, i * 4)) >>> 0)
  }
  return wordsToBE(state)
}

function aesBlock(key: Uint8Array, block: Uint8Array, decrypt: boolean): Uint8Array {
  const cipher = decrypt ? createDecipheriv('aes-128-ecb', key, null) : createCipheriv('aes-128-ecb', key, null)
  cipher.setAutoPadding(false)
  return new Uint8Array(Buffer.concat([cipher.update(block), cipher.final()]))
}

function ekeyMac(macKey: Uint8Array, prefix: Uint8Array, rawKey: Uint8Array): Uint8Array {
  return new Uint8Array(createHmac('sha1', macKey).update(prefix).update(rawKey).digest())
}

/** Builds the 72-byte ekey record that wraps `rawKey` for the receiver of this exchange. */
export function wrapKey(receiverSAP: Uint8Array, m3: Uint8Array, rawKey: Uint8Array, mask: Uint8Array): Uint8Array {
  validateRecord(m3, 3, 152)
  if (m3[12] >= MODE_COUNT) throw new Error(`unsupported FairPlay mode ${m3[12]}`)
  if (rawKey.length !== 16 || mask.length < 16) throw new Error('FairPlay keys are 16 bytes')
  const ekey = new Uint8Array(72)
  ekey.set(EKEY_HEADER, 0)
  ekey.set(mask.subarray(0, 16), 16)
  new DataView(ekey.buffer).setUint32(32, 16)
  const masked = rawKey.map((b, i) => b ^ mask[i])
  ekey.set(aesBlock(deriveWrappingKey(receiverSAP, m3), masked, false), 56)
  const macKey = descriptorForSAP(decryptMessage(m3), receiverSAP)
  ekey.set(ekeyMac(macKey, ekey.subarray(0, 36), rawKey), 36)
  return ekey
}

/** The stream master key: the raw FairPlay key, or SHA-512(raw || pair-verify secret)[:16]. */
export function streamMasterKey(rawKey: Uint8Array, secret: Uint8Array | null, mix: boolean): Uint8Array {
  if (!mix || !secret || secret.length === 0) return rawKey
  return new Uint8Array(createHash('sha512').update(rawKey).update(secret).digest().subarray(0, 16))
}

/** Sender half of one FairPlay SAP exchange. */
export class FairPlaySender {
  readonly localSAP: Uint8Array
  remoteSAP: Uint8Array | null = null
  private m3: Uint8Array | null = null

  /** `entropy`: 126 bytes for the local SAP (random by default). */
  constructor(entropy: Uint8Array = randomBytes(126)) {
    if (entropy.length < 126) throw new Error('FairPlay SAP needs 126 bytes of entropy')
    this.localSAP = new Uint8Array(128)
    this.localSAP[1] = 1
    this.localSAP.set(entropy.subarray(0, 126), 2)
  }

  message1(): Uint8Array {
    const m1 = newRecord(1, M1_PAYLOAD.length)
    m1.set(M1_PAYLOAD, 12)
    return m1
  }

  exchangeM3(m2: Uint8Array): Uint8Array {
    validateRecord(m2, 2, 130)
    if (m2[12] !== 2) throw new Error(`invalid m2 payload marker ${m2[12]}`)
    const mode = m2[13]
    if (mode >= MODE_COUNT) throw new Error(`m2 selected unsupported FairPlay mode ${mode}`)
    const m3 = newRecord(3, 152)
    m3[12] = mode
    m3.set(M3_LABEL, 13)
    m3.set(encryptMessage(mode, this.localSAP), 16)
    const remote = decryptBody(mode, m2.subarray(14, 142))
    m3.set(exchangeForSAP(this.localSAP, remote), 144)
    this.remoteSAP = remote
    this.m3 = m3
    return m3.slice()
  }

  confirmM4(m4: Uint8Array): void {
    if (!this.m3) throw new Error('m3 has not been generated')
    validateRecord(m4, 4, 20)
    for (let i = 0; i < 20; i++) if (m4[12 + i] !== this.m3[144 + i]) throw new Error('m4 confirmation does not match m3')
  }

  wrapKey(rawKey: Uint8Array, mask: Uint8Array = randomBytes(16)): Uint8Array {
    if (!this.m3 || !this.remoteSAP) throw new Error('m3 has not been generated')
    return wrapKey(this.remoteSAP, this.m3, rawKey, mask)
  }
}

/** Receiver half (used by tests and the mock receiver). Always selects mode 3, like doubletake's. */
export class FairPlayReceiver {
  readonly receiverSAP: Uint8Array
  readonly mode: number
  private phase = 0
  private m3: Uint8Array | null = null

  constructor(entropy: Uint8Array = randomBytes(126), mode = 3) {
    this.receiverSAP = new Uint8Array(128)
    this.receiverSAP[1] = 1
    this.receiverSAP.set(entropy.subarray(0, 126), 2)
    this.mode = mode
  }

  get complete(): boolean {
    return this.phase === 2
  }

  exchange(request: Uint8Array): Uint8Array {
    if (this.phase === 0) {
      validateRecord(request, 1, M1_PAYLOAD.length)
      if (!M1_PAYLOAD.every((b, i) => request[12 + i] === b)) throw new Error('unsupported m1 capabilities')
      const m2 = newRecord(2, 130)
      m2[12] = 2
      m2[13] = this.mode
      m2.set(encryptMessage(this.mode, this.receiverSAP), 14)
      this.phase = 1
      return m2
    }
    if (this.phase === 1) {
      validateRecord(request, 3, 152)
      if (request[12] !== this.mode) throw new Error('m3 mode does not match')
      if (!M3_LABEL.every((b, i) => request[13 + i] === b)) throw new Error('invalid m3 label')
      const want = exchangeForSAP(decryptMessage(request), this.receiverSAP)
      if (!want.every((b, i) => request[144 + i] === b)) throw new Error('m3 exchange confirmation is invalid')
      this.m3 = new Uint8Array(request)
      this.phase = 2
      const m4 = newRecord(4, 20)
      m4.set(request.subarray(144, 164), 12)
      return m4
    }
    throw new Error('FairPlay SAP exchange is already complete')
  }

  unwrapKey(ekey: Uint8Array): Uint8Array {
    if (!this.m3) throw new Error('FairPlay SAP exchange is not complete')
    if (ekey.length !== 72) throw new Error(`ekey length ${ekey.length}`)
    if (!EKEY_HEADER.every((b, i) => ekey[i] === b)) throw new Error('invalid ekey header')
    if (new DataView(ekey.buffer, ekey.byteOffset, 72).getUint32(32) !== 16) throw new Error('invalid ekey key length')
    const raw = aesBlock(deriveWrappingKey(this.receiverSAP, this.m3), ekey.subarray(56, 72), true).map((b, i) => b ^ ekey[16 + i])
    const mac = ekeyMac(descriptorForSAP(decryptMessage(this.m3), this.receiverSAP), ekey.subarray(0, 36), raw)
    if (!timingSafeEqual(mac, ekey.subarray(36, 56))) throw new Error('FairPlay ekey authentication failed')
    return raw
  }
}
