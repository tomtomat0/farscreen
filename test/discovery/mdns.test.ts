import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { MdnsService } from '../../src/main/core/types.ts'
import { DnsError, TYPE, decodeMessage, encodeMessage, splitName } from '../../src/main/discovery/dns.ts'
import type { DnsMessage, DnsRecord } from '../../src/main/discovery/dns.ts'
import { MdnsCache } from '../../src/main/discovery/mdns-cache.ts'
import { parseSsdp, usnDevice } from '../../src/main/discovery/ssdp.ts'

const CAST = '_googlecast._tcp.local'
const ptr = (name: string, ttl = 4500): DnsRecord => ({
  name: splitName(CAST), ttl, flush: false, data: { type: 'PTR', target: [name, ...splitName(CAST)] },
})
const srv = (name: string, host = 'tv.local', port = 8009, ttl = 120): DnsRecord => ({
  name: [name, ...splitName(CAST)], ttl, flush: true, data: { type: 'SRV', port, target: splitName(host) },
})
const txt = (name: string, t: Record<string, string>, ttl = 4500): DnsRecord => ({
  name: [name, ...splitName(CAST)], ttl, flush: true, data: { type: 'TXT', txt: t },
})
const a = (address: string, host = 'tv.local', ttl = 120, flush = true): DnsRecord => ({
  name: splitName(host), ttl, flush, data: { type: 'A', address },
})
const message = (...records: DnsRecord[]): DnsMessage => decodeMessage(encodeMessage({ response: true, records }))

function cache(): { c: MdnsCache; up: MdnsService[]; down: string[] } {
  const up: MdnsService[] = []
  const down: string[] = []
  const c = new MdnsCache({ up: s => up.push(s), down: (_t, n) => down.push(n) })
  c.setTypes([CAST])
  return { c, up, down }
}

test('messages survive encoding and decoding, instance names may contain dots', () => {
  const m = message(ptr('Dr. Who’s TV'), srv('Dr. Who’s TV'), txt('Dr. Who’s TV', { id: 'abc', fn: 'a=b', flag: '' }), a('10.0.0.7'))
  assert.equal(m.response, true)
  assert.deepEqual(m.records[0].data, { type: 'PTR', target: ['Dr. Who’s TV', '_googlecast', '_tcp', 'local'] })
  assert.deepEqual(m.records[2].data, { type: 'TXT', txt: { id: 'abc', fn: 'a=b', flag: '' } })
  const q = decodeMessage(encodeMessage({ questions: [{ name: splitName(CAST), type: TYPE.PTR, unicast: true }] }))
  assert.deepEqual(q.questions, [{ name: splitName(CAST), type: 12, unicast: true }])
})

test('compressed names are followed, loops and forward pointers are refused', () => {
  const header = Buffer.from([0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0])
  const name = Buffer.concat([Buffer.from([2]), Buffer.from('tv'), Buffer.from([5]), Buffer.from('local'), Buffer.from([0])])
  const record = (rdata: Buffer): Buffer => Buffer.concat([name, Buffer.from([0, 12, 0, 1, 0, 0, 0, 120, 0, rdata.length]), rdata])
  // "my" + pointer to "local" at offset 12 + 3
  const ok = decodeMessage(Buffer.concat([header, record(Buffer.from([2, 0x6d, 0x79, 0xc0, 15]))]))
  assert.deepEqual(ok.records[0].data, { type: 'PTR', target: ['my', 'local'] })
  const at = 12 + name.length + 10
  for (const pointer of [at, at + 2, 0xfff]) {
    assert.throws(() => decodeMessage(Buffer.concat([header, record(Buffer.from([0xc0 | (pointer >> 8), pointer & 255]))])), DnsError)
  }
})

test('random and truncated packets never crash the decoder', () => {
  const good = encodeMessage({ response: true, records: [ptr('TV'), srv('TV'), txt('TV', { a: 'b' }), a('10.0.0.7')] })
  let seed = 1
  const random = (): number => (seed = (seed * 1103515245 + 12345) & 0x7fffffff)
  for (let i = 0; i < 5000; i++) {
    const bad = Buffer.from(good.subarray(0, i % 3 === 0 ? random() % good.length : good.length))
    for (let k = 0; k < 4 && bad.length; k++) bad[random() % bad.length] = random() & 255
    try {
      cache().c.handle(decodeMessage(bad), 0)
    } catch (err) {
      assert.ok(err instanceof DnsError, String(err))
    }
  }
})

