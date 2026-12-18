/** Research spec section 9 test vectors, ChaCha20-Poly1305 (RFC 8439), TLV8 and plist codecs. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createHash, randomBytes } from 'node:crypto'
import {
  HAP_GROUP, HapCipher, LEGACY_GROUP, chacha20, edPublicKey, edSign, edVerify, hkdf, legacySetupSeal, legacyVerifySeal, minBytes,
  modPow, namedNonce, open, padBytes, poly1305, seal, setNativeChacha, srpClient, toBig, x25519, xPublicKey,
} from '../../src/main/receivers/airplay/crypto.ts'
import { TLV, opackName, tlvDecode, tlvEncode } from '../../src/main/receivers/airplay/tlv8.ts'
import { Real, decodeBplist, encodeBplist, parsePlist, parseTextParameters, parseXmlPlist, real } from '../../src/main/receivers/airplay/plist.ts'
import { hasBit, parseFeatures, profileOf } from '../../src/main/receivers/airplay/profile.ts'
import { digestHeader, parseChallenge } from '../../src/main/receivers/airplay/wire.ts'
import { timingReply, unwrapCommand, wrapCommand } from '../../src/main/receivers/airplay/ap2.ts'

const h = (s: string): Buffer => Buffer.from(s, 'hex')
const sha256 = (b: Buffer): string => createHash('sha256').update(b).digest('hex')
const H = (alg: string, ...p: Buffer[]): Buffer => {
  const x = createHash(alg)
  for (const b of p) x.update(b)
  return x.digest()
}

/** Server side B = (k*v + g^b) mod N, computed here independently of the client code. */
function serverB(group: typeof HAP_GROUP, I: string, P: string, salt: Buffer, b: Buffer): Buffer {
  const nLen = minBytes(group.N).length
  const k = toBig(H(group.hash, minBytes(group.N), padBytes(group.g, nLen)))
  const x = toBig(H(group.hash, salt, H(group.hash, Buffer.from(`${I}:${P}`))))
  const v = modPow(group.g, x, group.N)
  return padBytes((k * v + modPow(group.g, toBig(b), group.N)) % group.N, nLen)
}

test('9.1 HAP SRP (3072-bit, SHA-512) reproduces K, M1, M2', () => {
  const salt = h('c6d36e8654715ad819c88eef350f96f7')
  const a = h('8ddc5d425952181b5845de2d1c048a2271fbe54fbe0acf87a474f9731b674f00')
  const b = h('e4afd3e135a26a56d37fb4003fef3375ac6bb19d3441f3d46288bbbf1cf37b70')
  const client = srpClient(HAP_GROUP, 'Pair-Setup', '3939', { privateKey: a })
  assert.equal(client.A.subarray(0, 16).toString('hex'), '981e3154227eba0766abdffd2009bd22')
  assert.equal(sha256(client.A), '96afdcd25080693999ee92b00a0a3d6a8c59a3c8b760adc70a79c43c6b84a149')
  const B = serverB(HAP_GROUP, 'Pair-Setup', '3939', salt, b)
  assert.equal(B.subarray(0, 16).toString('hex'), 'f900c0e7847189f3017e295f04240bbe')
  assert.equal(sha256(B), '6871fba024685535e3195efbe618f55803cc703d52acf0f89484d46f12abb745')
  const r = client.finish(salt, B)
  assert.equal(r.K.toString('hex'), '901efd94f7688d017de8eaecb39fd912fe444af604a97cf39ee42f33c9c64990aa94c30fd83f3316e40d1c6fca8e39c6e9f617cf9ec45f150dd0760f51444cba')
  assert.equal(r.M1.toString('hex'), '15d37e81af2db402ccb5a8a118d4d2ff9d4c091deda1acce18b244783b5261c4baf3937c5a812d6f72bb97536d3a327e785234afb6e8bd7f6acf50af14073e2d')
  assert.equal(r.M2.toString('hex'), '2fea270fd4708233a0462609cea6e3951056e254100a0b560ed16c1c4ae669b341510d1543272994648a9b706efa64e904719d9ab914a1ed0c79a2029e02c4d9')
})

