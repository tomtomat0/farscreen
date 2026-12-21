// Throughput of one 512 MB published file through the TypeScript server, fetched by Windows' curl.
// The baseline of `throughput_of_one_large_file` in ../wire.rs.
// Usage: node node-throughput.mts <farscreen folder>. Every socket is forced onto 127.0.0.1:0.
import net from 'node:net'
import { execFile } from 'node:child_process'
import { writeFileSync } from 'node:fs'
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
const file = join(rig.dir, 'huge.bin')
writeFileSync(file, Buffer.alloc(512 * 1024 * 1024, 5))
const published = rig.http.publishFile(file, { mime: 'application/octet-stream' })
const url = `http://127.0.0.1:${rig.http.port}${published.path}`
for (let round = 0; round < 3; round++) {
  const text: string = await new Promise((resolve, reject) =>
    execFile('C:/Windows/System32/curl.exe', ['-s', '-o', 'NUL', '-w', '%{size_download} %{time_total}', url], (e, out) =>
      e ? reject(e) : resolve(out),
    ),
  )
  const [bytes, seconds] = text.split(' ').map(Number) as [number, number]
  console.log(`round ${round}: ${bytes} bytes in ${seconds.toFixed(2)} s, ${(bytes / seconds / 1e6).toFixed(0)} MB/s`)
}
await rig.stop()
process.exit(0)
