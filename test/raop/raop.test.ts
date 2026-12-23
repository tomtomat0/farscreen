import { afterEach, test } from 'node:test'
import assert from 'node:assert/strict'
import { createHash, generateKeyPairSync, randomBytes } from 'node:crypto'
import { createServer } from 'node:net'
import type { AddressInfo } from 'node:net'
import { createRaopClient, createRaopClientWith } from '../../src/main/receivers/raop/index.ts'
import { AIRPORT_RSA_MODULUS_B64, airportPublicKey, authSetupBody } from '../../src/main/receivers/raop/crypto.ts'
import {
  Backlog, alacVerbatimFrame, digestResponse, parseResendRequest, resendPacket, syncPacket, timingReply, volumeBody,
} from '../../src/main/receivers/raop/packets.ts'
import { canStream, parseFeatures, planFor } from '../../src/main/receivers/raop/plan.ts'
import { DEFAULT_INTERNALS } from '../../src/main/receivers/raop/session.ts'
import { JitterBuffer } from '../../src/main/receivers/raop/streamer.ts'
import { parseTransport } from '../../src/main/receivers/raop/session.ts'
import { nullLogger } from '../../src/main/core/log.ts'
import { FarscreenError } from '../../src/shared/model.ts'
import type { RaopSession } from '../../src/main/core/wiring.ts'
import { alacVerbatimDecode, startMockReceiver as startMock } from './mock-receiver.ts'
import type { MockReceiver } from './mock-receiver.ts'

const sha = (b: Uint8Array): string => createHash('sha256').update(b).digest('hex')
const sleep = (ms: number): Promise<void> => new Promise(r => setTimeout(r, ms))
const until = async (ok: () => boolean, ms = 3000): Promise<void> => {
  const end = Date.now() + ms
  while (!ok() && Date.now() < end) await sleep(10)
  assert.ok(ok(), 'condition not reached')
}

const SHAIRPORT_TXT = {
  sf: '0x4', am: 'ShairportSync', vs: '105.1', tp: 'TCP,UDP', vn: '65537', md: '0,1,2', ss: '16', sr: '44100',
  da: 'true', sv: 'false', et: '0,1', ek: '1', cn: '0,1', ch: '2', txtvers: '1', pw: 'false',
}
const CLEAR_TXT = { ...SHAIRPORT_TXT, et: '0', ek: '0' }

const rsa = generateKeyPairSync('rsa', { modulusLength: 2048 })
const client = createRaopClientWith({
  ...DEFAULT_INTERNALS, log: nullLogger, syncIntervalMs: 250, keepAliveMs: 300, rsaPublicKey: rsa.publicKey, bindAddress: '127.0.0.1',
})

// A test that fails skips its own cleanup, and open sockets would keep this file running for ever.
const mocks: MockReceiver[] = []
const startMockReceiver = async (...options: Parameters<typeof startMock>): Promise<MockReceiver> => {
  const m = await startMock(...options)
  mocks.push(m)
  return m
}
afterEach(async () => {
  for (const m of mocks.splice(0)) await m.close()
})

const target = (m: MockReceiver, txt: Record<string, string> = CLEAR_TXT, password?: string) =>
  ({ host: '127.0.0.1', port: m.port, name: 'Kitchen', txt, password })

/** Feeds random PCM like the engine does: 704 frames every 16 ms. Returns the 352-frame packets written. */
async function feed(s: RaopSession, ms: number, rate = 1): Promise<Buffer[]> {
  const packets: Buffer[] = []
  const t0 = performance.now()
  let frameIndex = 0
  while (performance.now() - t0 < ms) {
    const block = randomBytes(704 * 4)
    packets.push(block.subarray(0, 1408), block.subarray(1408))
    s.sink.write(block, { frameIndex, frames: 704, silent: false })
    frameIndex += 704
    const due = t0 + (frameIndex * 1000) / 44100 / rate
    await sleep(Math.max(0, due - performance.now()))
  }
  return packets
}

