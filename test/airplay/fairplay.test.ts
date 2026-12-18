/*
 * FairPlay SAP port: the test vectors published with doubletake
 * (https://github.com/omarroth/doubletake, internal/airplay/*_test.go, LGPL-3.0-or-later),
 * several of which were generated independently by the C playfair reference implementation.
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createDecipheriv, createHash, createHmac } from 'node:crypto'
import {
  KDF_MUTATION, decryptMessage, encryptMessage, md5Compress, sapHash, wordsFromLE,
} from '../../src/main/receivers/airplay/mirror/fairplay/primitives.ts'
import {
  FairPlayReceiver, FairPlaySender, decryptBody, deriveWrappingKey, descriptorForSAP, exchangeForSAP, newRecord, streamMasterKey,
  wrapKey,
} from '../../src/main/receivers/airplay/mirror/fairplay/fpsap.ts'
import {
  FIRST_INPUT_MASK, FIRST_TABLES, SECOND_TABLES, mix, substitute,
} from '../../src/main/receivers/airplay/mirror/fairplay/tables.ts'

const hx = (s: string): Uint8Array => new Uint8Array(Buffer.from(s, 'hex'))
const toHex = (b: Uint8Array): string => Buffer.from(b).toString('hex')

const REFERENCE_RECEIVER_SAP = hx(
  '0001cc342a5e5b1a6773c20e21b8224df862481864ef810aae2e3703c8819c23' +
    '539de5f5d749bc5b7a266c496283ce7f03937ae1f616de0c15ff338ccaffb09e' +
    'aabbe40f5d5f558fb97f1731f8f7da60a0ec6579c33ea98312c3b67135a6694f' +
    'f82305d9ba5c615fa254d2b1834583cee42d4426c835a7a5f6c8421c0da3f1c7',
)
const REFERENCE_LOCAL_SAP = hx(
  '0001e4e3dd688293e6fa66b95ba41768e587c65f750218ff1be21543d573cefb' +
    '087bd36e0c6363c3c8242f4abcfa6d660b801032015405eb4ab04dda7aeff38f' +
    'fb36f4cfa48f0b5d92ae363f68b45925bbe6413ab6bdc4968f548d21e67d20f' +
    '1912b6820e53f1013cde29df7350a9b9fa7c51320aea62d2949786c87642e34ba',
)

function unwrapForTest(receiverSAP: Uint8Array, m3: Uint8Array, ekey: Uint8Array): string {
  const d = createDecipheriv('aes-128-ecb', deriveWrappingKey(receiverSAP, m3), null)
  d.setAutoPadding(false)
  const raw = Buffer.concat([d.update(ekey.subarray(56, 72)), d.final()])
  for (let i = 0; i < 16; i++) raw[i] ^= ekey[16 + i]
  return raw.toString('hex')
}

test('the white-box tables expand to the published checksum', () => {
  const hash = createHash('sha256')
  let written = 0
  const write = (b: Uint8Array): void => {
    hash.update(b)
    written += b.length
  }
  write(FIRST_INPUT_MASK)
  for (const tables of [FIRST_TABLES, SECOND_TABLES]) {
    for (const round of tables.roundSubstitution) {
      for (const ref of round) write(Uint8Array.from({ length: 256 }, (_, v) => substitute(ref, v)))
    }
    for (const inputTable of tables.mixColumns) {
      const expanded = new Uint8Array(1024)
      for (let v = 0; v < 256; v++) inputTable.forEach((ref, o) => (expanded[v * 4 + o] = mix(ref, v)))
      write(expanded)
    }
    for (const ref of tables.finalSubstitution) write(Uint8Array.from({ length: 256 }, (_, v) => substitute(ref, v)))
  }
  assert.equal(written, 90128)
  assert.equal(hash.digest('hex'), '28d0986abebe30458348dfa2957aa1d52d6f3ad5a9468c5d8a9c4139b7ca2b43')
})

test('modified MD5 and SAP hash primitive vectors', () => {
  const block = Uint8Array.from({ length: 64 }, (_, i) => (i * 3 + 1) & 0xff)
  const key = Uint8Array.from({ length: 16 }, (_, i) => i)
  const words = md5Compress(wordsFromLE(key), block, KDF_MUTATION)
  const le = Buffer.alloc(16)
  words.forEach((w, i) => le.writeUInt32LE(w, i * 4))
  assert.equal(le.toString('hex'), 'f6f728cb5a4397b675664f9291b859aa')
  assert.equal(toHex(sapHash(block)), '75498a4e218773030e9cdf04f0c49367')
})

test('SAP hash corpus matches the C reference aggregate', () => {
  const corpus = createHash('sha256')
  let state = 0x6a09e667f3bcc909n
  const mask = (1n << 64n) - 1n
  for (let n = 0; n < 64; n++) {
    const block = new Uint8Array(64)
    for (let i = 0; i < 64; i++) {
      state ^= (state << 13n) & mask
      state ^= state >> 7n
      state ^= (state << 17n) & mask
      block[i] = Number(state & 0xffn)
    }
    corpus.update(sapHash(block))
  }
  assert.equal(corpus.digest('hex'), '36ad2a7920076af59452d9f0c91e3b7d1aebc53f9143bd6819e39119d4535c92')
})

test('message cipher vectors for all four modes', () => {
  const cases = [
    ['b66a3295ffa6b56e02ed1b3d67fef74b90fe148570de65e6773669126a4905d8405644cae0b2f5ed6109c099c7aea7398dac8d623fbd69b87242b374d98f89502bb5a63e29c46a8ed0e98466966191ec1e6c8675087fde21337db1c8fab4c21db824026335f6fc37e2e5b6f53357d06994bd383d6029a0aff654fb1521bcdde4', 'f7dd1ccb9e745f7951a6e325d73a1f5f'],
    ['0f95c6ddc8987eda18577da2db074e7c04715af8b3914a73be1b3d6c111953017ee0a39dfcab3e0d57f2f9fbd59c5e18101788c2ab8e3cbb403bcb48b53f3e5bf74f949e79fa5ca679df4bfcb33a69b1442675d03f948fe5bd0c5ffb64b73a5ab58f46d6baae097b599624147c2487991163ecffc4d966240f9526346a10fdb0', 'b44ad891396f097aa309bc132f5b8889'],
    ['40f18751b44d733e0aa0416401a7d3f40375fad3ce56900602578bca14660909820e6ef3a5e943cafef5370f72c52177d9b82278b414811201a3d99202bedcca26a4d1ad08bc2669f4bae6ca54b8a120d0425edb6082f51f5aecdb547bfdb319099c9ea2729ae6a1c4480827ce9991e273843cf1c7d74ebbebc2657659bcea9f', 'd38cd8efecdb20f333273c4312d9b236'],
    ['70a3c30edf0e1dfa1785ce4336ed547062672a47f714a0c1f89a83d95691103dfe5cf653d4cb8299793faf33fd0d4482ef5333b41ab094a90e1baf996bcf4989783f6918397fbacddaf00a2b97556dd8099841578bc5eb1444912b47298eaf356fdd6701bb3f64e725a80eb4c6f3556195de35c93e7cc703bdd24351468e9847', '769e2fe4c5ad7fbe6fd6772d00f529f4'],
  ]
  cases.forEach(([decrypted, aesKey], mode) => {
    const message = new Uint8Array(164)
    message[12] = mode
    for (let i = 16; i < 144; i++) message[i] = (i * 5 + 7) & 0xff
    const plain = decryptMessage(message)
    assert.equal(toHex(plain), decrypted, `mode ${mode} decrypt`)
    assert.equal(toHex(encryptMessage(mode, plain)), toHex(message.subarray(16, 144)), `mode ${mode} encrypt`)
    assert.equal(toHex(deriveWrappingKey(REFERENCE_RECEIVER_SAP, message)), aesKey, `mode ${mode} wrapping key`)
  })
})

test('key unwrap vectors', () => {
  const m3 = new Uint8Array(164)
  m3[12] = 3
  for (let i = 16; i < 144; i++) m3[i] = (i * 5 + 7) & 0xff
  const ekey = Uint8Array.from({ length: 72 }, (_, i) => (i * 7 + 3) & 0xff)
  assert.equal(unwrapForTest(REFERENCE_RECEIVER_SAP, m3, ekey), '903e5be94732428e9965afb262b193a4')

  // Captured m3/ekey, also exercised by the C playfair_decrypt path.
  const capturedM3 = hx('46504c590301030000000098018f1a9c7d0af257b31f21f5c2d2bc814c032d457835ad0b06250574bbc7ab4a58cca6eead2c911d7f3e1e7ed4c058955dff3d5ceef014387a985bdb34995015e3dfbdacc56047cb926e093b13e9fdb5e1eee317c018bbc87fc5453c7671647da686da3d564875d03f8aea9d60092de06110bc7be0c16f391c369c75344ae47f33acfcf10e63a9b58bfce215e96001c49e4be967c5067f2a')
  const capturedEkey = hx('46504c59010201000000003c0000000088e4f82c8178c18b4751ac24b27c0c2a00000010c899dc6965c1081de6a9d966e2ba3e34548cdbc651c322db18dc22f58fe154a60aecee18')
  assert.equal(unwrapForTest(REFERENCE_RECEIVER_SAP, capturedM3, capturedEkey), '8e1214398d46d72e7b1b8e32f80c8bf0')
})

test('alternate MAC vector: wrapped ekey prefix and session MAC key', () => {
  const m2 = hx('46504c5903010200000000820201cf32a25714b2524f8aa0ad7af164e37bcf4424e200047efc0ad67afcd95ded1c2730bb591b962ed63a9c4ded88ba8fc78de64d91ccfd5c7b56da88e31f5cceafc7431995a01665a54e1939d25b94db64b9e45d8d063e1e6af07e9656162b0efa404275ea5a44d9591c7256b9fbe6513898b80227721988571650942ad946688a')
  const m3 = hx('46504c590301030000000098018f1a9c5b9228300aafe0b41f28b66a62a6cd62bf84eb623273dead10b1f034a8d568126faa133f6ad5ab91acda3839817b4d9530b679fee43ac9e950f6e7aaf1381bd2d3d5198a03bf5648890d19234270a3583e4651893be09c6c75463c42e544fec9abc9f7722a2cc254364365ef91ded76b8c00f9674b08920fb9401e4be6d52a33f2f9ed6fadb672be45c3cde5ad94f3fea5b32ee4')
  const receiverSAP = decryptBody(m2[13], m2.subarray(14))
  assert.equal(toHex(receiverSAP), toHex(REFERENCE_RECEIVER_SAP))
  const ekey = wrapKey(receiverSAP, m3, hx('000102030405060708090a0b0c0d0e0f'), hx('c853e777b9b65e7652d768d97c974f15'))
  assert.equal(
    toHex(ekey.subarray(0, 56)),
    '46504c59010201000000003c00000000c853e777b9b65e7652d768d97c974f15000000102a53a0008888fe26bfb1e1f825f38f50d6730059',
  )
  assert.equal(toHex(descriptorForSAP(decryptMessage(m3), receiverSAP)), '2fd95dc2c23122bc77c57b983a9188c4760db322')
})

test('exchange golden vectors', () => {
  const capturedM2 = hx('46504c59030102000000008202034a114c26b77d4e2eec2c8f89fdb653b5b32d3576bc176816d110a14c3f53c08dbb936183bfdfe0a4f3c12e85216003b46f738c40c54da6c436d29d1b342d63c7b314309ae79a33bb1787709ef077cbfe4190117a3423e270fd1a2eac44da1a7934f59dc681d1b70783f228c4d077c2d495f5285c3bf8df586fc2ebfe17fb5b65')
  const sparse = (i: number): Uint8Array => {
    const p = new Uint8Array(128)
    p[i] = 0x42
    return p
  }
  const cases: Array<[Uint8Array, string]> = [
    [new Uint8Array(128), '6f627565f3e77f5b5ede91beee7baf92e4241e0b'],
    [new Uint8Array(128).fill(0xff), 'dc2cc74f2ed55484f59f95b96082f0f5c017dd17'],
    [capturedM2.slice(14, 142), '4b911e48af23d8406368aeafbb61bfcd569e3e55'],
    [sparse(0), '9bfb9556b8659c2ac94b7ef9e587d71e159ea624'],
    [sparse(63), '150d9fa4eb456e73ba48de5779c5c996b16b3b23'],
    [sparse(64), 'a167db30424ff8890d085c0f1c92b2c5cc06fc45'],
    [sparse(127), 'd246ec5e7adc8118994b8df77146529486ac7caf'],
  ]
  for (const [payload, want] of cases) assert.equal(toHex(exchangeForSAP(REFERENCE_LOCAL_SAP, decryptBody(3, payload))), want)
  assert.equal(toHex(descriptorForSAP(REFERENCE_LOCAL_SAP, decryptBody(3, new Uint8Array(128)))), '7e38958ffe4ed433743919fe7eb16376afa4eb9e')
  const one = new Uint8Array(128)
  one[0] = 1
  assert.equal(toHex(descriptorForSAP(REFERENCE_LOCAL_SAP, decryptBody(3, one))), 'ea46797d726c6a9be43ffa72385ff97ce1c54f1b')
})

test('sender session: m1, m3 for every receiver-selected mode, m4 and key wrap', () => {
  const entropy = Uint8Array.from({ length: 126 }, (_, i) => i + 1)
  const sender = new FairPlaySender(entropy)
  assert.equal(toHex(sender.message1()), '46504c590301010000000004020003bb')
  const receiverSAP = new Uint8Array(128)
  receiverSAP[1] = 1
  for (let i = 2; i < 128; i++) receiverSAP[i] = (i * 7 + 3) & 0xff
  for (let mode = 0; mode < 4; mode++) {
    const m2 = newRecord(2, 130)
    m2[12] = 2
    m2[13] = mode
    m2.set(encryptMessage(mode, receiverSAP), 14)
    const s = new FairPlaySender(entropy)
    const m3 = s.exchangeM3(m2)
    assert.equal(m3[12], mode)
    assert.equal(toHex(decryptMessage(m3)), toHex(s.localSAP))
    assert.equal(toHex(s.remoteSAP!), toHex(receiverSAP))
    assert.equal(toHex(m3.subarray(144)), toHex(exchangeForSAP(s.localSAP, receiverSAP)))
  }
  const bad = newRecord(2, 130)
  bad[12] = 2
  bad[13] = 4
  assert.throws(() => sender.exchangeM3(bad))
  assert.throws(() => sender.exchangeM3(new Uint8Array(141)))
  assert.throws(() => sender.wrapKey(new Uint8Array(16)), /m3/)
})

test('key wrap round trip with HMAC for all modes', () => {
  for (let mode = 0; mode < 4; mode++) {
    const m3 = new Uint8Array(164)
    m3.set([0x46, 0x50, 0x4c, 0x59, 3, 1, 3, 0, 0, 0, 0, 152])
    m3[12] = mode
    for (let i = 13; i < 164; i++) m3[i] = (i * 7 + 3) & 0xff
    const receiverSAP = new Uint8Array(128)
    receiverSAP[1] = 1
    for (let i = 2; i < 128; i++) receiverSAP[i] = ((i * 11) & 0xff) ^ mode
    const raw = hx('102132435465768798a9bacbdcedfe0' + mode)
    const mask = Uint8Array.from({ length: 16 }, (_, i) => i + 1)
    const ekey = wrapKey(receiverSAP, m3, raw, mask)
    assert.equal(toHex(ekey.subarray(0, 16)), '46504c59010201000000003c00000000')
    const mac = createHmac('sha1', descriptorForSAP(decryptMessage(m3), receiverSAP)).update(ekey.subarray(0, 36)).update(raw).digest('hex')
    assert.equal(toHex(ekey.subarray(36, 56)), mac)
    assert.equal(unwrapForTest(receiverSAP, m3, ekey), toHex(raw))
  }
})

test('sender and receiver complete the exchange and the receiver authenticates the key', () => {
  const sender = new FairPlaySender(new Uint8Array(126).fill(0x31))
  const receiver = new FairPlayReceiver(new Uint8Array(126).fill(0x72))
  const m2 = receiver.exchange(sender.message1())
  const m3 = sender.exchangeM3(m2)
  sender.confirmM4(receiver.exchange(m3))
  assert.ok(receiver.complete)
  const raw = hx('102132435465768798a9bacbdcedfe0f')
  const ekey = sender.wrapKey(raw, new Uint8Array(16).fill(0xa5))
  assert.equal(toHex(receiver.unwrapKey(ekey)), toHex(raw))
  for (const i of [16, 36, 56]) {
    const t = ekey.slice()
    t[i] ^= 1
    assert.throws(() => receiver.unwrapKey(t))
  }
  const tampered = m3.slice()
  tampered[163] ^= 1
  const r2 = new FairPlayReceiver()
  const s2 = new FairPlaySender()
  s2.exchangeM3(r2.exchange(s2.message1()))
  assert.throws(() => r2.exchange(tampered))
})

test('messages that arrive as pooled Node Buffers (views, nonzero offsets) work too', () => {
  // Network bodies are Buffers: Buffer.slice() is a view and small ones share one pool.
  const asBuffer = (u: Uint8Array): Buffer => {
    const pool = Buffer.alloc(u.length + 13)
    Buffer.from(u).copy(pool, 7)
    return pool.subarray(7, 7 + u.length)
  }
  const sender = new FairPlaySender()
  const receiver = new FairPlayReceiver()
  const m2 = asBuffer(receiver.exchange(asBuffer(sender.message1())))
  const m3 = asBuffer(sender.exchangeM3(m2))
  sender.confirmM4(asBuffer(receiver.exchange(m3)))
  const raw = hx('00112233445566778899aabbccddeeff')
  assert.equal(toHex(receiver.unwrapKey(asBuffer(sender.wrapKey(raw)))), toHex(raw))
})

test('stream master key mixes the pair-verify secret only when asked', () => {
  const raw = new Uint8Array(16).fill(0xa5)
  const secret = new Uint8Array(32).fill(0x5a)
  const mixed = createHash('sha512').update(raw).update(secret).digest().subarray(0, 16)
  assert.equal(toHex(streamMasterKey(raw, secret, false)), toHex(raw))
  assert.equal(toHex(streamMasterKey(raw, null, true)), toHex(raw))
  assert.equal(toHex(streamMasterKey(raw, secret, true)), toHex(mixed))
})