test('9.2 HKDF-SHA512 key table', () => {
  const K = h('901efd94f7688d017de8eaecb39fd912fe444af604a97cf39ee42f33c9c64990aa94c30fd83f3316e40d1c6fca8e39c6e9f617cf9ec45f150dd0760f51444cba')
  const rows: Array<[string, string, string]> = [
    ['Control-Salt', 'Control-Write-Encryption-Key', '3aac43e1e5157af4fb3868cf049a2f5c9d45e911d56bc6bbdfc98c285166454f'],
    ['Control-Salt', 'Control-Read-Encryption-Key', '072c2f9e6effe6117b1a2477b853ec28fc918e426b21e91665bda2075fc0dc96'],
    ['Events-Salt', 'Events-Write-Encryption-Key', '2954f98dbc477a24be5c7d09ff8a1c427a96faa556653e0329bc90513a9f6913'],
    ['Events-Salt', 'Events-Read-Encryption-Key', '4712e4b627e789ec586344df12559939de7e7c12fae43b266e0d7edd6aee2337'],
    ['Pair-Setup-Encrypt-Salt', 'Pair-Setup-Encrypt-Info', '406645761b8ff21b659b561b7d7cbee913f844749b447104226d80ad77129344'],
    ['Pair-Setup-Controller-Sign-Salt', 'Pair-Setup-Controller-Sign-Info', '4f7724b99fd04faa80c6267795d026ceaf2492de275aefdd2424f1d781cec444'],
    ['Pair-Setup-Accessory-Sign-Salt', 'Pair-Setup-Accessory-Sign-Info', '3c07be2ad79755d5d41d219c25a9c634ba44c6bb0a11b9d3ab0a1941c12ccaa5'],
  ]
  for (const [salt, info, want] of rows) assert.equal(hkdf(K, salt, info).toString('hex'), want, `${salt}/${info}`)
})

for (const native of [true, false]) {
  test(`9.3 encrypted framing and named-nonce seal (${native ? 'node:crypto' : 'pure TypeScript'} ChaCha20-Poly1305)`, () => {
    setNativeChacha(native ? undefined : false)
    try {
      const key = h('3aac43e1e5157af4fb3868cf049a2f5c9d45e911d56bc6bbdfc98c285166454f')
      const cipher = new HapCipher(key, key)
      const plain = Buffer.from('GET /info RTSP/1.0\r\nCSeq: 0\r\n\r\n', 'ascii')
      const f0 = cipher.encrypt(plain)
      const f1 = cipher.encrypt(plain)
      assert.equal(f0.toString('hex'), '1f006944a689cd19c54aca4be5dbb0593865a178a4086bbad444aaca288510a244729c1b3c65adec8efdba601af1815f6b')
      assert.equal(f1.toString('hex'), '1f008850bd59fbb8d4bded543dd579e7bdba0fd232fe20138475714b50ef102165f87ee7945b4ee8ea57bbcd2fc098f123')
      // The reader accepts frames split anywhere.
      const reader = new HapCipher(key, key)
      const both = Buffer.concat([f0, f1])
      const out = Buffer.concat([reader.decrypt(both.subarray(0, 5)), reader.decrypt(both.subarray(5, 50)), reader.decrypt(both.subarray(50))])
      assert.equal(out.toString('ascii'), plain.toString('ascii').repeat(2))
      const psKey = h('406645761b8ff21b659b561b7d7cbee913f844749b447104226d80ad77129344')
      assert.equal(seal(psKey, namedNonce('PS-Msg05'), h('0103616263')).toString('hex'), '73c5d192e1af318c14ef51d8c12d716d654a4021d1')
      assert.deepEqual(open(psKey, namedNonce('PS-Msg05'), h('73c5d192e1af318c14ef51d8c12d716d654a4021d1')), h('0103616263'))
      const bad = h('73c5d192e1af318c14ef51d8c12d716d654a4021d0')
      assert.throws(() => open(psKey, namedNonce('PS-Msg05'), bad))
      // Long messages are split into 1024-byte frames.
      const big = randomBytes(3000)
      const reader2 = new HapCipher(key, key)
      const framed = new HapCipher(key, key).encrypt(big)
      assert.equal(framed.length, 3000 + 3 * 18)
      assert.deepEqual(reader2.decrypt(framed), big)
    } finally {
      setNativeChacha(undefined)
    }
  })
}