/** Every non-silent packet received must be one we wrote, in order. Returns how many matched. */
function matchInOrder(received: Buffer[], written: Buffer[]): number {
  const index = new Map(written.map((b, i) => [b.toString('hex'), i]))
  let lastIdx = -1
  let matched = 0
  for (const r of received) {
    if (r.every(x => x === 0)) continue
    const i = index.get(r.toString('hex'))
    assert.ok(i !== undefined, 'received PCM that was never written')
    assert.ok(i > lastIdx, 'PCM out of order')
    lastIdx = i
    matched++
  }
  return matched
}

// ---------------------------------------------------------------------------------------------
// Wire formats
// ---------------------------------------------------------------------------------------------

test('ALAC verbatim frames match the reference vectors and decode back', () => {
  const ramp = Buffer.alloc(1408)
  for (let i = 0; i < 352; i++) {
    ramp.writeInt16LE(i * 64 - 11264, i * 4)
    ramp.writeInt16LE(-(i * 64 - 11264) - 1, i * 4 + 2)
  }
  assert.equal(sha(ramp), 'e198f754846435528ba6478cce4413a7e9e63a273a8aadd96258657f910d2f90')
  const f0 = alacVerbatimFrame(ramp)
  assert.equal(f0.length, 1412)
  assert.equal(f0.subarray(0, 12).toString('hex'), '200003a80057ffa880577fa9')
  assert.equal(sha(f0), '7201b5e0648dcc2d934d7bafbcef34c0f79967b740f47c7c2e90558796180aa9')
  const f1 = alacVerbatimFrame(ramp, 352, true)
  assert.equal(f1.length, 1416)
  assert.equal(sha(f1), 'a64fe1c463ecf7d8fcfff9a0152ab87ba94229b8577a237dcfe7d3a8d103265f')
  assert.equal(sha(alacVerbatimFrame(Buffer.alloc(1408))), 'aa325f59b937af2b039bb6d807bcf4cbc5faca82f9b3b67954078bf98f7baed8')
  assert.equal(sha(alacVerbatimFrame(Buffer.alloc(1408), 352, true)), '5fdafd44490bae2f665582add14e18f65512921363f640699cd08d2589e7d3cf')
  const rnd = randomBytes(1408)
  assert.ok(alacVerbatimDecode(alacVerbatimFrame(rnd)).pcm.equals(rnd))
  assert.ok(alacVerbatimDecode(alacVerbatimFrame(rnd, 352, true)).pcm.equals(rnd))
  assert.throws(() => alacVerbatimFrame(Buffer.alloc(100)))
})

