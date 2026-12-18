import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { request } from 'node:http'
import { connect, createServer } from 'node:net'
import type { Socket } from 'node:net'
import { join } from 'node:path'
import { ifRangeMatches, parseRange, safeUrlName } from '../../src/main/server/range.ts'
import { createServerBundle } from '../../src/main/server/index.ts'
import { createRig, raw, sleep, until } from './helpers.ts'
import type { Rig } from './helpers.ts'

let rig: Rig
const content = Buffer.from(Array.from({ length: 1000 }, (_, i) => i % 251))

before(async () => {
  rig = await createRig()
  writeFileSync(join(rig.dir, 'Héllo wörld (1).mp4'), content)
  mkdirSync(join(rig.dir, 'dist', 'web'), { recursive: true })
  writeFileSync(join(rig.dir, 'dist', 'web', 'receiver.html'), '<!doctype html>receiver')
  writeFileSync(join(rig.dir, 'dist', 'secret.txt'), 'secret')
})
after(() => rig.stop())

test('parseRange', () => {
  assert.deepEqual(parseRange('bytes=0-99', 1000), { start: 0, end: 99 })
  assert.deepEqual(parseRange('bytes=900-', 1000), { start: 900, end: 999 })
  assert.deepEqual(parseRange('bytes=990-5000', 1000), { start: 990, end: 999 })
  assert.deepEqual(parseRange('bytes=-10', 1000), { start: 990, end: 999 })
  assert.deepEqual(parseRange('bytes=-5000', 1000), { start: 0, end: 999 })
  assert.equal(parseRange('bytes=1000-', 1000), 'unsatisfiable')
  assert.equal(parseRange('bytes=-0', 1000), 'unsatisfiable')
  assert.equal(parseRange('bytes=0-', 0), 'unsatisfiable')
  for (const ignored of [undefined, '', 'bytes=-', 'bytes=5-2', 'bytes=0-1,5-6', 'items=0-1', 'bytes=a-b']) {
    assert.equal(parseRange(ignored, 1000), null, String(ignored))
  }
})

test('If-Range and safe names', () => {
  assert.equal(ifRangeMatches('"a"', '"a"', 0), true)
  assert.equal(ifRangeMatches('W/"a"', '"a"', 0), false)
  assert.equal(ifRangeMatches('"b"', '"a"', 0), false)
  const t = Date.UTC(2026, 1, 2, 3, 4, 5)
  assert.equal(ifRangeMatches(new Date(t).toUTCString(), '"a"', t + 400), true)
  assert.equal(ifRangeMatches(new Date(t - 5000).toUTCString(), '"a"', t), false)
  assert.equal(safeUrlName('..\\..\\Héllo wörld (1).mp4'), 'Hello-world-1.mp4')
  assert.equal(safeUrlName('日本語.mkv'), 'file.mkv')
  assert.equal(safeUrlName('../../etc/passwd'), 'passwd')
  assert.equal(safeUrlName('..'), 'file')
})

test('published files: full, HEAD, range, 416, validators, dispose', async () => {
  const r = rig.http.publishFile(join(rig.dir, 'Héllo wörld (1).mp4'), { mime: 'video/mp4', headers: { 'X-Extra': 'yes' } })
  assert.match(r.path, /^\/media\/[\w-]{24}\/Hello-world-1\.mp4$/)
  const url = r.urlFor(null)
  assert.ok(url.startsWith(rig.base))

  const full = await fetch(url)
  assert.equal(full.status, 200)
  assert.equal(full.headers.get('accept-ranges'), 'bytes')
  assert.equal(full.headers.get('access-control-allow-origin'), '*')
  assert.equal(full.headers.get('x-extra'), 'yes')
  assert.deepEqual(Buffer.from(await full.arrayBuffer()), content)
  const etag = full.headers.get('etag')!

  const head = await fetch(url, { method: 'HEAD' })
  assert.equal(head.status, 200)
  assert.equal(head.headers.get('content-length'), '1000')
  assert.equal((await head.arrayBuffer()).byteLength, 0)

  const part = await fetch(url, { headers: { Range: 'bytes=10-19' } })
  assert.equal(part.status, 206)
  assert.equal(part.headers.get('content-range'), 'bytes 10-19/1000')
  assert.deepEqual(Buffer.from(await part.arrayBuffer()), content.subarray(10, 20))

  const bad = await fetch(url, { headers: { Range: 'bytes=5000-' } })
  assert.equal(bad.status, 416)
  assert.equal(bad.headers.get('content-range'), 'bytes */1000')
  await bad.arrayBuffer()

  const same = await fetch(url, { headers: { Range: 'bytes=0-1', 'If-Range': etag } })
  assert.equal(same.status, 206)
  await same.arrayBuffer()
  const changed = await fetch(url, { headers: { Range: 'bytes=0-1', 'If-Range': '"other"' } })
  assert.equal(changed.status, 200)
  await changed.arrayBuffer()
  assert.equal((await raw(rig.http.port, r.path, { headers: { 'If-None-Match': etag } })).status, 304)
  assert.equal((await raw(rig.http.port, r.path, { method: 'OPTIONS' })).status, 204)
  assert.equal((await raw(rig.http.port, r.path, { method: 'DELETE' })).status, 405)

  r.dispose()
  r.dispose()
  assert.equal((await raw(rig.http.port, r.path)).status, 404)
})