test('pure ChaCha20-Poly1305 matches RFC 8439 2.8.2 and node:crypto', () => {
  const key = h('808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f')
  const nonce = h('070000004041424344454647')
  const aad = h('50515253c0c1c2c3c4c5c6c7')
  const plain = Buffer.from("Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.")
  setNativeChacha(false)
  try {
    const boxed = seal(key, nonce, plain, aad)
    assert.equal(boxed.subarray(boxed.length - 16).toString('hex'), '1ae10b594f09e26a7e902ecbd0600691')
    assert.equal(boxed.subarray(0, 16).toString('hex'), 'd31a8d34648e60db7b86afbc53ef7ec2')
    assert.deepEqual(open(key, nonce, boxed, aad), plain)
    for (let i = 0; i < 20; i++) {
      const k = randomBytes(32), n = randomBytes(12), p = randomBytes(i * 37), a = randomBytes(i % 5)
      setNativeChacha(false)
      const mine = seal(k, n, p, a)
      setNativeChacha(undefined)
      assert.deepEqual(seal(k, n, p, a), mine)
    }
  } finally {
    setNativeChacha(undefined)
  }
  // RFC 8439 2.5.2 Poly1305 and 2.4.2 ChaCha20 block counter 1
  const tag = poly1305(h('85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b'), Buffer.from('Cryptographic Forum Research Group'))
  assert.equal(tag.toString('hex'), 'a8061dc1305136c6c22b8baf0c0127a9')
  const ks = chacha20(h('000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f'), h('000000000000004a00000000'), 1, Buffer.from("Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it."))
  assert.equal(ks.subarray(0, 16).toString('hex'), '6e2e359a2568f98041ba0728dd0d6981')
})

test('9.4 Ed25519 and X25519', () => {
  const seed = h('2cc3ae1dd308700548797fd3670b8cb1b4ae1d2f2abcb370db3d0658ee7bf37e')
  const pub = edPublicKey(seed)
  assert.equal(pub.toString('hex'), 'f36cd56deed2c796de8231050bd23224462f2d1724cf7aa54d0de75f7cc06f0e')
  const sig = edSign(seed, Buffer.from('farscreen'))
  assert.equal(sig.toString('hex'), 'a83ac554a4e5d9f20ed50851e62fbe91bcfb7e1208d4df0d834f56b1ba3fbfd1eaa56370efcd5eeb3deb5e09a16299a0da41df42e86bef008ba9bf655c47b00d')
  assert.ok(edVerify(pub, Buffer.from('farscreen'), sig))
  assert.ok(!edVerify(pub, Buffer.from('farscreeN'), sig))
  assert.ok(!edVerify(pub.subarray(1), Buffer.from('farscreen'), sig))
  const privA = h('cddb393ba248bf17d41637104bc49a0282fd9440dd0f378cf64e2166cf539ecb')
  const privB = h('30ecabc715082e700f645ff6e69981037970929e9c3b3be2aa9e8152bb3c7a11')
  assert.equal(xPublicKey(privA).toString('hex'), '5799b2d1efbf86fa9bf48766a17f71d013c31811f952009d4520e51665a5ef7d')
  assert.equal(xPublicKey(privB).toString('hex'), '4bbad188d8607b99b5a8eef52efd79d4a36582bc339cb3e50ea2ee7541e9996f')
  const shared = x25519(privA, xPublicKey(privB))
  assert.equal(shared.toString('hex'), '53936ea528a383dc87b661969bb15bd3e0d81b87434d9bf5a04ca4e80dd0041d')
  assert.deepEqual(x25519(privB, xPublicKey(privA)), shared)
  assert.equal(hkdf(shared, 'Pair-Verify-Encrypt-Salt', 'Pair-Verify-Encrypt-Info').toString('hex'), 'bf280d593cc27853b71016eee293293a2099282385d199808eb6b47c05d04de2')
})

