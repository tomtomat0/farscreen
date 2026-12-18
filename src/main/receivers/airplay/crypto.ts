/**
 * Cryptography for AirPlay pairing and the encrypted HAP channel: SRP-6a (both the legacy
 * 2048-bit/SHA-1 and the HomeKit 3072-bit/SHA-512 variants) on BigInt, Ed25519/X25519 and
 * HKDF from node:crypto, and ChaCha20-Poly1305. Electron's BoringSSL has no
 * 'chacha20-poly1305' cipher, so a pure TypeScript implementation (RFC 8439) is used there.
 */
import { createCipheriv, createDecipheriv, createHash, createPrivateKey, createPublicKey, diffieHellman, hkdfSync,
  randomBytes, sign, timingSafeEqual, verify } from 'node:crypto'

// ---- big integers -----------------------------------------------------------------------------

export const toBig = (b: Buffer): bigint => (b.length === 0 ? 0n : BigInt('0x' + b.toString('hex')))

/** Big-endian bytes without leading zeros. */
export function minBytes(n: bigint): Buffer {
  let s = n.toString(16)
  if (s.length % 2) s = '0' + s
  return Buffer.from(s, 'hex')
}

/** Big-endian bytes left-padded to `len`. */
export function padBytes(n: bigint, len: number): Buffer {
  const b = minBytes(n)
  if (b.length > len) throw new Error('value longer than its field')
  return Buffer.concat([Buffer.alloc(len - b.length), b])
}

export function modPow(base: bigint, exp: bigint, mod: bigint): bigint {
  let result = 1n
  base %= mod
  if (base < 0n) base += mod
  while (exp > 0n) {
    if (exp & 1n) result = (result * base) % mod
    base = (base * base) % mod
    exp >>= 1n
  }
  return result
}

export const hash = (alg: string, ...parts: Buffer[]): Buffer => {
  const h = createHash(alg)
  for (const p of parts) h.update(p)
  return h.digest()
}

// ---- SRP-6a -----------------------------------------------------------------------------------

export interface SrpGroup {
  N: bigint
  g: bigint
  hash: 'sha512' | 'sha1'
}

export const N3072 = BigInt('0x' +
  'FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DD' +
  'EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED' +
  'EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F' +
  '83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B' +
  'E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA0510' +
  '15728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7' +
  'ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200C' +
  'BBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF')

export const N2048 = BigInt('0x' +
  'AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13D' +
  'D52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B8' +
  '55F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481' +
  'F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6' +
  'AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F5475' +
  '9B65E372FCD68EF20FA7111F9E4AFF73')

/** HomeKit / AirPlay 2 pairing. */
export const HAP_GROUP: SrpGroup = { N: N3072, g: 5n, hash: 'sha512' }
/** Legacy AirPlay device verification. */
export const LEGACY_GROUP: SrpGroup = { N: N2048, g: 2n, hash: 'sha1' }

export interface SrpResult {
  /** Session key: 64 bytes (HAP) or 40 bytes (legacy). */
  K: Buffer
  /** Client proof to send. */
  M1: Buffer
  /** Server proof the receiver must answer with. */
  M2: Buffer
}

export interface SrpClient {
  /** Public value A, padded to the length of N. */
  readonly A: Buffer
  finish(salt: Buffer, B: Buffer): SrpResult
}

/**
 * SRP-6a client exactly as HomeKit/AirPlay computes it: k and u hash padded values, M1 hashes
 * minimal A and B, K = H(S) (or the legacy 40-byte interleave). `privateKey` is for test vectors.
 */
export function srpClient(group: SrpGroup, I: string, P: string, options: { legacyK?: boolean; privateKey?: Buffer } = {}): SrpClient {
  const { N, g } = group
  const H = (...p: Buffer[]): Buffer => hash(group.hash, ...p)
  const nLen = minBytes(N).length
  let a: bigint
  let A: bigint
  do {
    a = toBig(options.privateKey ?? randomBytes(32))
    A = modPow(g, a, N)
    // A leading zero byte would make the two M2 conventions in the wild disagree.
  } while (!options.privateKey && (padBytes(A, nLen)[0] === 0 || A === 0n))
  return {
    A: padBytes(A, nLen),
    finish(salt, Bbuf) {
      if (Bbuf.length === 0 || Bbuf.length > nLen) throw new Error('SRP: bad public key length')
      const B = toBig(Bbuf)
      if (B % N === 0n) throw new Error('SRP: bad public key')
      const k = toBig(H(minBytes(N), padBytes(g, nLen)))
      const x = toBig(H(salt, H(Buffer.from(`${I}:${P}`, 'utf8'))))
      const u = toBig(H(padBytes(A, nLen), padBytes(B, nLen)))
      if (u === 0n) throw new Error('SRP: bad scrambler')
      let base = (B - k * modPow(g, x, N)) % N
      if (base < 0n) base += N
      const S = minBytes(modPow(base, a + u * x, N))
      const K = options.legacyK
        ? Buffer.concat([H(S, Buffer.from([0, 0, 0, 0])), H(S, Buffer.from([0, 0, 0, 1]))])
        : H(S)
      const hN = H(minBytes(N))
      const hg = H(minBytes(g))
      const hx = Buffer.from(hN.map((v, i) => v ^ hg[i]!))
      const M1 = H(hx, H(Buffer.from(I, 'utf8')), salt, minBytes(A), minBytes(B), K)
      const M2 = H(minBytes(A), M1, K)
      return { K, M1, M2 }
    },
  }
}