test('digest, volume, key, packets', () => {
  assert.equal(
    digestResponse({ username: 'iTunes', realm: 'raop', password: 'secret', nonce: 'abcdef0123456789', method: 'ANNOUNCE', uri: 'rtsp://192.168.1.10/1234567890' }),
    '48db4929d978221e19ea5a74b733e6d4',
  )
  assert.equal(
    digestResponse({ username: 'iTunes', realm: 'raop', password: 'secret', nonce: 'abcdef0123456789', method: 'ANNOUNCE', uri: 'rtsp://192.168.1.10/1234567890', upper: true }),
    createHash('md5').update(createHash('md5').update('iTunes:raop:secret').digest('hex').toUpperCase() + ':abcdef0123456789:' + createHash('md5').update('ANNOUNCE:rtsp://192.168.1.10/1234567890').digest('hex').toUpperCase()).digest('hex').toUpperCase(),
  )
  assert.equal(volumeBody(0), 'volume: -144.000000\r\n')
  assert.equal(volumeBody(0.01), 'volume: -29.700000\r\n')
  assert.equal(volumeBody(0.5), 'volume: -15.000000\r\n')
  assert.equal(volumeBody(1), 'volume: 0.000000\r\n')
  assert.equal(volumeBody(7), 'volume: 0.000000\r\n')
  assert.equal(volumeBody(Number.NaN), 'volume: -144.000000\r\n')

  const n = Buffer.from(AIRPORT_RSA_MODULUS_B64, 'base64')
  assert.equal(n.length, 256)
  assert.equal(sha(n), 'bcab8f192eb454017f0cad661cb3da4b58ead76d09737eb8ad9dcd9a565791d0')
  assert.equal(airportPublicKey().asymmetricKeyDetails?.modulusLength, 2048)
  assert.equal(authSetupBody().length, 33)

  const req = Buffer.alloc(32)
  req[0] = 0x80
  req[1] = 0xd2
  req.fill(0xab, 24)
  const rep = timingReply(req, Date.UTC(2026, 0, 1))!
  assert.equal(rep.subarray(0, 4).toString('hex'), '80d30007')
  assert.equal(rep.subarray(8, 16).toString('hex'), 'abababababababab')
  assert.equal(rep.readUInt32BE(16), Date.UTC(2026, 0, 1) / 1000 + 2208988800)
  assert.equal(timingReply(req.subarray(0, 31), 0), null)

  const sync = syncPacket(true, 100, 11025, 0)
  assert.equal(sync.subarray(0, 4).toString('hex'), '90d40007')
  assert.equal(sync.readUInt32BE(16) - sync.readUInt32BE(4) >>> 0, 11025)

  assert.deepEqual(parseResendRequest(Buffer.from('80d5000100070003', 'hex')), { first: 7, count: 3 })
  assert.equal(parseResendRequest(Buffer.from('80d50001', 'hex')), null)
  const pkt = Buffer.from('8060abcd0000000100000002ffff', 'hex')
  assert.equal(resendPacket(pkt).toString('hex'), '80d6abcd' + pkt.toString('hex'))
  const bl = new Backlog(8)
  bl.put(3, pkt)
  assert.equal(bl.get(3), pkt)
  bl.put(11, pkt)
  assert.equal(bl.get(3), null)

  assert.deepEqual(parseTransport('RTP/AVP/UDP;unicast;control_port=6001;Server_Port=6000'), {
    control_port: '6001', server_port: '6000',
  })
})

test('jitter buffer primes, fills with silence on underrun and drops on overflow', () => {
  const j = new JitterBuffer(3, 6)
  const p = (v: number): Buffer => Buffer.alloc(1408, v)
  j.push(p(1))
  assert.equal(j.read(), null)
  j.push(Buffer.concat([p(2), p(3).subarray(0, 700)]))
  assert.equal(j.read(), null, 'still priming with 2 packets')
  j.push(p(3).subarray(700))
  assert.equal(j.read()![0], 1)
  assert.equal(j.read()![0], 2)
  assert.equal(j.read()![0], 3)
  assert.equal(j.read(), null)
  assert.equal(j.underruns, 1)
  for (let i = 10; i < 18; i++) j.push(p(i))
  assert.equal(j.dropped, 4)
  assert.equal(j.read()![0], 14)
  j.clear()
  assert.equal(j.length, 0)
})

