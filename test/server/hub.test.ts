import { test } from 'node:test'
import assert from 'node:assert/strict'
import { isAllowedOrigin, isLoopbackAddress, isTrustedHost, normalizeAddress } from '../../src/main/server/origin.ts'
import { cleanName, parseHello, parseReceiverMessage, parseRemoteMessage } from '../../src/main/server/validate.ts'
import { BYE_RELOAD, BYE_SHUTDOWN } from '../../src/web/receiver/bye.ts'
import { CAPS, Page, createRig, receiverHello, sleep, until } from './helpers.ts'

const DEVICE = 'device-0123456789abcdef'

test('host and origin rules', () => {
  for (const ok of ['192.168.1.4:4747', '192.168.1.4', 'localhost:4747', '[::1]:4747', 'LOCALHOST']) assert.ok(isTrustedHost(ok), ok)
  for (const bad of [undefined, '', 'evil.example', 'evil.example:4747', '1.2.3.4.nip.io', '192.168.1.4.evil.com', '1.2.3', 'a@1.2.3.4', '0x7f000001', '2130706433']) {
    assert.equal(isTrustedHost(bad), false, String(bad))
  }
  const host = '192.168.1.4:4747'
  assert.ok(isAllowedOrigin(undefined, host))
  assert.ok(isAllowedOrigin('http://192.168.1.4:4747', host))
  assert.ok(isAllowedOrigin('http://192.168.1.4', '192.168.1.4:80'))
  for (const bad of ['null', '', 'https://192.168.1.4:4747', 'http://192.168.1.4:8080', 'http://192.168.1.4', 'http://evil.example', 'http://192.168.1.4:4747/x', 'file://']) {
    assert.equal(isAllowedOrigin(bad, host), false, bad)
  }
  // Rebinding: origin and host agree, but on a foreign name.
  assert.equal(isAllowedOrigin('http://evil.example:4747', 'evil.example:4747'), false)
  assert.equal(normalizeAddress('::ffff:192.168.1.9'), '192.168.1.9')
  assert.ok(isLoopbackAddress('::ffff:127.0.0.1'))
  assert.equal(isLoopbackAddress('192.168.1.9'), false)
})

test('message validation rebuilds known fields and rejects the rest', () => {
  const hello = parseHello(JSON.stringify({ ...receiverHello(DEVICE), name: ' A\u202e\nB ', extra: 1, __proto__x: 2 }))
  assert.ok(hello.ok && hello.message.role === 'receiver')
  assert.equal(hello.message.name, 'A B')
  assert.equal('extra' in hello.message, false)
  for (const bad of [
    '', 'null', '[]', '5', '{', '{"t":"pong"}',
    JSON.stringify({ ...receiverHello(DEVICE), deviceId: '../x' }),
    JSON.stringify({ ...receiverHello(DEVICE), deviceId: 'short' }),
    JSON.stringify({ ...receiverHello(DEVICE), role: 'admin' }),
    JSON.stringify({ ...receiverHello(DEVICE), caps: { ...CAPS, playable: Array(100).fill('x') } }),
  ]) assert.equal(parseHello(bad).ok, false, bad.slice(0, 60))

  const rx = (m: unknown): boolean => parseReceiverMessage(JSON.stringify(m)).ok
  assert.ok(rx({ t: 'volume', level: 0.5, muted: false }))
  assert.equal(rx({ t: 'volume', level: 2, muted: false }), false)
  assert.equal(rx({ t: 'volume', level: '0.5', muted: false }), false)
  assert.equal(rx(receiverHello(DEVICE)), false)
  assert.ok(rx({ t: 'media.state', sessionId: 'a', state: 'playing', positionSec: 1, durationSec: null }))
  assert.equal(rx({ t: 'media.state', sessionId: 'a', state: 'nope', positionSec: 1, durationSec: null }), false)
  assert.ok(rx({ t: 'rtc.signal', sessionId: 'a', signal: { type: 'candidate', candidate: 'x', sdpMid: '0', sdpMLineIndex: 0 } }))
  assert.equal(rx({ t: 'rtc.signal', sessionId: 'a', signal: { type: 'rollback' } }), false)

  const tx = (command: unknown) => parseRemoteMessage(JSON.stringify({ t: 'command', id: 7, command }))
  assert.ok(tx({ type: 'media.seek', positionSec: 3 }).ok)
  assert.ok(tx({ type: 'source.select', source: { kind: 'display', sourceId: 'screen:0:0' } }).ok)
  for (const bad of [
    { type: 'app.quit' }, { type: 'media.add', paths: ['C:\\x'] }, { type: 'settings.update', patch: {} },
    { type: 'media.seek', positionSec: 'NaN' }, { type: 'input.key', key: 'F4' }, { type: 'input.text', text: 'x'.repeat(3000) },
    { type: 'source.select', source: { kind: 'window', sourceId: '../../x' } }, { type: '__proto__' }, null,
  ]) assert.deepEqual({ ok: false, commandId: 7 }, (({ ok, ...r }) => ({ ok, commandId: 'commandId' in r ? r.commandId : 0 }))(tx(bad)))
  assert.equal(cleanName('x'.repeat(100), '').length, 48)
})

