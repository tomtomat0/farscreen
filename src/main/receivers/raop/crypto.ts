/**
 * et=1 audio encryption: a per-session AES-128 key, wrapped with RSA-OAEP (SHA-1) for the
 * well-known AirPort Express public key. Each packet is AES-CBC encrypted from the session IV;
 * trailing bytes that do not fill a 16-byte block stay in the clear.
 */
import { constants, createCipheriv, createPublicKey, generateKeyPairSync, publicEncrypt, randomBytes } from 'node:crypto'
import type { KeyObject } from 'node:crypto'

/**
 * Modulus of the AirPort Express public key (exponent 65537). Checked against libraop
 * src/raop_client.c (identical base64) and owntone src/outputs/raop.c `raop_rsa_pubkey`
 * (first and last 32 bytes identical); SHA-256 of the 256 bytes is
 * bcab8f192eb454017f0cad661cb3da4b58ead76d09737eb8ad9dcd9a565791d0.
 */
export const AIRPORT_RSA_MODULUS_B64 =
  '59dE8qLieItsH1WgjrcFRKj6eUWqi+bGLOX1HL3U3GhC/j0Qg90u3sG/1CUtwC5vOYvfDmFI6oSFXi5ELabWJmT2dKHzBJKa3k9ok+8t9ucRqMd6DZHJ2YCCLlDR' +
  'KSKv6kDqnw4UwPdpOMXziC/AMj3Z/lUVX1G7WSHCAWKf1zNS1eLvqr+boEjXuBOitnZ/bDzPHrTOZz0Dew0uowxf/+sG+NCK3eQJVxqcaJ/vEHKIVd2M+5qL71yJ' +
  'Q+87X6oV3eaYvt3zWZYD6z5vYTcrtij2VZ9Zmni/UAaHqn9JdsBWLUEpVviYnhimNVvYFZeCXg/IdTQ+x4IRdiXNv5hEew=='

let airportKey: KeyObject | null = null

export function airportPublicKey(): KeyObject {
  airportKey ??= createPublicKey({
    format: 'jwk',
    key: { kty: 'RSA', n: Buffer.from(AIRPORT_RSA_MODULUS_B64, 'base64').toString('base64url'), e: 'AQAB' },
  })
  return airportKey
}

const b64NoPad = (b: Buffer): string => b.toString('base64').replace(/=+$/, '')

export interface AudioCipher {
  /** SDP attribute lines (with CRLF) carrying the wrapped key and the IV. */
  readonly sdpLines: string
  encrypt(payload: Buffer): Buffer
}

export function createAudioCipher(publicKey: KeyObject = airportPublicKey()): AudioCipher {
  const key = randomBytes(16)
  const iv = randomBytes(16)
  const wrapped = publicEncrypt({ key: publicKey, padding: constants.RSA_PKCS1_OAEP_PADDING, oaepHash: 'sha1' }, key)
  return {
    sdpLines: `a=rsaaeskey:${b64NoPad(wrapped)}\r\na=aesiv:${b64NoPad(iv)}\r\n`,
    encrypt(payload: Buffer): Buffer {
      const n16 = payload.length & ~15
      if (n16 === 0) return payload
      const c = createCipheriv('aes-128-cbc', key, iv)
      c.setAutoPadding(false)
      return Buffer.concat([c.update(payload.subarray(0, n16)), c.final(), payload.subarray(n16)])
    },
  }
}

/** Raw 32-byte X25519 public key for POST /auth-setup ("continue unencrypted"). */
export function authSetupBody(): Buffer {
  const { publicKey } = generateKeyPairSync('x25519')
  const x = publicKey.export({ format: 'jwk' }).x ?? ''
  return Buffer.concat([Buffer.from([0x01]), Buffer.from(x, 'base64url')])
}