test('canStream decision table', () => {
  assert.deepEqual(canStream(SHAIRPORT_TXT), { ok: true })
  const plan = (txt: Record<string, string>) => {
    const r = planFor(txt)
    assert.ok(r.ok)
    return r.plan
  }
  assert.equal(plan(SHAIRPORT_TXT).crypto, 'rsa')
  assert.equal(plan(CLEAR_TXT).crypto, 'clear')
  assert.equal(plan({ et: '0,1', am: 'X' }).crypto, 'clear', 'et=0,1 without ek: clear')
  assert.equal(plan({ et: '1', am: 'X' }).crypto, 'rsa')
  assert.equal(plan({ et: '0,3,5' }).crypto, 'rsa', 'no am: first-generation AirPort Express')
  assert.equal(plan({ et: '0,3,5', am: 'AppleTV3,2' }).crypto, 'clear')
  assert.equal(plan({ et: '0,4', am: 'AirPort4,107' }).crypto, 'rsa')
  assert.equal(plan({ et: '0,4', am: 'AirPort10,115' }).authSetup, true)
  assert.equal(plan({ et: '0,4', am: 'Speaker1,1' }).authSetup, false)
  assert.equal(plan({ et: '4', am: 'Speaker1,1' }).authSetup, true)
  assert.equal(plan({ am: 'X' }).digestUppercase, false)
  assert.equal(plan({ cn: '0', am: 'X' }).codec, 'l16')
  assert.equal(plan({ cn: '0,1', am: 'X' }).codec, 'alac')

  const needs = (txt: Record<string, string>) => {
    const r = canStream(txt)
    return r.ok ? 'ok' : r.needs
  }
  assert.equal(needs({ ...CLEAR_TXT, pw: 'TRUE' }), 'password')
  assert.equal(needs({ ...CLEAR_TXT, sf: '0x80' }), 'password')
  assert.equal(needs({ ...CLEAR_TXT, sf: '0x8' }), 'pairing')
  assert.equal(needs({ ...CLEAR_TXT, sf: '0x200', pw: 'true' }), 'pairing', 'pairing wins over password')
  assert.equal(needs({ am: 'AudioAccessory5,1', et: '0,3,5', ft: '0x4A7FFFF7,0x4DE' }), 'pairing')
  assert.equal(needs({ am: 'AppleTV6,2', et: '0,3,5', ft: '0x4A7FFFF7,0x40' }), 'pairing')
  assert.equal(needs({ am: 'AppleTV3,2', et: '0,3,5', ft: '0x5A7FFFF7' }), 'ok')
  assert.equal(needs({ tp: 'TCP' }), 'unsupported')
  assert.equal(needs({ et: '3,5', am: 'X' }), 'unsupported')
  assert.equal(needs({ et: '3', am: 'X', pw: 'true' }), 'unsupported', 'unsupported wins over password')
  assert.equal(needs({ cn: '2,3', am: 'X' }), 'unsupported')
  assert.equal(needs({ sr: '48000', am: 'X' }), 'unsupported')
  assert.equal(parseFeatures('0x4A7FFFF7,0xE'), (0xen << 32n) | 0x4a7ffff7n)
  assert.equal(parseFeatures('nonsense'), 0n)
  const r = canStream({ tp: 'TCP' })
  assert.ok(!r.ok && /[A-Z].*\.$/.test(r.reason))
})

// ---------------------------------------------------------------------------------------------
// Full flow against the mock receiver
// ---------------------------------------------------------------------------------------------