export function sameBytes(a: Buffer | undefined, b: Buffer): boolean {
  return !!a && a.length === b.length && timingSafeEqual(a, b)
}

// ---- curves -----------------------------------------------------------------------------------

const ED_PKCS8 = Buffer.from('302e020100300506032b657004220420', 'hex')
const ED_SPKI = Buffer.from('302a300506032b6570032100', 'hex')
const X_PKCS8 = Buffer.from('302e020100300506032b656e04220420', 'hex')
const X_SPKI = Buffer.from('302a300506032b656e032100', 'hex')

const edPrivate = (seed: Buffer) => createPrivateKey({ key: Buffer.concat([ED_PKCS8, seed]), format: 'der', type: 'pkcs8' })
const xPrivate = (seed: Buffer) => createPrivateKey({ key: Buffer.concat([X_PKCS8, seed]), format: 'der', type: 'pkcs8' })
const rawPublic = (k: ReturnType<typeof createPrivateKey>): Buffer =>
  Buffer.from(createPublicKey(k).export({ format: 'der', type: 'spki' }).subarray(12))

export const edPublicKey = (seed: Buffer): Buffer => rawPublic(edPrivate(seed))
export const edSign = (seed: Buffer, message: Buffer): Buffer => sign(null, message, edPrivate(seed))
export function edVerify(publicKey: Buffer, message: Buffer, signature: Buffer): boolean {
  if (publicKey.length !== 32 || signature.length !== 64) return false
  try {
    return verify(null, message, createPublicKey({ key: Buffer.concat([ED_SPKI, publicKey]), format: 'der', type: 'spki' }), signature)
  } catch {
    return false
  }
}
export const xPublicKey = (seed: Buffer): Buffer => rawPublic(xPrivate(seed))
export function x25519(seed: Buffer, peer: Buffer): Buffer {
  if (peer.length !== 32) throw new Error('bad X25519 public key')
  return diffieHellman({
    privateKey: xPrivate(seed),
    publicKey: createPublicKey({ key: Buffer.concat([X_SPKI, peer]), format: 'der', type: 'spki' }),
  })
}

/** HKDF-SHA512 with ASCII salt and info, 32 bytes out. */
export const hkdf = (ikm: Buffer, salt: string, info: string): Buffer =>
  Buffer.from(hkdfSync('sha512', ikm, Buffer.from(salt, 'ascii'), Buffer.from(info, 'ascii'), 32))

// ---- ChaCha20-Poly1305 ------------------------------------------------------------------------

let nativeChacha: boolean | undefined

function hasNativeChacha(): boolean {
  if (nativeChacha === undefined) {
    try {
      const c = createCipheriv('chacha20-poly1305', Buffer.alloc(32), Buffer.alloc(12), { authTagLength: 16 })
      c.update(Buffer.alloc(1))
      c.final()
      nativeChacha = c.getAuthTag().length === 16
    } catch {
      nativeChacha = false
    }
  }
  return nativeChacha
}

/** For tests: force the pure implementation (false), the native one (true) or auto (undefined). */
export function setNativeChacha(value: boolean | undefined): void {
  nativeChacha = value
}

const rotl = (v: number, n: number): number => ((v << n) | (v >>> (32 - n))) >>> 0