test('published buffers: subtitles get a /sub URL, empty documents work', async () => {
  const vtt = rig.http.publishBuffer('WEBVTT\n\nä', { mime: 'text/vtt', name: 'x.vtt' })
  assert.match(vtt.path, /^\/sub\/[\w-]+\.vtt$/)
  const res = await fetch(vtt.urlFor(null))
  assert.equal(res.headers.get('content-type'), 'text/vtt; charset=utf-8')
  assert.equal(await res.text(), 'WEBVTT\n\nä')
  const empty = rig.http.publishBuffer('', { mime: 'text/plain', name: 'e.txt' })
  const r = await fetch(empty.urlFor(null))
  assert.equal(r.status, 200)
  assert.equal(await r.text(), '')
  assert.throws(() => rig.http.publishBuffer('', { mime: 'text/plain', name: 'e', headers: { A: 'x\r\nB: y' } }))
})

test('deleted files answer 404; a client that aborts does not break the server', async () => {
  const gone = join(rig.dir, 'gone.bin')
  writeFileSync(gone, 'x')
  const r = rig.http.publishFile(gone, { mime: 'application/octet-stream' })
  rmSync(gone)
  assert.equal((await raw(rig.http.port, r.path)).status, 404)

  const big = join(rig.dir, 'big.bin')
  writeFileSync(big, Buffer.alloc(30 * 1024 * 1024, 7))
  const b = rig.http.publishFile(big, { mime: 'application/octet-stream' })
  await new Promise<void>((resolve, reject) => {
    const req = request(b.urlFor(null), res => {
      res.once('data', () => {
        req.destroy()
        resolve()
      })
      res.on('error', () => undefined)
    })
    req.on('error', err => ((err as NodeJS.ErrnoException).code === 'ECONNRESET' ? undefined : reject(err)))
    req.end()
  })
  await sleep(50)
  rmSync(big) // fails on Windows while a handle leaks
  assert.equal((await fetch(rig.base + '/api/info')).status, 200)
})

test('dispose cuts a transfer that is still running', async () => {
  const big = join(rig.dir, 'big2.bin')
  writeFileSync(big, Buffer.alloc(30 * 1024 * 1024, 7))
  const b = rig.http.publishFile(big, { mime: 'application/octet-stream' })
  let cut = false
  let received = 0
  const req = request(b.urlFor(null), res => {
    res.once('data', () => b.dispose())
    res.on('data', chunk => (received += chunk.length))
    res.on('error', () => undefined)
    res.on('close', () => (cut = !res.complete))
  })
  req.on('error', () => undefined)
  req.end()
  await until(() => cut)
  assert.ok(received < 30 * 1024 * 1024)
})

test('static pages come from a fixed list; no traversal', async () => {
  const page = await raw(rig.http.port, '/')
  assert.equal(page.status, 200)
  assert.match(String(page.headers['content-security-policy']), /frame-ancestors 'none'/)
  assert.equal((await raw(rig.http.port, '/remote')).status, 404) // not built yet
  for (const path of ['/../secret.txt', '/%2e%2e/secret.txt', '/web/..%2fsecret.txt', '/secret.txt', '/__proto__', '/constructor', '//x/secret.txt']) {
    assert.equal((await raw(rig.http.port, path)).status, 404, path)
  }
  assert.equal((await raw(rig.http.port, '/' + 'a'.repeat(5000))).status, 414)
  const named = await raw(rig.http.port, '/', { headers: { Host: 'studypc:4747' } })
  assert.equal(named.status, 302)
  assert.equal(named.headers.location, `${rig.base}/`)
})