test('streams ALAC in real time with sync, timing, resend, volume, flush, keep-alive and teardown', async () => {
  const m = await startMockReceiver()
  const s = await client.open(target(m), { volume: 0.5, clientName: 'Desk PC' })
  const closedEvents: string[] = []
  s.onClosed(r => closedEvents.push(r))
  const methods = (): string[] => m.st.requests.map(r => r.method)
  assert.deepEqual(methods(), ['OPTIONS', 'ANNOUNCE', 'SETUP', 'RECORD', 'SET_PARAMETER'])
  const announce = m.st.requests[1]!
  assert.equal(announce.headers['x-apple-client-name'], 'Desk PC')
  assert.match(announce.uri, /^rtsp:\/\/127\.0\.0\.1\/\d+$/)
  assert.match(announce.body.toString(), /^v=0\r\no=iTunes \d+ 0 IN IP4 127\.0\.0\.1\r\ns=iTunes\r\nc=IN IP4 127\.0\.0\.1\r\n/)
  assert.ok(!announce.body.toString().includes('rsaaeskey'))
  assert.equal(m.st.requests[0]!.headers.cseq, '1')
  assert.equal(m.st.requests[4]!.headers.cseq, '5')
  assert.deepEqual(m.st.volumes, [-15])
  assert.equal(m.st.encrypted, false)

  const t0 = performance.now()
  const written = await feed(s, 1200)
  const elapsed = performance.now() - t0
  await until(() => m.st.timing.length >= 1)
  assert.ok(m.st.timing.every(t => t.originEcho && t.rttMs < 500))

  // Pacing: one packet per 7.98 ms from the start of the session.
  const count = m.st.audio.length
  const expected = elapsed / ((352 * 1000) / 44100)
  assert.ok(count >= expected - 15 && count <= expected + 40, `packets ${count}, expected about ${expected}`)
  const gaps = m.st.audio.slice(1).map((p, i) => p.at - m.st.audio[i]!.at)
  assert.ok(Math.max(...gaps) < 300, `largest gap ${Math.max(...gaps)} ms`)

  // Every packet of ours arrived intact and in order (silence while priming).
  const matched = matchInOrder(m.st.audio.map(p => p.pcm), written)
  assert.ok(matched >= written.length - 12, `matched ${matched} of ${written.length}`)

  // First packet = RECORD's RTP-Info; sync describes the next packet, latency 11025.
  assert.equal(m.st.audio[0]!.seq, m.st.record!.seq)
  assert.equal(m.st.audio[0]!.ts, m.st.record!.rtptime)
  assert.ok(m.st.syncs.length >= 4)
  assert.ok(m.st.syncs[0]!.first && m.st.syncs.slice(1).every(x => !x.first))
  assert.ok(m.st.syncs.every(x => x.latency === 11025))
  assert.equal(m.st.syncs[0]!.headTs, m.st.record!.rtptime)
  for (const sy of m.st.syncs) assert.ok(m.st.audio.some(p => p.ts === sy.headTs), 'sync names a sent packet')
  const [a, b] = [m.st.syncs[0]!, m.st.syncs.at(-1)!]
  const ntpDelta = b.ntpMs - a.ntpMs
  const tsDelta = ((b.headTs - a.headTs) >>> 0) / 44.1
  assert.ok(Math.abs(ntpDelta - tsDelta) < 1, `sync clock ${ntpDelta} ms vs stream ${tsDelta} ms`)

  // Retransmission of a packet still in the backlog.
  const probe = m.st.audio[m.st.audio.length - 20]!
  m.requestResend(probe.seq, 2)
  await until(() => m.st.resent.length === 2)
  assert.ok(m.st.resent[0]!.pcm.equals(probe.pcm))
  assert.equal(m.st.resent[0]!.seq, probe.seq)
  m.requestResend((probe.seq + 30000) & 0xffff, 1)

  await s.setVolume(0)
  await s.setVolume(1)
  assert.deepEqual(m.st.volumes, [-15, -144, 0])

  // FLUSH: marker + 0x90 sync at exactly the announced position, then the stream continues.
  const before = m.st.audio.length
  s.sink.flush()
  s.sink.flush()
  await until(() => m.st.flushes.length === 1 && m.st.audio.length > before + 20)
  const flush = m.st.flushes[0]!
  const firstAfter = m.st.audio.find(p => p.marker && p !== m.st.audio[0])!
  assert.equal(firstAfter.seq, flush.seq)
  assert.equal(firstAfter.ts, flush.rtptime)
  assert.ok(m.st.syncs.some(x => x.first && x.headTs === flush.rtptime))
  const written2 = await feed(s, 300)
  // A packet written earlier may still leave before the flush takes effect, never after it.
  const flushedAt = m.st.audio.indexOf(firstAfter)
  matchInOrder(m.st.audio.slice(before, flushedAt).map(p => p.pcm), written)
  assert.ok(matchInOrder(m.st.audio.slice(flushedAt).map(p => p.pcm), written2) > 10)

  await until(() => methods().filter(x => x === 'OPTIONS').length >= 3)
  assert.deepEqual(m.st.errors, [])

  await Promise.all([s.close(), s.sink.close(), s.close()])
  assert.equal(methods().at(-1), 'TEARDOWN')
  assert.equal(m.st.requests.at(-1)!.headers.session, '1')
  s.sink.write(Buffer.alloc(2816), { frameIndex: 0, frames: 704, silent: true })
  s.sink.flush()
  await s.setVolume(0.3)
  const after = m.st.audio.length
  await sleep(100)
  assert.equal(m.st.audio.length, after, 'nothing is sent after close')
  assert.deepEqual(closedEvents, [], 'our own close is not reported as a receiver close')
  await m.close()
})