function chachaBlock(key: Uint32Array, counter: number, nonce: Uint32Array, out: Buffer): void {
  const s = new Uint32Array(16)
  s[0] = 0x61707865; s[1] = 0x3320646e; s[2] = 0x79622d32; s[3] = 0x6b206574
  s.set(key, 4)
  s[12] = counter >>> 0
  s.set(nonce, 13)
  const w = Uint32Array.from(s)
  const qr = (a: number, b: number, c: number, d: number): void => {
    w[a] = (w[a]! + w[b]!) >>> 0; w[d] = rotl(w[d]! ^ w[a]!, 16)
    w[c] = (w[c]! + w[d]!) >>> 0; w[b] = rotl(w[b]! ^ w[c]!, 12)
    w[a] = (w[a]! + w[b]!) >>> 0; w[d] = rotl(w[d]! ^ w[a]!, 8)
    w[c] = (w[c]! + w[d]!) >>> 0; w[b] = rotl(w[b]! ^ w[c]!, 7)
  }
  for (let i = 0; i < 10; i++) {
    qr(0, 4, 8, 12); qr(1, 5, 9, 13); qr(2, 6, 10, 14); qr(3, 7, 11, 15)
    qr(0, 5, 10, 15); qr(1, 6, 11, 12); qr(2, 7, 8, 13); qr(3, 4, 9, 14)
  }
  for (let i = 0; i < 16; i++) out.writeUInt32LE((w[i]! + s[i]!) >>> 0, i * 4)
}

const words = (b: Buffer): Uint32Array => {
  const out = new Uint32Array(b.length / 4)
  for (let i = 0; i < out.length; i++) out[i] = b.readUInt32LE(i * 4)
  return out
}

/** ChaCha20 (RFC 8439) keystream XOR starting at block `counter`. */
export function chacha20(key: Buffer, nonce: Buffer, counter: number, data: Buffer): Buffer {
  const k = words(key)
  const n = words(nonce)
  const out = Buffer.alloc(data.length)
  const block = Buffer.alloc(64)
  for (let off = 0; off < data.length; off += 64, counter++) {
    chachaBlock(k, counter, n, block)
    const end = Math.min(64, data.length - off)
    for (let i = 0; i < end; i++) out[off + i] = data[off + i]! ^ block[i]!
  }
  return out
}

const P1305 = (1n << 130n) - 5n

function leBig(b: Buffer): bigint {
  return b.length === 0 ? 0n : BigInt('0x' + Buffer.from(b).reverse().toString('hex'))
}

/** Poly1305 one-time authenticator. */
export function poly1305(otk: Buffer, msg: Buffer): Buffer {
  const r = leBig(otk.subarray(0, 16)) & 0x0ffffffc0ffffffc0ffffffc0fffffffn
  const s = leBig(otk.subarray(16, 32))
  let acc = 0n
  const full = msg.length - (msg.length % 16)
  // Whole blocks: one reversed hex conversion for all of them, then 32 hex digits per block.
  const hex = full ? Buffer.from(msg.subarray(0, full)).reverse().toString('hex') : ''
  for (let i = hex.length; i > 0; i -= 32) {
    acc = ((acc + (BigInt('0x' + hex.slice(i - 32, i)) | (1n << 128n))) * r) % P1305
  }
  if (full < msg.length) {
    const chunk = msg.subarray(full)
    acc = ((acc + (leBig(chunk) | (1n << BigInt(chunk.length * 8)))) * r) % P1305
  }
  acc = (acc + s) & ((1n << 128n) - 1n)
  const tag = Buffer.alloc(16)
  for (let i = 0; i < 16; i++) {
    tag[i] = Number(acc & 0xffn)
    acc >>= 8n
  }
  return tag
}

function macData(aad: Buffer, ct: Buffer): Buffer {
  const pad = (n: number): Buffer => Buffer.alloc((16 - (n % 16)) % 16)
  const lens = Buffer.alloc(16)
  lens.writeBigUInt64LE(BigInt(aad.length), 0)
  lens.writeBigUInt64LE(BigInt(ct.length), 8)
  return Buffer.concat([aad, pad(aad.length), ct, pad(ct.length), lens])
}

export class AuthError extends Error {
  constructor() {
    super('authentication tag mismatch')
    this.name = 'AuthError'
  }
}

/** ChaCha20-Poly1305 encryption; returns ciphertext followed by the 16-byte tag. */
export function seal(key: Buffer, nonce: Buffer, plain: Buffer, aad?: Buffer): Buffer {
  if (hasNativeChacha()) {
    const c = createCipheriv('chacha20-poly1305', key, nonce, { authTagLength: 16 })
    if (aad) c.setAAD(aad, { plaintextLength: plain.length })
    return Buffer.concat([c.update(plain), c.final(), c.getAuthTag()])
  }
  const otk = chacha20(key, nonce, 0, Buffer.alloc(32))
  const ct = chacha20(key, nonce, 1, plain)
  return Buffer.concat([ct, poly1305(otk, macData(aad ?? Buffer.alloc(0), ct))])
}