test('9.5 legacy pairing (2048-bit, SHA-1) and its AES steps', () => {
  const salt = h('d6ea30e0fe083599e3d44d125849750e')
  const a = h('23c21716b373c9068257272b2f281ee82bf4d0f7bb7f078b6f6d031462f4ed3d')
  const b = h('1050320d365c165e130cdf05c5064b3b75e313b15825de69a79b03ee49d5009a')
  const client = srpClient(LEGACY_GROUP, 'A1B2C3D4E5F60718', '1234', { privateKey: a, legacyK: true })
  assert.equal(sha256(client.A), '5f42926780899f4b469df71f0ccd9622b50ab8235ae639d880762564018a03a7')
  const B = serverB(LEGACY_GROUP, 'A1B2C3D4E5F60718', '1234', salt, b)
  assert.equal(sha256(B), '70b8f1149c258d05bb64f8155c6254e2d4fede625074c1e237300b6845cbac1f')
  const r = client.finish(salt, B)
  assert.equal(r.K.toString('hex'), 'fc6faecc67c9d12c6f8534de81b5b14734e9a5af335ee9cb0c0f447b5918afb7a088fd33e9ce6f41')
  assert.equal(r.M1.toString('hex'), 'f60013d04967f4849764ca173b6488705ec93f08')
  assert.equal(r.M2.toString('hex'), '707062e16cd2346fe2270c6706968a43ce0c6cf9')
  const seed = h('2cc3ae1dd308700548797fd3670b8cb1b4ae1d2f2abcb370db3d0658ee7bf37e')
  const { epk, authTag } = legacySetupSeal(r.K, edPublicKey(seed))
  assert.equal(epk.toString('hex'), '8b0ec2b199342449009a07d15cea84dd56f40c48da1d925f562075180d4c8036')
  assert.equal(authTag.toString('hex'), 'bc7e88c7979f987d59dc153fa9c01b33')
  const privA = h('cddb393ba248bf17d41637104bc49a0282fd9440dd0f378cf64e2166cf539ecb')
  const pubA = xPublicKey(privA)
  const pubB = h('4bbad188d8607b99b5a8eef52efd79d4a36582bc339cb3e50ea2ee7541e9996f')
  const atvData = h('38fba6918686c252484f7b75739f01f875193faeb8139a17f3bd6697fc3dfe808e888f8071b2e9e8cead22782b35ff0bb4fc490efc8b94746aaf183040a06a27')
  assert.equal(edSign(seed, Buffer.concat([pubA, pubB])).toString('hex'),
    'ea391576ffe0b787fc74ead9e8b6dd1b6b76eb5295c15982f24a934a779da2bc35e3c9d5fec2f623e3df3af5c8c9fb3bb471988f0194e7c813282d38e0fdee0d')
  assert.equal(legacyVerifySeal(seed, pubA, pubB, atvData, privA).toString('hex'),
    '2668c3b4734f41801a020751522b559ce60df19d00eb7cfe8fe955ec029155cb9a0d78a6a221aa9616a1397d62130e3fbc350b552cab8258f48ce12a0042f6c2')
})

test('SRP rejects a zero or oversized public key', () => {
  const c = srpClient(HAP_GROUP, 'Pair-Setup', '1111')
  assert.throws(() => c.finish(randomBytes(16), Buffer.alloc(384)))
  assert.throws(() => c.finish(randomBytes(16), padBytes(HAP_GROUP.N, 384)))
  assert.throws(() => c.finish(randomBytes(16), Buffer.alloc(385, 1)))
  assert.notEqual(c.A[0], 0)
})

test('TLV8 splits long values, joins them again and rejects truncation', () => {
  const long = randomBytes(384)
  const enc = tlvEncode([[TLV.state, Buffer.from([3])], [TLV.publicKey, long], [TLV.separator, Buffer.alloc(0)]])
  assert.equal(enc.length, 3 + 2 + 255 + 2 + 129 + 2)
  const map = tlvDecode(enc)
  assert.deepEqual(map.get(TLV.publicKey), long)
  assert.deepEqual(map.get(TLV.state), Buffer.from([3]))
  assert.throws(() => tlvDecode(enc.subarray(0, enc.length - 3)))
  assert.throws(() => tlvDecode(Buffer.from([1])))
  assert.equal(opackName('Desk PC').toString('hex'), 'e1446e616d6547' + Buffer.from('Desk PC').toString('hex'))
  assert.ok(opackName('x'.repeat(60)).length <= 7 + 32)
})