test('et=1: AES-encrypted ALAC with the RSA-wrapped key, and lost packets are resent', async () => {
  const m = await startMockReceiver({ rsaPrivateKey: rsa.privateKey, dropEvery: 15, autoResend: true })
  const s = await client.open(target(m, SHAIRPORT_TXT), { volume: 1, clientName: 'x' })
  const body = m.st.requests[1]!.body.toString()
  assert.match(body, /\r\na=rsaaeskey:[A-Za-z0-9+/]{342}\r\na=aesiv:[A-Za-z0-9+/]{22}\r\n$/)
  const written = await feed(s, 700)
  await until(() => m.st.resent.length >= m.st.dropped.length - 1 && m.st.dropped.length > 5)
  assert.ok(m.st.encrypted)
  assert.ok(matchInOrder(m.st.audio.map(p => p.pcm), written) > 40)
  for (const r of m.st.resent) assert.ok(r.pcm.equals(m.st.droppedPcm.get(r.seq)!), 'resent packet decodes to the lost PCM')
  assert.deepEqual(m.st.errors, [])
  await s.close()
  await m.close()
})

test('L16 for receivers without ALAC', async () => {
  const m = await startMockReceiver()
  const s = await client.open(target(m, { ...CLEAR_TXT, cn: '0' }), { volume: 1, clientName: '' })
  assert.ok(m.st.requests[1]!.body.toString().includes('a=rtpmap:96 L16/44100/2\r\n'))
  const written = await feed(s, 400)
  assert.equal(m.st.codec, 'l16')
  assert.ok(matchInOrder(m.st.audio.map(p => p.pcm), written) > 20)
  assert.deepEqual(m.st.errors, [])
  await s.close()
  await m.close()
})

test('password: digest on every request, missing and wrong passwords', async () => {
  const m = await startMockReceiver({ password: 'secret' })
  const txt = { ...CLEAR_TXT, pw: 'true' }
  await assert.rejects(client.open(target(m, txt), { volume: 1, clientName: '' }), (e: unknown) => e instanceof FarscreenError && e.code === 'auth-required')
  await assert.rejects(client.open(target(m, txt, 'nope'), { volume: 1, clientName: '' }), (e: unknown) => e instanceof FarscreenError && e.code === 'auth-failed')
  const n = m.st.requests.length
  const s = await client.open(target(m, txt, 'secret'), { volume: 1, clientName: '' })
  const mine = m.st.requests.slice(n)
  assert.deepEqual(mine.map(r => r.method), ['OPTIONS', 'ANNOUNCE', 'ANNOUNCE', 'SETUP', 'RECORD', 'SET_PARAMETER'])
  assert.deepEqual(mine.map(r => Number(r.headers.cseq)), [1, 2, 3, 4, 5, 6])
  assert.ok(mine.slice(2).every(r => /^Digest username="iTunes", realm="raop"/.test(r.headers.authorization ?? '')))
  s.sink.flush()
  await until(() => m.st.flushes.length === 1)
  assert.ok(m.st.requests.at(-1)!.headers.authorization)
  await s.close()
  assert.equal(m.st.requests.at(-1)!.method, 'TEARDOWN')
  await m.close()
})

test('busy receiver, pairing-only receiver, auth-setup retry, unreachable host', async () => {
  const busy = await startMockReceiver({ busy: true })
  await assert.rejects(client.open(target(busy), { volume: 1, clientName: '' }), (e: unknown) => e instanceof FarscreenError && e.code === 'busy' && /another device/.test(e.message))
  await busy.close()

  await assert.rejects(client.open({ host: '127.0.0.1', port: 1, name: 'TV', txt: { am: 'AudioAccessory5,1' } }, { volume: 1, clientName: '' }),
    (e: unknown) => e instanceof FarscreenError && e.code === 'unsupported')

  const mfi = await startMockReceiver({ needAuthSetup: true })
  const s = await client.open(target(mfi, { et: '0,4', am: 'Speaker1,1', cn: '0,1' }), { volume: 1, clientName: '' })
  assert.equal(mfi.st.connections, 2)
  assert.deepEqual(mfi.st.requests.map(r => r.method), ['OPTIONS', 'ANNOUNCE', 'OPTIONS', 'POST', 'ANNOUNCE', 'SETUP', 'RECORD', 'SET_PARAMETER'])
  assert.equal(mfi.st.requests[3]!.uri, '/auth-setup')
  assert.equal(mfi.st.requests[3]!.body.length, 33)
  await s.close()
  await mfi.close()

  const blocked = await startMockReceiver({ needAuthSetup: true })
  await assert.rejects(client.open(target(blocked), { volume: 1, clientName: '' }), (e: unknown) => e instanceof FarscreenError && e.code === 'unsupported')
  await blocked.close()

  const srv = createServer()
  await new Promise<void>(r => srv.listen(0, '127.0.0.1', r))
  const port = (srv.address() as AddressInfo).port
  await new Promise(r => srv.close(r))
  await assert.rejects(createRaopClient({ log: nullLogger, net: null as never }).open({ host: '127.0.0.1', port, name: 'Gone', txt: {} }, { volume: 1, clientName: '' }),
    (e: unknown) => e instanceof FarscreenError && e.code === 'unreachable')
})