/** ChaCha20-Poly1305 decryption. Throws AuthError when the tag does not match. */
export function open(key: Buffer, nonce: Buffer, boxed: Buffer, aad?: Buffer): Buffer {
  if (boxed.length < 16) throw new AuthError()
  const ct = boxed.subarray(0, boxed.length - 16)
  const tag = boxed.subarray(boxed.length - 16)
  if (hasNativeChacha()) {
    try {
      const d = createDecipheriv('chacha20-poly1305', key, nonce, { authTagLength: 16 })
      if (aad) d.setAAD(aad, { plaintextLength: ct.length })
      d.setAuthTag(tag)
      return Buffer.concat([d.update(ct), d.final()])
    } catch {
      throw new AuthError()
    }
  }
  const otk = chacha20(key, nonce, 0, Buffer.alloc(32))
  if (!timingSafeEqual(poly1305(otk, macData(aad ?? Buffer.alloc(0), ct)), tag)) throw new AuthError()
  return chacha20(key, nonce, 1, ct)
}

/** 4 zero bytes + 8 ASCII characters, e.g. "PS-Msg05". */
export const namedNonce = (name: string): Buffer => Buffer.concat([Buffer.alloc(4), Buffer.from(name, 'ascii')])

export function counterNonce(n: bigint): Buffer {
  const b = Buffer.alloc(12)
  b.writeBigUInt64LE(n, 4)
  return b
}

/** Upper bound of undecrypted bytes we hold for one direction. */
const MAX_PENDING = 2 * 1024 * 1024

/** HAP session framing: [len u16 LE][ciphertext][tag], counter nonces per direction. */
export class HapCipher {
  private out = 0n
  private inn = 0n
  private rx: Buffer = Buffer.alloc(0)
  private readonly outKey: Buffer
  private readonly inKey: Buffer

  constructor(outKey: Buffer, inKey: Buffer) {
    this.outKey = outKey
    this.inKey = inKey
  }

  encrypt(plain: Buffer): Buffer {
    const parts: Buffer[] = []
    for (let o = 0; o < plain.length; o += 1024) {
      const chunk = plain.subarray(o, o + 1024)
      const len = Buffer.alloc(2)
      len.writeUInt16LE(chunk.length)
      parts.push(len, seal(this.outKey, counterNonce(this.out++), chunk, len))
    }
    return Buffer.concat(parts)
  }

  /** Returns the plaintext of all complete frames. Throws AuthError (fatal) on a bad frame. */
  decrypt(data: Buffer): Buffer {
    this.rx = this.rx.length ? Buffer.concat([this.rx, data]) : data
    if (this.rx.length > MAX_PENDING) throw new AuthError()
    const parts: Buffer[] = []
    while (this.rx.length >= 2) {
      const n = this.rx.readUInt16LE(0)
      if (n === 0) throw new AuthError()
      if (this.rx.length < 2 + n + 16) break
      parts.push(open(this.inKey, counterNonce(this.inn++), this.rx.subarray(2, 2 + n + 16), this.rx.subarray(0, 2)))
      this.rx = this.rx.subarray(2 + n + 16)
    }
    return Buffer.concat(parts)
  }
}

// ---- legacy device verification ----------------------------------------------------------------

/** Encrypts our Ed25519 public key for legacy pair-setup step 3 (AES-128-GCM, 16-byte IV). */
export function legacySetupSeal(K: Buffer, authPub: Buffer): { epk: Buffer; authTag: Buffer } {
  const key = hash('sha512', Buffer.from('Pair-Setup-AES-Key', 'ascii'), K).subarray(0, 16)
  const iv = Buffer.from(hash('sha512', Buffer.from('Pair-Setup-AES-IV', 'ascii'), K).subarray(0, 16))
  iv[15] = (iv[15]! + 1) & 0xff
  const c = createCipheriv('aes-128-gcm', key, iv)
  const epk = Buffer.concat([c.update(authPub), c.final()])
  return { epk, authTag: c.getAuthTag() }
}

/** Legacy pair-verify step 2: our signature encrypted with AES-128-CTR after skipping 64 bytes. */
export function legacyVerifySeal(seed: Buffer, verifyPub: Buffer, atvPub: Buffer, atvData: Buffer, verifySeed = seed): Buffer {
  const shared = x25519(verifySeed, atvPub)
  const key = hash('sha512', Buffer.from('Pair-Verify-AES-Key', 'ascii'), shared).subarray(0, 16)
  const iv = hash('sha512', Buffer.from('Pair-Verify-AES-IV', 'ascii'), shared).subarray(0, 16)
  const signature = edSign(seed, Buffer.concat([verifyPub, atvPub]))
  const ctr = createCipheriv('aes-128-ctr', key, iv)
  ctr.update(atvData)
  return ctr.update(signature)
}
