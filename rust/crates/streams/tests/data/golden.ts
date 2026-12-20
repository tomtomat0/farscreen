// Writes the golden files of the Rust tests with the TypeScript writers.
// Run from the farscreen folder: node rust/crates/streams/tests/data/golden.ts
import { writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { HlsWindow } from '../../../../../src/main/streams/hls.ts'
import { TsMuxer, adtsHeader, crc32mpeg } from '../../../../../src/main/streams/mpegts.ts'
import { TsPacketizer } from '../../../../../src/main/streams/packets.ts'
import type { Packet } from '../../../../../src/main/streams/packets.ts'
import { MetaSource, makeInit, makeSecond } from '../../../../../test/streams/synth.ts'

const here = import.meta.dirname

function save(name: string, packets: Packet[]): void {
  writeFileSync(join(here, `${name}.bin`), Buffer.concat(packets.map(p => p.data)))
  const index = packets.map(p => [p.data.length, p.start ? 1 : 0, p.time, p.end])
  writeFileSync(join(here, `${name}.json`), JSON.stringify(index) + '\n')
}

function packetize(init: Buffer, chunks: Buffer[]): Packet[] {
  const p = new TsPacketizer()
  const meta = new MetaSource()
  const out: Packet[] = []
  for (const chunk of [init, ...chunks]) {
    for (const item of p.push(meta.next(), chunk)) if (item.type === 'packet') out.push(item.packet)
  }
  return out
}

const seconds = (n: number, o: { video?: boolean; audio?: boolean } = {}): Buffer[] =>
  Array.from({ length: n }, (_, i) => makeSecond(i, o))

// Video and sound, sound only, and video while the declared sound stays silent.
save('ts-av', packetize(makeInit(), seconds(4)))
save('ts-a', packetize(makeInit({ video: false }), seconds(2, { video: false })))
save('ts-v-silent', packetize(makeInit(), seconds(4, { audio: false })))

// Single writer calls.
const aac = { objectType: 2, sampleRateIndex: 3, sampleRate: 48000, channels: 2 }
const mux = new TsMuxer({ video: true, audio: true })
const calls = Buffer.concat([
  mux.tables(),
  mux.video({ pts: 6000, dts: 3000, key: true, annexB: Buffer.alloc(400, 7) }),
  mux.audio({ pts: 1920, aac, frame: Buffer.alloc(150, 9) }),
  mux.video({ pts: 9000, dts: 9000, key: false, annexB: Buffer.alloc(100, 5) }),
  new TsMuxer({ video: false, audio: true }).tables(),
  new TsMuxer({ video: true, audio: false }).tables(),
])
writeFileSync(join(here, 'ts-calls.bin'), calls)

// Playlists of a window fed by hand.
const w = new HlsWindow('fmp4', { listed: 3, grace: 2, segmentSec: 2 })
const lists: string[] = []
w.header(Buffer.from('init-a'))
for (let i = 0; i < 40; i++) {
  if (i === 25) w.header(Buffer.from('init-b'))
  w.push({ data: Buffer.from([i]), start: i % 5 === 0, time: i * 0.5, end: i * 0.5 + 0.5 })
  if (i % 7 === 6) lists.push(w.playlist())
}
lists.push(w.playlist())
writeFileSync(join(here, 'hls-playlists.txt'), lists.join('----\n'))

console.log('crc', crc32mpeg(Buffer.from('123456789')).toString(16), 'adts', adtsHeader(aac, 100).toString('hex'))