test('service is reported once complete, again when changed, and gone on goodbye', () => {
  const { c, up, down } = cache()
  c.handle(message(ptr('TV')), 0)
  assert.equal(up.length, 0)
  assert.deepEqual(c.tick(1000).map(q => q.type), [TYPE.SRV, TYPE.TXT])
  c.handle(message(srv('TV'), txt('TV', { id: '1' })), 1100)
  assert.deepEqual(c.tick(3000).map(q => q.type), [TYPE.A, TYPE.AAAA])
  c.handle(message(a('192.168.1.5')), 3100)
  assert.deepEqual(up, [{ type: CAST, name: 'TV', hostName: 'tv.local', addresses: ['192.168.1.5'], port: 8009, txt: { id: '1' } }])
  c.handle(message(ptr('TV'), srv('TV'), txt('TV', { id: '1' }), a('192.168.1.5')), 4000)
  assert.equal(up.length, 1)
  c.handle(message(txt('TV', { id: '2' })), 5000)
  assert.equal(up.length, 2)
  // New address replaces the old one because of the cache-flush bit.
  c.handle(message(a('192.168.1.6')), 7000)
  assert.deepEqual(up[2].addresses, ['192.168.1.6'])
  c.handle(message(ptr('TV', 0)), 8000)
  assert.deepEqual(down, [])
  c.tick(9100)
  assert.deepEqual(down, ['TV'])
  assert.deepEqual(c.services(), [])
})

test('refresh questions before expiry, then the service is dropped', () => {
  const { c, up, down } = cache()
  c.handle(message(ptr('TV'), srv('TV'), txt('TV', {}), a('10.0.0.1')), 0)
  assert.equal(up.length, 1)
  assert.deepEqual(c.tick(50_000), [])
  assert.deepEqual(c.tick(97_000).map(q => q.type), [TYPE.SRV, TYPE.A])
  assert.deepEqual(c.tick(98_000), [])
  assert.equal(c.tick(109_000).length, 2)
  c.tick(121_000)
  assert.deepEqual(down, ['TV'])
})

test('legacy unicast answers with tiny TTLs do not make devices flicker', () => {
  const { c, down } = cache()
  c.handle(message(ptr('TV', 10), srv('TV', 'tv.local', 8009, 10), txt('TV', {}, 10), a('10.0.0.1', 'tv.local', 10)), 0, 150)
  c.tick(70_000)
  assert.deepEqual(down, [])
})

test('a device without TXT record is reported after a while; foreign types are ignored', () => {
  const { c, up } = cache()
  c.handle(message(ptr('TV'), srv('TV'), a('10.0.0.1')), 0)
  c.handle(message({ name: splitName('_ipp._tcp.local'), ttl: 100, flush: false, data: { type: 'PTR', target: ['Printer', '_ipp', '_tcp', 'local'] } }), 0)
  assert.equal(up.length, 0)
  c.tick(3000)
  assert.deepEqual(up.map(s => [s.name, s.txt]), [['TV', {}]])
})

test('SSDP: answers, announcements, goodbyes and junk', () => {
  const answer = [
    'HTTP/1.1 200 OK', 'CACHE-CONTROL: max-age = 900', 'ST: urn:schemas-upnp-org:device:MediaRenderer:1',
    'USN: uuid:AB-1::urn:schemas-upnp-org:device:MediaRenderer:1', 'Location: http://192.168.1.9:1400/desc.xml', 'SERVER: x', '', '',
  ].join('\r\n')
  const m = parseSsdp(Buffer.from(answer), '192.168.1.9')
  assert.equal(m?.kind, 'alive')
  assert.equal(m?.searched, true)
  assert.equal(m?.maxAgeSec, 900)
  assert.equal(usnDevice(m!.device.usn), 'uuid:ab-1')
  const bye = parseSsdp(Buffer.from('NOTIFY * HTTP/1.1\r\nNT: upnp:rootdevice\r\nNTS: ssdp:byebye\r\nUSN: uuid:AB-1\r\n\r\n'), '192.168.1.9')
  assert.equal(bye?.kind, 'byebye')
  for (const bad of ['', 'M-SEARCH * HTTP/1.1\r\n\r\n', answer.replace('http://192.168.1.9:1400', 'file://'), answer.replace('192.168.1.9:1400', '127.0.0.1:80'), answer.replace('USN', 'X')]) {
    assert.equal(parseSsdp(Buffer.from(bad), '192.168.1.9'), null)
  }
})
