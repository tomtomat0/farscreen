/**
 * Runs the TypeScript version on random inputs and writes what it answers, for the tests
 * `agrees_with_the_typescript_version` of the crates crypto and fairplay. From the main folder:
 *
 *   node rust/crates/crypto/tests/cross.mjs crypto 3 rust/crates/crypto/tests/data/cross.txt
 *   node rust/crates/crypto/tests/cross.mjs fairplay 8 rust/crates/fairplay/tests/data/cross.txt
 *
 * To compare with fresh inputs, write to another place and name the file in FARSCREEN_CROSS_CRYPTO
 * or FARSCREEN_CROSS_FAIRPLAY. One case per line: name, inputs, " = ", results. Bytes are hex and
 * "-" is an empty field.
 */
import { randomBytes, randomInt } from 'node:crypto'
import { writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { build } from 'esbuild'

const [suite, rounds, target] = process.argv.slice(2)
const receivers = join(dirname(fileURLToPath(import.meta.url)), '../../../../src/main/receivers')

async function load(file) {
  const result = await build({ entryPoints: [join(receivers, file)], bundle: true, platform: 'node', format: 'esm', write: false })
  return import('data:text/javascript;base64,' + Buffer.from(result.outputFiles[0].contents).toString('base64'))
}

const lines = []
const hex = v => (typeof v === 'number' ? String(v) : Buffer.from(v).toString('hex') || '-')
const add = (name, inputs, outputs) => lines.push(`${[name, ...inputs.map(hex)].join(' ')} = ${outputs.map(hex).join(' ')}`)
const text = length => randomBytes(length).toString('base64').slice(0, length)

async function fairplay() {
  const p = await load('airplay/mirror/fairplay/primitives.ts')
  const f = await load('airplay/mirror/fairplay/fpsap.ts')
  const m3For = (mode, sap) => {
    const m3 = f.newRecord(3, 152)
    m3[12] = mode
    m3.set(p.encryptMessage(mode, sap), 16)
    return m3
  }
  for (let round = 0; round < rounds; round++) {
    const mode = round % 4
    for (const mutation of [0, 1, 2]) {
      const [state, block] = [randomBytes(16), randomBytes(64)]
      const out = Buffer.alloc(16)
      p.md5Compress(p.wordsFromLE(state), block, mutation).forEach((word, i) => out.writeUInt32LE(word, i * 4))
      add('md5', [mutation, state, block], [out])
    }
    for (let i = 0; i < 4; i++) {
      const block = randomBytes(64)
      add('sap', [block], [p.sapHash(block)])
    }
    const [sender, receiver, raw, mask] = [randomBytes(128), randomBytes(128), randomBytes(16), randomBytes(16)]
    add('message', [mode, sender], [p.encryptMessage(mode, sender)])
    add('exchange', [sender, receiver],
      [f.descriptorForSAP(sender, receiver), f.exchangeForSAP(sender, receiver), f.deriveWrappingKey(receiver, m3For(mode, sender))])
    add('wrap', [sender, receiver, raw, mask], [f.wrapKey(receiver, m3For(mode, sender), raw, mask)])
    const [ours, theirs] = [randomBytes(126), randomBytes(126)]
    const [from, to] = [new f.FairPlaySender(ours), new f.FairPlayReceiver(theirs, mode)]
    const m1 = from.message1()
    const m2 = to.exchange(m1)
    const m3 = from.exchangeM3(m2)
    add('session', [mode, ours, theirs], [m1, m2, m3, to.exchange(m3)])
    const secret = randomBytes(32)
    add('master', [raw, secret], [f.streamMasterKey(raw, secret, true)])
  }
}

/** The receiver's public value, from the same numbers as the client's. */
function serverB(c, group, user, password, salt, secret) {
  const length = c.minBytes(group.N).length
  const k = c.toBig(c.hash(group.hash, c.minBytes(group.N), c.padBytes(group.g, length)))
  const x = c.toBig(c.hash(group.hash, salt, c.hash(group.hash, Buffer.from(`${user}:${password}`))))
  return c.padBytes((k * c.modPow(group.g, x, group.N) + c.modPow(group.g, c.toBig(secret), group.N)) % group.N, length)
}

async function crypto() {
  const c = await load('airplay/crypto.ts')
  const wire = await load('airplay/wire.ts')
  const packets = await load('raop/packets.ts')
  for (let round = 0; round < rounds; round++) {
    for (const [name, group, legacyK] of [['srp-homekit', c.HAP_GROUP, false], ['srp-legacy', c.LEGACY_GROUP, true]]) {
      // With umlauts, since a password may have them.
      const [user, password] = [text(16), round % 2 ? String(randomInt(1e4)).padStart(4, '0') : `${text(12)} äöü✓`]
      const [salt, secret] = [randomBytes(16), randomBytes(32)]
      // Any number is a possible answer, also a short one.
      const B = round % 3 === 2 ? randomBytes(randomInt(1, 256)) : serverB(c, group, user, password, salt, randomBytes(32))
      const client = c.srpClient(group, user, password, { legacyK, privateKey: secret })
      const r = client.finish(salt, B)
      add(name, [Buffer.from(user), Buffer.from(password), secret, salt, B], [client.A, r.K, r.M1, r.M2])
    }
    const [salt, info] = [text(randomInt(1, 40)), text(randomInt(1, 60))]
    const ikm = randomBytes(randomInt(1, 100))
    add('hkdf', [ikm, Buffer.from(salt), Buffer.from(info)], [c.hkdf(ikm, salt, info)])

    const [key, nonce] = [randomBytes(32), randomBytes(12)]
    for (const length of [0, 1, 64, randomInt(2000)]) {
      const [plain, aad] = [randomBytes(length), randomBytes(randomInt(20))]
      // The implementation in plain TypeScript, so the two sides share no library.
      c.setNativeChacha(false)
      add('seal', [key, nonce, plain, aad], [c.seal(key, nonce, plain, aad)])
      c.setNativeChacha(undefined)
    }
    const cipher = new c.HapCipher(key, key)
    const messages = [1, 1023, 1024, 1025, 0, randomInt(4000)].map(length => randomBytes(length))
    // The inputs repeat bytes of one block to keep the file short.
    const seed = randomBytes(16)
    const stretched = messages.map(m => Buffer.alloc(m.length, seed))
    lines.push(`frames ${hex(key)} ${hex(seed)} ${stretched.map(m => m.length).join(' ')} = ` +
      hex(c.hash('sha512', ...stretched.map(m => cipher.encrypt(m)))))

    const [edSeed, xSeed, peerSeed, message] = [randomBytes(32), randomBytes(32), randomBytes(32), randomBytes(randomInt(200))]
    add('ed25519', [edSeed, message], [c.edPublicKey(edSeed), c.edSign(edSeed, message)])
    const peer = c.xPublicKey(peerSeed)
    add('x25519', [xSeed, peer], [c.xPublicKey(xSeed), c.x25519(xSeed, peer)])
    const sessionKey = randomBytes(40)
    const { epk, authTag } = c.legacySetupSeal(sessionKey, c.edPublicKey(edSeed))
    add('legacy-setup', [sessionKey, c.edPublicKey(edSeed)], [epk, authTag])
    const data = randomBytes(64)
    add('legacy-verify', [edSeed, xSeed, peer, data], [c.legacyVerifySeal(edSeed, c.xPublicKey(xSeed), peer, data, xSeed)])

    const { createCipheriv } = await import('node:crypto')
    const [aesKey, iv] = [randomBytes(16), randomBytes(16)]
    for (const length of [0, 15, 16, randomInt(1500)]) {
      // As in raop/crypto.ts, whose key cannot be chosen from outside.
      const plain = randomBytes(length)
      const whole = length & ~15
      const cbc = createCipheriv('aes-128-cbc', aesKey, iv).setAutoPadding(false)
      add('cbc', [aesKey, iv, plain], [Buffer.concat([cbc.update(plain.subarray(0, whole)), cbc.final(), plain.subarray(whole)])])
    }
    // As AesPictures in airplay/mirror/stream.ts: the key stream goes on from picture to picture.
    const ctr = createCipheriv('aes-128-ctr', aesKey, iv)
    const pictures = [randomBytes(randomInt(40)), randomBytes(randomInt(40)), randomBytes(100)]
    add('ctr', [aesKey, iv, ...pictures], pictures.map(picture => ctr.update(picture)))

    const o = { username: text(6), realm: text(9), nonce: text(20), method: 'POST', uri: '/play', password: `${text(8)}ß` }
    const fields = [o.username, o.realm, o.nonce, o.method, o.uri, o.password].map(v => Buffer.from(v))
    add('digest', fields,
      [packets.digestResponse(o), packets.digestResponse({ ...o, upper: true }), wire.digestHeader(o)].map(v => Buffer.from(v)))
  }
}

await { fairplay, crypto }[suite]()
const origin = suite === 'fairplay' ? '# SPDX-License-Identifier: LGPL-3.0-or-later\n' : ''
writeFileSync(target, `${origin}# Made by crypto/tests/cross.mjs from random inputs.\n${lines.join('\n')}\n`)
console.log(`${lines.length} cases`)