test('binary plist round trip with reals, 64-bit integers, data, nesting and unicode', () => {
  const value = {
    'Content-Location': 'http://10.0.0.2:4747/media/abc/Film.mp4',
    'Start-Position': real(0),
    rate: real(1),
    count: 3,
    big: 2n ** 63n + 5n,
    neg: -42,
    seed: 2n ** 60n,
    ok: true,
    no: false,
    data: Buffer.from([1, 2, 3]),
    when: new Date('2026-12-17T10:00:00Z'),
    name: 'Wohnzimmer – Fernseher ✓',
    list: [1, 'two', { three: real(3.5) }],
    nested: { params: { data: encodeBplist({ type: 'setRate', rate: real(0) }) } },
  }
  const back = decodeBplist(encodeBplist(value)) as Record<string, unknown>
  assert.equal(back['Content-Location'], value['Content-Location'])
  assert.equal(back['Start-Position'], 0)
  assert.equal(back.rate, 1)
  assert.equal(back.count, 3)
  assert.equal(back.big, 2n ** 63n + 5n)
  assert.equal(back.neg, -42)
  assert.equal(back.seed, 2n ** 60n)
  assert.equal(back.ok, true)
  assert.equal(back.no, false)
  assert.deepEqual(back.data, Buffer.from([1, 2, 3]))
  assert.equal((back.when as Date).toISOString(), '2026-12-17T10:00:00.000Z')
  assert.equal(back.name, value.name)
  assert.deepEqual(back.list, [1, 'two', { three: 3.5 }])
  // reals stay reals on the wire even when whole
  const raw = encodeBplist({ r: real(1) })
  assert.ok(raw.includes(Buffer.from([0x23, 0x3f, 0xf0])))
  assert.ok(new Real(2).value === 2)
  const cmd = unwrapCommand(wrapCommand({ type: 'setRate', rate: real(1) }))
  assert.deepEqual(cmd, { type: 'setRate', rate: 1 })
  const many = Array.from({ length: 300 }, (_, i) => `item ${i}`)
  assert.deepEqual(decodeBplist(encodeBplist(many)), many)
})

test('binary plist decoder rejects hostile input', () => {
  const good = encodeBplist({ a: [1, 2, 3], b: 'x' })
  assert.throws(() => decodeBplist(good.subarray(0, good.length - 1)))
  assert.throws(() => decodeBplist(Buffer.from('bplist00')))
  // object count far beyond the buffer
  const huge = Buffer.from(good)
  huge.writeBigUInt64BE(1n << 40n, huge.length - 24)
  assert.throws(() => decodeBplist(huge))
  // offset table pointing outside
  const badTable = Buffer.from(good)
  badTable.writeBigUInt64BE(BigInt(good.length), badTable.length - 8)
  assert.throws(() => decodeBplist(badTable))
  // an array that contains itself
  const cyc = Buffer.concat([Buffer.from('bplist00'), Buffer.from([0xa1, 0x00]), Buffer.from([8]), trailer(1, 1, 1, 0, 10)])
  assert.throws(() => decodeBplist(cyc), /cycle/i)
  // a length that runs past the end
  const long = Buffer.concat([Buffer.from('bplist00'), Buffer.from([0x5f, 0x10, 0xff, 0x41]), Buffer.from([8]), trailer(1, 1, 1, 0, 12)])
  assert.throws(() => decodeBplist(long))
  for (let i = 0; i < 300; i++) {
    const junk = Buffer.from(good)
    junk[8 + (i % (good.length - 8))] = (i * 7919) & 0xff
    try {
      decodeBplist(junk)
    } catch (err) {
      assert.equal((err as Error).name, 'PlistError', String(err))
    }
  }
})

test('binary plist decoder: shared references cannot expand exponentially', () => {
  // Object 0 is an integer; object i (1..levels) is the array [i-1, i-1]. Fully expanded that is
  // 2^levels leaves from a file of a few hundred bytes.
  const levels = 48
  const objects: Buffer[] = [Buffer.from([0x10, 0x01])]
  for (let i = 1; i <= levels; i++) objects.push(Buffer.from([0xa2, i - 1, i - 1]))
  const offsets: number[] = []
  let at = 8
  for (const o of objects) {
    offsets.push(at)
    at += o.length
  }
  const table = Buffer.alloc(offsets.length * 2)
  offsets.forEach((o, i) => table.writeUInt16BE(o, i * 2))
  const file = Buffer.concat([Buffer.from('bplist00'), ...objects, table, trailer(2, 1, objects.length, levels, at)])
  const started = Date.now()
  assert.throws(() => decodeBplist(file), (err: Error) => err.name === 'PlistError' && /too large/i.test(err.message))
  assert.ok(Date.now() - started < 2000, `took ${Date.now() - started} ms`)
  // A shared 64 KB string is fine 100 times (6.4 MB decoded) but not 2048 times (128 MB).
  const big = Buffer.concat([Buffer.from([0x5f, 0x12]), Buffer.alloc(4), Buffer.alloc(65536, 0x41)])
  big.writeUInt32BE(65536, 2)
  const arr = Buffer.concat([Buffer.from([0xaf, 0x11, 0x00, 0x00]), Buffer.alloc(100 * 2)])
  arr.writeUInt16BE(100, 2)
  const arrAt = 8 + big.length
  const tbl = Buffer.alloc(8)
  tbl.writeUInt32BE(8, 0)
  tbl.writeUInt32BE(arrAt, 4)
  const shared = Buffer.concat([Buffer.from('bplist00'), big, arr, tbl, trailer(4, 2, 2, 1, arrAt + arr.length)])
  const t2 = Date.now()
  const v = decodeBplist(shared) as string[]
  assert.equal(v.length, 100)
  assert.equal(v[99]!.length, 65536)
  assert.ok(Date.now() - t2 < 2000)
  const arr2 = Buffer.concat([Buffer.from([0xaf, 0x11, 0x08, 0x00]), Buffer.alloc(2048 * 2)])
  arr2.writeUInt16BE(2048, 2)
  const sharedMore = Buffer.concat([Buffer.from('bplist00'), big, arr2, tbl, trailer(4, 2, 2, 1, arrAt + arr2.length)])
  assert.throws(() => decodeBplist(sharedMore), /too large/i)
})