test('a receiver that stops answering or garbles the protocol fails open() cleanly', async () => {
  const silent = createServer(sock => sock.on('error', () => undefined))
  await new Promise<void>(r => silent.listen(0, '127.0.0.1', r))
  const quick = createRaopClientWith({ ...DEFAULT_INTERNALS, log: nullLogger, requestTimeoutMs: 200, bindAddress: '127.0.0.1' })
  const port = (silent.address() as AddressInfo).port
  await assert.rejects(quick.open({ host: '127.0.0.1', port, name: 'Mute', txt: {} }, { volume: 1, clientName: '' }),
    (e: unknown) => e instanceof FarscreenError && e.code === 'unreachable' && /stopped answering/.test(e.message))
  silent.close()

  const garbage = createServer(sock => {
    sock.on('error', () => undefined)
    sock.on('data', () => sock.write('HTTP/1.1 200 OK\r\n\r\n'))
  })
  await new Promise<void>(r => garbage.listen(0, '127.0.0.1', r))
  await assert.rejects(quick.open({ host: '127.0.0.1', port: (garbage.address() as AddressInfo).port, name: 'Odd', txt: {} }, { volume: 1, clientName: '' }),
    (e: unknown) => e instanceof FarscreenError && e.code === 'rejected')
  garbage.close()
})

test('the receiver dropping the connection is reported once; a stalled event loop restarts the timeline', async () => {
  const m = await startMockReceiver()
  const s = await client.open(target(m), { volume: 1, clientName: '' })
  await feed(s, 200)
  // Block the event loop for 700 ms: the pacer must FLUSH and continue instead of bursting.
  const stall = performance.now()
  while (performance.now() - stall < 700) { /* busy */ }
  await until(() => m.st.flushes.length === 1)
  const n = m.st.audio.length
  await until(() => m.st.audio.length > n + 10)
  assert.deepEqual(m.st.errors, [])

  const reasons: string[] = []
  s.onClosed(r => reasons.push(r))
  m.dropConnections()
  await until(() => reasons.length === 1)
  assert.match(reasons[0]!, /Kitchen/)
  const late: string[] = []
  s.onClosed(r => late.push(r))
  await until(() => late.length === 1)
  const sent = m.st.audio.length
  await sleep(80)
  assert.equal(m.st.audio.length, sent, 'streaming stopped')
  await s.close()
  await s.close()
  assert.equal(reasons.length, 1)
  await m.close()
})

test('drift: a fast source is trimmed, a slow one is padded with silence, the RTP clock stays steady', async () => {
  const m = await startMockReceiver()
  const small = createRaopClientWith({
    ...DEFAULT_INTERNALS, log: nullLogger, bindAddress: '127.0.0.1', jitterTarget: 3, jitterHigh: 8,
  })
  const s = await small.open(target(m), { volume: 1, clientName: '' })
  const stats = (): { underruns: number; dropped: number } => (s as unknown as { stats: { underruns: number; dropped: number } }).stats
  const fast = await feed(s, 800, 1.3)
  assert.ok(stats().dropped > 0, 'fast source: packets dropped')
  const before = stats().underruns
  const slow = await feed(s, 800, 0.7)
  assert.ok(stats().underruns > before, 'slow source: underruns filled with silence')
  assert.ok(matchInOrder(m.st.audio.map(p => p.pcm), [...fast, ...slow]) > 100)
  assert.deepEqual(m.st.errors, [])
  assert.equal(m.st.flushes.length, 0)
  await s.close()
  await m.close()
})