test('/api/info and the Host check on /api', async () => {
  const res = await fetch(rig.base + '/api/info', { headers: { Origin: 'http://evil.example' } })
  assert.deepEqual(await res.json(), { app: 'Farscreen', name: 'Study PC', version: '1.2.3' })
  assert.equal(res.headers.get('access-control-allow-origin'), null, 'other web sites cannot read the computer name')
  assert.equal((await raw(rig.http.port, '/api/info', { headers: { Host: 'evil.example:4747' } })).status, 403)
})

test('published files cannot run scripts in the origin of our pages', async () => {
  const svg = rig.http.publishBuffer('<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>', {
    mime: 'image/svg+xml', name: 'x.svg', headers: { 'Content-Security-Policy': 'script-src *' },
  })
  const res = await fetch(svg.urlFor(null))
  assert.equal(res.headers.get('content-security-policy'), 'sandbox')
  assert.equal(res.headers.get('access-control-allow-origin'), '*', 'TVs may still fetch it')
  await res.arrayBuffer()
  const vtt = rig.http.publishBuffer('WEBVTT', { mime: 'text/vtt', name: 'x.vtt' })
  assert.equal((await raw(rig.http.port, vtt.path)).headers['content-security-policy'], 'sandbox')
  svg.dispose()
  vtt.dispose()
})

test('one address cannot take all connections', async () => {
  const { http } = createServerBundle(rig.deps, undefined, { maxPerAddress: 3, exemptLoopback: false })
  await http.start()
  const sockets: Socket[] = []
  const open = (): Promise<Socket> => new Promise((resolve, reject) => {
    const s = connect(http.port, '127.0.0.1', () => resolve(s))
    s.on('error', () => undefined)
    s.once('error', reject)
  })
  const closedSoon = (s: Socket): Promise<boolean> => new Promise(resolve => {
    if (s.destroyed) return resolve(true)
    const timer = setTimeout(() => resolve(false), 300)
    s.once('close', () => {
      clearTimeout(timer)
      resolve(true)
    })
  })
  try {
    for (let i = 0; i < 3; i++) sockets.push(await open())
    await sleep(50)
    for (const s of sockets) assert.equal(await closedSoon(s), false)
    const extra = await open().catch(() => null)
    if (extra) assert.equal(await closedSoon(extra), true, 'the fourth connection is cut')
    sockets.pop()!.destroy()
    await sleep(50)
    assert.equal((await raw(http.port, '/api/info')).status, 200, 'a freed slot can be used again')
  } finally {
    for (const s of sockets) s.destroy()
    await http.stop()
  }
})

test('routes: longest prefix wins, errors become 500, dispose removes', async () => {
  const a = rig.http.route('/live/', (_q, res) => void res.end('short'))
  const b = rig.http.route('/live/abc/', (_q, res) => void res.end('long'))
  const c = rig.http.route('/exact', () => {
    throw new Error('boom')
  })
  assert.equal(await (await fetch(rig.base + '/live/abc/x')).text(), 'long')
  assert.equal(await (await fetch(rig.base + '/live/x')).text(), 'short')
  assert.equal((await fetch(rig.base + '/exact')).status, 500)
  assert.equal((await fetch(rig.base + '/exact/more')).status, 404)
  b.dispose()
  assert.equal(await (await fetch(rig.base + '/live/abc/x')).text(), 'short')
  a.dispose()
  c.dispose()
  assert.equal((await fetch(rig.base + '/live/x')).status, 404)
})

test('a busy fixed port falls back with a notice; start, stop and restart may race', async () => {
  const blocker = createServer().listen(0, '0.0.0.0')
  await until(() => blocker.listening)
  const port = (blocker.address() as { port: number }).port
  rig.store.settings.serverPort = port
  const { http } = createServerBundle(rig.deps)
  try {
    await Promise.all([http.start(), http.start()])
    assert.notEqual(http.port, 0)
    assert.notEqual(http.port, port)
    assert.ok(rig.notices.list().some(n => n.text.includes(String(port))))
    await Promise.all([http.stop(), http.stop()])
    assert.equal(http.port, 0)

    const doomed = http.start()
    const stopped = http.stop()
    const again = http.start()
    await assert.rejects(doomed, { code: 'cancelled' })
    await stopped
    await again
    assert.notEqual(http.port, 0)
  } finally {
    rig.store.settings.serverPort = 0
    await http.stop()
    blocker.close()
  }
})

test('stop ends endless responses', async () => {
  const { http } = createServerBundle(rig.deps)
  await http.start()
  http.route('/live/', (_q, res) => void res.write('x'))
  const res = await fetch(`http://127.0.0.1:${http.port}/live/1`)
  const body = res.text().catch(() => 'cut')
  await http.stop()
  assert.equal(await body, 'cut')
})