test('XML plist reader stays linear on unterminated markup', () => {
  const n = 1 << 20
  for (const hostile of ['<a' + ' '.repeat(n), '<!--'.repeat(n / 4), '<?'.repeat(n / 2), '<!DOCTYPE'.repeat(n / 9), '<plist>' + '<a '.repeat(n / 3)]) {
    const started = Date.now()
    assert.throws(() => parseXmlPlist(hostile), (err: Error) => err.name === 'PlistError')
    assert.ok(Date.now() - started < 1000, `${JSON.stringify(hostile.slice(0, 12))}: ${Date.now() - started} ms`)
  }
  assert.throws(() => parseXmlPlist(`<plist><integer>${'9'.repeat(100_000)}</integer></plist>`), /integer/i)
  assert.deepEqual(parseXmlPlist('<plist><dict><key>a</key><string/><key>b</key><true /></dict></plist>'), { a: '', b: true })
  // A bare '<' in text is dropped, as before; the closing tag after it still counts.
  assert.deepEqual(parseXmlPlist('<plist><dict><key>s</key><string>a < b</string><key>n</key><integer>2</integer></dict></plist>'), { s: 'a  b', n: 2 })
  for (const hostile of ['<'.repeat(1 << 20), '< '.repeat(1 << 19)]) {
    const started = Date.now()
    assert.throws(() => parseXmlPlist(hostile))
    assert.ok(Date.now() - started < 1000)
  }
})

function trailer(offsetSize: number, refSize: number, count: number, top: number, tableAt: number): Buffer {
  const t = Buffer.alloc(32)
  t[6] = offsetSize
  t[7] = refSize
  t.writeBigUInt64BE(BigInt(count), 8)
  t.writeBigUInt64BE(BigInt(top), 16)
  t.writeBigUInt64BE(BigInt(tableAt), 24)
  return t
}

test('XML plist and text parameters', () => {
  const xml = `<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "x">
<plist version="1.0"><dict><key>duration</key><real>83.124794</real><key>position</key><real>14.467</real>
<key>rate</key><real>1</real><key>readyToPlay</key><true/><key>name</key><string>A &amp; B</string>
<key>loadedTimeRanges</key><array><dict><key>start</key><real>0</real></dict></array><key>features</key><integer>8439</integer>
<key>pk</key><data>AQID</data><key>empty</key><dict/></dict></plist>`
  const v = parseXmlPlist(xml) as Record<string, unknown>
  assert.equal(v.duration, 83.124794)
  assert.equal(v.readyToPlay, true)
  assert.equal(v.name, 'A & B')
  assert.equal(v.features, 8439)
  assert.deepEqual(v.pk, Buffer.from([1, 2, 3]))
  assert.deepEqual(v.loadedTimeRanges, [{ start: 0 }])
  assert.deepEqual(v.empty, {})
  assert.deepEqual(parsePlist(Buffer.alloc(0)), {})
  assert.throws(() => parsePlist(Buffer.from('<plist><dict><key>a</key>')))
  assert.throws(() => parsePlist(Buffer.from('nonsense')))
  assert.deepEqual(parseTextParameters('duration: 83.124794\r\nposition: 14.467000\r\n'), { duration: '83.124794', position: '14.467000' })
})