test('upgrades from foreign origins or names are refused', async () => {
  const rig = await createRig()
  rig.hub.onReceiver(() => undefined)
  try {
    const port = rig.http.port
    for (const options of [{ origin: 'http://evil.example' }, { origin: 'null' }, { host: `evil.example:${port}`, origin: `http://evil.example:${port}` }]) {
      const p = await new Page(port, options).opened()
      assert.equal(p.status, 403, JSON.stringify(options))
    }
    const good = await new Page(port, { origin: `http://127.0.0.1:${port}` }).opened()
    assert.equal(good.closed, false)
    good.ws.close()
  } finally {
    await rig.stop()
  }
})

test('greeting rules, version check, dispatch and isolation of handler errors', async () => {
  const rig = await createRig({ helloMs: 100 })
  const seen: unknown[] = []
  let closes = 0
  rig.hub.onReceiver((hello, client) => {
    seen.push(hello.deviceId)
    client.onMessage(() => {
      throw new Error('boom')
    })
    client.onMessage(m => seen.push(m.t))
    client.onClose(() => closes++)
    client.send({ t: 'idle' })
  })
  const origError = console.error
  console.error = () => {}
  try {
    const silent = await new Page(rig.http.port).opened()
    await until(() => silent.closed)

    const noHandler = await new Page(rig.http.port).opened()
    noHandler.send({ t: 'hello', role: 'remote', v: 1, name: 'Phone' })
    assert.match((await noHandler.next('bye')).reason, /still starting/)

    const old = await new Page(rig.http.port).opened()
    old.send(receiverHello(DEVICE, { v: 0 }))
    assert.equal((await old.next('bye')).reason, BYE_RELOAD)

    const page = await new Page(rig.http.port).opened()
    page.send(receiverHello(DEVICE))
    await page.next('idle')
    await sleep(150) // the greeting deadline no longer applies
    page.send('garbage')
    page.send({ t: 'leave', sessionId: 's' })
    await until(() => seen.includes('leave'))
    page.ws.terminate()
    await until(() => closes === 1)
    assert.deepEqual(seen, [DEVICE, 'leave'])
  } finally {
    console.error = origError
    await rig.stop()
  }
})

test('limits: size, rate, invalid messages, binary, connections per address', async () => {
  const rig = await createRig({ maxPayload: 2000, messageBurst: 30, messagesPerSec: 1, maxInvalid: 3, maxPerAddress: 2 })
  rig.hub.onReceiver(() => undefined)
  const join = async (): Promise<Page> => {
    const p = await new Page(rig.http.port).opened()
    p.send(receiverHello(DEVICE))
    return p
  }
  try {
    const big = await join()
    big.send({ t: 'rename', name: 'x'.repeat(5000) })
    await until(() => big.closed)

    const fast = await join()
    for (let i = 0; i < 40; i++) fast.send({ t: 'pong' })
    assert.match((await fast.next('bye')).reason, /Too many messages/)

    const junk = await join()
    for (let i = 0; i < 5; i++) junk.send({ t: 'nope' })
    assert.match((await junk.next('bye')).reason, /invalid/)

    const binary = await join()
    binary.ws.send(Buffer.from([1, 2, 3]))
    assert.match((await binary.next('bye')).reason, /Binary/)
    await until(() => [fast, junk, binary].every(p => p.closed))

    const a = await join()
    const b = await join()
    const c = await new Page(rig.http.port).opened()
    assert.equal(c.status, 503)
    a.ws.close()
    b.ws.close()
  } finally {
    await rig.stop()
  }
})

test('pings keep live pages and drop dead ones; stop says goodbye', async () => {
  const rig = await createRig({ pingMs: 30, maxMissedPings: 3 })
  let closed = 0
  rig.hub.onReceiver((_h, client) => void client.onClose(() => closed++))
  const live = await new Page(rig.http.port).opened()
  live.send(receiverHello(DEVICE))
  const dead = await new Page(rig.http.port).opened()
  dead.answerPings = false
  dead.send(receiverHello(DEVICE))
  await until(() => dead.closed)
  await sleep(100)
  assert.equal(live.closed, false)
  assert.equal(closed, 1)
  await rig.stop()
  assert.equal((await live.next('bye')).reason, BYE_SHUTDOWN)
  assert.equal(closed, 2)
})
