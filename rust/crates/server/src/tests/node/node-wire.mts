// Prints the heads that the TypeScript server sends, masked, as JSON lines: the golden file
// heads.jsonl of the test `every_head_matches_node` in ../wire.rs.
// Usage: node node-wire.mts <farscreen folder> > heads.jsonl
// Every socket is forced onto 127.0.0.1 and a free port, so Windows asks nothing about the firewall.
import net from 'node:net'
import { writeFileSync, mkdirSync } from 'node:fs'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'

const listen = net.Server.prototype.listen
net.Server.prototype.listen = function (this: net.Server, ...args: any[]) {
  if (typeof args[0] === 'object' && args[0] !== null) args[0] = { ...args[0], host: '127.0.0.1', port: 0 }
  else throw new Error('unexpected listen form')
  return listen.apply(this, args as any)
} as any

const root = process.argv[2]!
const helpers = await import(pathToFileURL(join(root, 'test/server/helpers.ts')).href)
const rig = await helpers.createRig()
const port: number = rig.http.port
mkdirSync(join(rig.dir, 'dist', 'web'), { recursive: true })
writeFileSync(join(rig.dir, 'dist', 'web', 'receiver.html'), '<!doctype html>receiver')
const file = join(rig.dir, 'clip.mp4')
writeFileSync(file, Buffer.alloc(1000, 7))
const media = rig.http.publishFile(file, {
  mime: 'video/mp4',
  headers: { 'contentFeatures.dlna.org': 'DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000', 'transferMode.dlna.org': 'Streaming' },
})
const sub = rig.http.publishBuffer('WEBVTT\n', { mime: 'text/vtt', name: 's.vtt' })
rig.http.route('/live/', (req: any, res: any) => {
  // As streams/live-http.ts writes a live answer.
  res.sendDate = true
  res.setHeader('Connection', 'close')
  res.removeHeader('Transfer-Encoding')
  res.writeHead(200, {
    'Content-Type': 'video/mp2t',
    'Cache-Control': 'no-cache, no-store',
    'Access-Control-Allow-Origin': '*',
    'Access-Control-Expose-Headers': 'Content-Length, Content-Range',
    'Accept-Ranges': 'none',
  })
  if (req.method === 'HEAD') return res.end()
  res.write('live')
  setTimeout(() => res.end(), 50)
})
rig.http.route('/boom', () => {
  throw new Error('boom')
})

function send(request: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, '127.0.0.1')
    const chunks: Buffer[] = []
    let timer: NodeJS.Timeout | undefined
    const done = (): void => {
      socket.destroy()
      resolve(Buffer.concat(chunks).toString('latin1'))
    }
    const later = (): void => {
      clearTimeout(timer)
      timer = setTimeout(done, 300)
    }
    socket.on('data', c => {
      chunks.push(c)
      later()
    })
    socket.on('close', done)
    socket.on('error', reject)
    socket.write(request)
    later()
  })
}

const host = `Host: 127.0.0.1:${port}\r\n`
const get = (path: string, extra = '', method = 'GET', version = '1.1'): string =>
  `${method} ${path} HTTP/${version}\r\n${host}${extra}\r\n`
const page = await send(get('/'))
const etag = /ETag: (.*)\r\n/.exec(page)![1]
const key = 'dGhlIHNhbXBsZSBub25jZQ=='
const upgrade = (origin: string): string =>
  `GET /ws HTTP/1.1\r\n${host}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: ${key}\r\nSec-WebSocket-Version: 13\r\nOrigin: ${origin}\r\n\r\n`
const cases: Array<[string, string]> = [
  ['page', get('/')],
  ['page head', get('/', '', 'HEAD')],
  ['page 304', get('/', `If-None-Match: ${etag}\r\n`)],
  ['page by name', `GET /remote HTTP/1.1\r\nHost: study-pc:${port}\r\n\r\n`],
  ['media', get(media.path)],
  ['media head', get(media.path, '', 'HEAD')],
  ['media range', get(media.path, 'Range: bytes=10-19\r\n')],
  ['media 416', get(media.path, 'Range: bytes=5000-\r\n')],
  ['media options', get(media.path, '', 'OPTIONS')],
  ['media post', get(media.path, '', 'POST')],
  ['media gone', get('/media/abcdefghijklmnopqrstuvwx/x.mp4')],
  ['sub', get(sub.path)],
  ['info', get('/api/info')],
  ['info foreign', `GET /api/info HTTP/1.1\r\nHost: evil.example:${port}\r\n\r\n`],
  ['info close', get('/api/info', 'Connection: close\r\n')],
  ['info 1.0', get('/api/info', '', 'GET', '1.0')],
  ['info 1.0 keep', get('/api/info', 'Connection: keep-alive\r\n', 'GET', '1.0')],
  ['not found', get('/nope')],
  ['too long', get('/' + 'a'.repeat(5000))],
  ['route throws', get('/boom')],
  ['live', get('/live/x')],
  ['live head', get('/live/x', '', 'HEAD')],
  ['ws foreign', upgrade('http://evil.example')],
  ['ws ok', upgrade(`http://127.0.0.1:${port}`)],
  // Error paths. Their answers differ on purpose; the Rust test lists how.
  ['post body', `POST /api/info HTTP/1.1\r\n${host}Content-Length: 5\r\n\r\nhello`],
  ['huge head', get('/', `X-Big: ${'x'.repeat(17 * 1024)}\r\n`)],
  ['garbage', 'NOT HTTP AT ALL\r\n\r\n'],
]
for (const [name, request] of cases) {
  const answer = await send(request)
  const end = answer.indexOf('\r\n\r\n')
  let head = end < 0 ? answer : answer.slice(0, end)
  head = head
    .replace(/^Date: .*$/gm, 'Date: <date>')
    .replace(/^ETag: .*$/gm, 'ETag: <etag>')
    .replace(/^Last-Modified: .*$/gm, 'Last-Modified: <time>')
    .replace(/:\d{4,5}\//g, ':<port>/')
    .replace(/\/media\/[A-Za-z0-9_-]{20,40}/g, '/media/<token>')
  console.log(JSON.stringify({ name, head, body: end < 0 ? '' : answer.slice(end + 4, end + 4 + 80) }))
}
await rig.stop()
process.exit(0)