test('feature bits, status flags and the authentication decision', () => {
  const f = parseFeatures('0x4A7FDFD5,0x3C155FDE')
  for (const bit of [0, 2, 4, 6, 7, 9, 14, 22, 25, 27, 30, 33, 38, 46, 48, 50, 52, 58, 61]) assert.ok(hasBit(f, bit), `bit ${bit}`)
  for (const bit of [1, 3, 5, 13, 49, 51]) assert.ok(!hasBit(f, bit), `bit ${bit}`)
  assert.equal(parseFeatures('garbage'), 0n)
  assert.equal(parseFeatures('0x20F7'), 0x20f7n)
  const meta = (airplay: Record<string, string> | null, raop?: Record<string, string>): Record<string, string> => ({
    deviceId: 'AABBCCDDEEFF',
    ...(airplay ? { airplayPort: '7000', airplayTxt: JSON.stringify(airplay) } : {}),
    ...(raop ? { raopPort: '5000', raopTxt: JSON.stringify(raop) } : {}),
  })
  assert.equal(profileOf(meta({ features: '0x20F7', model: 'Xbmc,1' })).auth, 'none')
  assert.equal(profileOf(meta({ features: '0x20F7', pw: '1' })).auth, 'digest')
  assert.equal(profileOf(meta({ features: '0x5A7FFFF7', flags: '0x200' })).auth, 'legacy-pin')
  const atv = profileOf(meta({ features: '0x4A7FDFD5,0x3C155FDE', flags: '0x244', model: 'AppleTV6,2' }))
  assert.equal(atv.auth, 'hap-pin')
  assert.equal(atv.transientFirst, false)
  assert.ok(atv.isAirPlay2 && atv.videoV1 && !atv.videoV2)
  const homepod = profileOf(meta({ features: '0x4A7FDFD5,0x3C155FDE', flags: '0x4', model: 'AudioAccessory5,1' }))
  assert.equal(homepod.transientFirst, true)
  assert.equal(profileOf(meta({ features: '0x4A7FDFD5,0x3C155FDE', flags: '0x80' })).auth, 'hap-password')
  const lg = profileOf(meta({ features: '0x0,0x20000', flags: '0x200' }))
  assert.ok(lg.videoV2 && !lg.videoV1)
  assert.equal(profileOf(meta({ features: '0x4A7FDFD5,0x3C155FDE', acl: '1' })).auth, 'unsupported')
  assert.equal(profileOf(meta({ features: '0x4A7FDFD5,0x3C155FDE', model: 'Mac14,2' })).auth, 'unsupported')
  const speaker = profileOf(meta(null, { am: 'AirPort10,115', ft: '0x445F8A00,0x1C340', sf: '0x4', cn: '0,1' }))
  assert.equal(speaker.hasAirplay, false)
  assert.equal(speaker.raop?.port, 5000)
  assert.equal(profileOf(meta(null)).excluded !== null, true)
})

test('Digest response, challenge parsing and timing replies', () => {
  assert.deepEqual(parseChallenge('Digest realm="AirPlay", nonce="MTMzMTMwODI0MCDEJP5Jo7HFo81rbAcKNKw2"'),
    { realm: 'AirPlay', nonce: 'MTMzMTMwODI0MCDEJP5Jo7HFo81rbAcKNKw2' })
  assert.equal(parseChallenge('Basic realm="x"'), null)
  // HA1 = MD5(AirPlay:AirPlay:secret), HA2 = MD5(POST:/play)
  const md5 = (s: string): string => createHash('md5').update(s).digest('hex')
  const header = digestHeader({ username: 'AirPlay', realm: 'AirPlay', nonce: 'n1', method: 'POST', uri: '/play', password: 'secret' })
  const want = md5(`${md5('AirPlay:AirPlay:secret')}:n1:${md5('POST:/play')}`)
  assert.ok(header.includes(`response="${want}"`))
  const req = Buffer.alloc(32)
  req[0] = 0x80
  req[1] = 0xd2
  req.writeUInt32BE(0x11223344, 24)
  req.writeUInt32BE(0x55667788, 28)
  const reply = timingReply(req, 1_700_000_000_500)!
  assert.equal(reply[1], 0xd3)
  assert.equal(reply.readUInt32BE(8), 0x11223344)
  assert.equal(reply.readUInt32BE(16), 1_700_000_000 + 0x83aa7e80)
  assert.equal(timingReply(Buffer.alloc(10)), null)
})
